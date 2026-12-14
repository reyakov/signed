use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context as _, bail};
use clap::{Args, CommandFactory as _, Parser, Subcommand};
use gpui::{AsyncApp, Entity};
use nostr::nips::nip19::Nip19Coordinate;
use nostr::prelude::{FromBech32 as _, PublicKey, RelayUrl, ToBech32 as _, Url};
use paths::APP_ID;
use settings::SettingsStore;
use signed_cli::{load_announcement, open, sign_in, try_restore_user};
use signed_core::{AnnouncementOptions, Filters, RepoAddr};
use signed_git::{GitCache, Repo};
use signed_state::{Backend, CheckoutsStore, sync_bootstrap_only, user_private_git_relays};

/// Command line interface for Signed.
#[derive(Parser)]
#[command(name = "si", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Launch the desktop app.
    Desktop,
    /// Clone a published repository into the current directory or a custom path.
    Clone(CloneArgs),
    /// Publish a local repository to Nostr.
    Publish(PublishArgs),
    /// Push the current branch of a published local repository to its grasp servers.
    Sync(SyncArgs),
    /// Delete a published repository from Nostr.
    Delete(DeleteArgs),
}

#[derive(Args)]
struct CloneArgs {
    /// Repository address: `naddr1...`, `nostr:naddr1...` or `30617:<pubkey>:<id>`.
    repo: String,
    /// Destination directory, the repository's name in the current directory when omitted.
    path: Option<PathBuf>,
    #[command(flatten)]
    signing: Signing,
}

#[derive(Args)]
struct PublishArgs {
    /// Repository folder, the current directory when omitted.
    path: Option<PathBuf>,
    /// Name of the repository, the folder's name when omitted.
    #[arg(long)]
    name: Option<String>,
    /// Description of the repository.
    #[arg(long)]
    description: Option<String>,
    /// Default branch, the checked out one when omitted.
    #[arg(long)]
    branch: Option<String>,
    /// Grasp server to publish to; the account's grasp list is used when omitted.
    #[arg(long = "grasp-server", value_name = "URL")]
    grasp_servers: Vec<String>,
    /// Web URL for the repository; repeatable.
    #[arg(long = "web", value_name = "URL")]
    web: Vec<String>,
    /// Hashtag for the repository; repeatable.
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// Upstream repository address (`naddr1...`, `nostr:naddr1...`, `30617:<pubkey>:<id>`) or URL for fork announcements.
    #[arg(long, value_name = "UPSTREAM")]
    upstream: Option<String>,
    /// Maintainer public key (`npub1...`, `nprofile1...`, `nostr:...`, or hex); repeatable.
    #[arg(long = "maintainer", value_name = "PUBKEY")]
    maintainers: Vec<String>,
    /// Publish as a GRASP-08 private repository.
    #[arg(long)]
    private: bool,
    #[command(flatten)]
    signing: Signing,
}

#[derive(Args)]
struct SyncArgs {
    /// Repository folder, the current directory when omitted.
    path: Option<PathBuf>,
    /// Overwrite the remote branch even when it is not a fast-forward.
    #[arg(short, long)]
    force: bool,
    #[command(flatten)]
    signing: Signing,
}

#[derive(Args)]
struct DeleteArgs {
    /// Repository address, or the folder of a published local repository.
    repo: String,
    /// Delete without asking for confirmation.
    #[arg(short, long)]
    yes: bool,
    #[command(flatten)]
    signing: Signing,
}

/// Options of the commands that sign events with the stored identity.
#[derive(Args)]
struct Signing {
    /// Read the passphrase from this file instead of prompting.
    #[arg(long, value_name = "PATH")]
    passphrase_file: Option<PathBuf>,
}

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .init();

    let cli = Cli::parse();

    // A bare `si` lists the commands instead of failing.
    let Some(command) = cli.command else {
        if let Err(error) = Cli::command().print_help() {
            eprintln!("error: failed to write help: {error}");
            std::process::exit(1);
        }

        return;
    };

    gpui_platform::headless().run(move |cx| {
        // The callback runs before the platform's run loop, so the command awaits inside a foreground task.
        cx.spawn(async move |cx| {
            let mut code = 0;

            if let Err(error) = run(command, cx).await {
                eprintln!("error: {error:#}");
                code = 1;
            }

            if let Err(error) = std::io::stdout().flush() {
                eprintln!("error: failed to write output: {error}");
                code = 1;
            }

            // Quitting the platform loop does not carry an exit code, so the process ends here.
            std::process::exit(code);
        })
        .detach();
    });
}

async fn run(command: Command, cx: &mut AsyncApp) -> anyhow::Result<()> {
    match command {
        Command::Desktop => open_desktop(),
        Command::Clone(args) => clone(args, cx).await,
        Command::Publish(args) => publish(args, cx).await,
        Command::Sync(args) => sync(args, cx).await,
        Command::Delete(args) => delete(args, cx).await,
    }
}

/// Launches the desktop app: the `signed` binary built next to this one, else the installed app.
fn open_desktop() -> anyhow::Result<()> {
    if let Some(desktop) = paths::sibling_binary("signed") {
        std::process::Command::new(desktop)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to launch the desktop app")?;
        return Ok(());
    }

    if cfg!(target_os = "macos") {
        // Launch Services finds the app by its bundle identifier wherever it is installed.
        let status = std::process::Command::new("open")
            .args(["-b", APP_ID])
            .status()
            .context("failed to launch the desktop app")?;

        if !status.success() {
            bail!("the desktop app is not installed");
        }

        return Ok(());
    }

    let exe = std::env::current_exe().context("failed to locate this executable")?;

    bail!(
        "the desktop app was not found next to {}; run `cargo run -p signed` instead",
        exe.display()
    )
}

async fn clone(args: CloneArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let repo = args.repo.trim();
    let addr = repo
        .parse::<RepoAddr>()
        .with_context(|| format!("`{repo}` is not a repository address"))?;

    let relay_hints: Vec<RelayUrl> =
        Nip19Coordinate::from_bech32(repo.strip_prefix("nostr:").unwrap_or(repo))
            .map(|coordinate| coordinate.relays)
            .unwrap_or_default();

    let (backend, receiver, _subscription) = open(cx)?;
    let restored_user = try_restore_user(
        &backend,
        &receiver,
        args.signing.passphrase_file.as_deref(),
        cx,
    )
    .await?;

    let mut loaded = load_announcement(&backend, &addr, &relay_hints, cx).await;
    let needs_unlock = restored_user.is_none()
        && cx.update(|cx| backend.read(cx).passphrase_required())
        && (matches!(loaded, Ok(None)) || loaded.is_err());

    if needs_unlock {
        sign_in(
            &backend,
            &receiver,
            args.signing.passphrase_file.as_deref(),
            cx,
        )
        .await?;
        loaded = load_announcement(&backend, &addr, &relay_hints, cx).await;
    }

    let (announcement, _head) =
        loaded?.with_context(|| format!("no announcement of {addr} was found"))?;

    let destination = match args.path {
        Some(path) => path,
        None => std::env::current_dir()?.join(GitCache::checkout_name(
            announcement
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&announcement.id),
        )),
    };

    let auth = if announcement.private {
        sign_in(
            &backend,
            &receiver,
            args.signing.passphrase_file.as_deref(),
            cx,
        )
        .await?;
        let url_strings: Vec<String> = announcement.clone.iter().map(ToString::to_string).collect();
        let auth_task = cx.update(|cx| backend.read(cx).git_http_auth(url_strings, cx));
        Some(auth_task.await?)
    } else {
        None
    };

    let urls = announcement.clone.clone();
    let is_private = announcement.private;

    let clone = {
        let destination = destination.clone();
        cx.background_executor().spawn(async move {
            let repo = Repo::clone(&urls, &destination, auth.as_ref())?;
            if is_private {
                repo.set_nostr_private(true)?;
            }
            Ok::<_, anyhow::Error>(())
        })
    };
    clone.await?;

    let checkouts = cx.update(|cx| CheckoutsStore::global(cx));
    checkouts.update(cx, |checkouts, cx| {
        checkouts.record(destination.clone(), addr.clone(), cx);
    });

    println!(
        "cloned {} into {}",
        announcement.name.as_deref().unwrap_or(&announcement.id),
        destination.display()
    );

    Ok(())
}

async fn publish(args: PublishArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let servers = args
        .grasp_servers
        .iter()
        .map(|url| {
            RelayUrl::parse(url.as_str()).with_context(|| format!("`{url}` is not a relay URL"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let web = args
        .web
        .iter()
        .map(|url| {
            Url::parse(url.as_str()).with_context(|| format!("`{url}` is not a valid web URL"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let maintainers = args
        .maintainers
        .iter()
        .map(|key| {
            PublicKey::parse(key.trim())
                .with_context(|| format!("`{key}` is not a valid public key"))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let options = AnnouncementOptions {
        web,
        hashtags: args.tags,
        upstream: args.upstream,
        maintainers,
    };

    let path = args.path.unwrap_or_else(|| PathBuf::from("."));
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot find the repository folder {}", path.display()))?;

    let name = match args.name {
        Some(name) => name,
        None => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .context("the repository folder has no name")?,
    };

    let (backend, receiver, _subscription) = open(cx)?;
    let user = sign_in(
        &backend,
        &receiver,
        args.signing.passphrase_file.as_deref(),
        cx,
    )
    .await?;

    let branch = match args.branch {
        Some(branch) => Some(branch),
        None => {
            let path = path.clone();
            cx.background_executor()
                .spawn(async move {
                    let repo = Repo::open(&path)?;
                    Ok::<_, anyhow::Error>(repo.current_branch())
                })
                .await?
        }
    };

    let servers = if servers.is_empty() {
        if args.private {
            account_private_git_relays(&backend, user, cx).await?
        } else {
            account_grasp_servers(&backend, user, cx).await?
        }
    } else {
        servers
    };

    let description = args.description.unwrap_or_default();
    let announcement = backend
        .update(cx, |backend, cx| {
            backend.publish_local_repo(
                path,
                &name,
                &description,
                servers,
                branch,
                args.private,
                options,
                cx,
            )
        })
        .await?;

    let addr = announcement.addr();
    let naddr =
        Nip19Coordinate::new(addr.clone().into(), announcement.relays.clone()).to_bech32()?;

    println!(
        "published {}",
        announcement.name.as_deref().unwrap_or(&announcement.id)
    );
    println!("address: {addr}");
    println!("naddr: {naddr}");

    Ok(())
}

/// Reads the account's kind 10318 private Git relays, refusing to fall back to public defaults.
async fn account_private_git_relays(
    backend: &Entity<Backend>,
    user: PublicKey,
    cx: &mut AsyncApp,
) -> anyhow::Result<Vec<RelayUrl>> {
    let (client, signer) = cx.update(|cx| {
        let backend = backend.read(cx);
        (backend.client(), backend.signer())
    });

    let relays = cx
        .background_executor()
        .spawn(async move {
            let list = match user_private_git_relays(&client, &signer, user).await? {
                Some(list) => Some(list),
                None => {
                    if let Err(error) = sync_bootstrap_only(
                        &client,
                        Filters::private_git_relay_list(user).limit(1),
                        Default::default(),
                    )
                    .await
                    {
                        tracing::warn!("failed to sync kind 10318 from bootstrap relays: {error}");
                    }
                    user_private_git_relays(&client, &signer, user).await?
                }
            };
            Ok::<_, anyhow::Error>(list.map(|list| list.relays).unwrap_or_default())
        })
        .await?;

    if relays.is_empty() {
        bail!(
            "private repositories require --grasp-server or a configured private Git relay list (kind 10318)"
        );
    }

    Ok(relays)
}

/// The grasp servers the account published, or the configured defaults while it has none.
async fn account_grasp_servers(
    backend: &Entity<Backend>,
    user: PublicKey,
    cx: &mut AsyncApp,
) -> anyhow::Result<Vec<RelayUrl>> {
    let client = cx.update(|cx| backend.read(cx).client());
    let published = cx
        .background_executor()
        .spawn(async move { signed_state::user_grasp_list_servers(&client, user).await })
        .await;

    let mut urls = match published {
        Ok(servers) if !servers.is_empty() => return Ok(servers),
        Ok(_) => Vec::new(),
        Err(error) => {
            tracing::warn!("failed to load the account's grasp list: {error:#}");
            Vec::new()
        }
    };

    if urls.is_empty() {
        urls = cx.update(|cx| {
            SettingsStore::global(cx)
                .read(cx)
                .settings()
                .grasp_servers
                .servers()
        });
    }

    Ok(urls
        .iter()
        .filter_map(|url| RelayUrl::parse(url).ok())
        .collect())
}

async fn sync(args: SyncArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (backend, receiver, _subscription) = open(cx)?;

    let path = args.path.unwrap_or_else(|| PathBuf::from("."));
    let path = path
        .canonicalize()
        .with_context(|| format!("cannot find the repository folder {}", path.display()))?;
    let addr = local_addr(&path, cx).await?;

    let user = sign_in(
        &backend,
        &receiver,
        args.signing.passphrase_file.as_deref(),
        cx,
    )
    .await?;

    let (mut announcement, head) = load_announcement(&backend, &addr, &[], cx)
        .await?
        .with_context(|| format!("no announcement of {addr} was found"))?;

    if !announcement.can_push(&user) {
        let refresh_addr = addr.clone();
        let relays = announcement.relays.clone();
        let is_private = announcement.private;
        let synced = backend
            .update(cx, |backend, cx| {
                backend.reconcile_announcement(refresh_addr, relays, is_private, cx)
            })
            .await?;
        announcement = synced.announcement;
    }

    if !announcement.can_push(&user) {
        bail!("only the repository's owner or a maintainer can sync it");
    }

    let (branch, commit) = {
        let path = path.clone();
        cx.background_executor()
            .spawn(async move {
                let repo = Repo::open(&path)?;
                let branch = repo
                    .current_branch()
                    .context("the checkout has a detached HEAD")?;
                let commit = repo.head().context("the checkout has no commits")?;
                Ok::<_, anyhow::Error>((branch, commit))
            })
            .await?
    };

    let outcome = backend
        .update(cx, |backend, cx| {
            backend.push_checkout_commit(announcement, path, head, commit.clone(), args.force, cx)
        })
        .await?;

    if let Some(sync) = &outcome.announcement_sync {
        if let Some(warning) = sync.warning() {
            eprintln!("warning: {warning}");
        } else if sync.republished_count() > 0 {
            println!("{}", sync.summary());
        }
    }

    println!(
        "synced {branch} up to {}",
        commit.get(..8).unwrap_or(&commit)
    );

    if let Some(warning) = outcome.partial_warning() {
        eprintln!("warning: {warning}");
    }

    Ok(())
}

/// The address a local repository was published under, from its NIP-34 markers.
async fn local_addr(path: &Path, cx: &AsyncApp) -> anyhow::Result<RepoAddr> {
    let binding = {
        let path = path.to_path_buf();
        cx.background_executor()
            .spawn(async move {
                let repo = Repo::open(&path)?;
                Ok::<_, anyhow::Error>(repo.nip34_binding())
            })
            .await?
    };

    binding
        .and_then(|binding| Some(RepoAddr::new(binding.owner?, binding.identifier?)))
        .with_context(|| {
            format!(
                "{} is not published to Nostr yet; run `si publish` first",
                path.display()
            )
        })
}

async fn delete(args: DeleteArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (backend, receiver, _subscription) = open(cx)?;

    let repo = args.repo.trim();
    let addr = match repo.parse::<RepoAddr>() {
        Ok(addr) => addr,
        Err(_) => {
            let path = Path::new(repo);

            if !path.is_dir() {
                bail!("`{repo}` is neither a repository address nor a local repository folder");
            }

            local_addr(path, cx).await?
        }
    };

    sign_in(
        &backend,
        &receiver,
        args.signing.passphrase_file.as_deref(),
        cx,
    )
    .await?;

    let question = format!(
        "Delete {addr}? This removes its announcement, state and activity from Nostr and cannot be \
         undone"
    );

    if !args.yes && !confirm(&question)? {
        bail!("aborted; pass --yes to delete without a prompt");
    }

    backend
        .update(cx, |backend, cx| {
            backend.delete_repository(addr.clone(), cx)
        })
        .await?;

    println!("deleted {addr}");

    Ok(())
}

/// Asks a yes/no question on the terminal, answering no when stdin is closed.
fn confirm(question: &str) -> anyhow::Result<bool> {
    eprint!("{question} [y/N]: ");
    std::io::stderr().flush()?;

    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;

    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}
