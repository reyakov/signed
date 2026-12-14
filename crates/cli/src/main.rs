use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context as _, bail};
use clap::{Args, CommandFactory as _, Parser, Subcommand};
use gpui::{AsyncApp, Entity};
use nostr::nips::nip19::{Nip19Coordinate, Nip19Event};
use nostr::prelude::{
    Event, EventId, FromBech32 as _, Kind, PublicKey, RelayUrl, ToBech32 as _, Url,
};
use paths::APP_ID;
use settings::SettingsStore;
use signed_cli::{load_announcement, open, sign_in, try_restore_user};
use signed_core::{
    Announcement, AnnouncementOptions, Filters, GitEvent as _, RepoAddr, RepoStatus,
};
use signed_git::{GitCache, Repo};
use signed_state::{
    Backend, BackendEvent, CheckoutsStore, PrCheckoutSpec, RepoStore, sync_bootstrap_only,
    user_private_git_relays,
};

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
    /// Show per-grasp-server announcement freshness for a repository.
    Status(StatusArgs),
    /// Delete a published repository from Nostr.
    Delete(DeleteArgs),
    /// Inspect, check out, and remove pull request worktrees.
    Pr(PrArgs),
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
struct StatusArgs {
    /// Repository address (`naddr1...`, `nostr:naddr1...`, `30617:<pubkey>:<id>`) or local folder.
    repo: Option<String>,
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

#[derive(Args)]
struct PrArgs {
    #[command(subcommand)]
    command: PrCommand,
}

#[derive(Subcommand)]
enum PrCommand {
    /// List pull requests for a repository.
    List(PrListArgs),
    /// Check out a pull request into a linked git worktree.
    Checkout(PrCheckoutArgs),
    /// Remove a pull request worktree and its `pr/` branch.
    Remove(PrRemoveArgs),
}

#[derive(Args)]
struct PrListArgs {
    /// Repository address (`naddr1...`, `nostr:naddr1...`, `30617:<pubkey>:<id>`) or local folder.
    repo: Option<String>,
    /// Include closed, applied, and draft pull requests.
    #[arg(short, long)]
    all: bool,
    #[command(flatten)]
    signing: Signing,
}

#[derive(Args)]
struct PrCheckoutArgs {
    /// Pull request event id (hex, prefix, `nevent1...`, or `note1...`).
    pr: String,
    /// Repository address (`naddr1...`, `nostr:naddr1...`, `30617:<pubkey>:<id>`) or local folder.
    #[arg(short, long)]
    repo: Option<String>,
    /// Custom destination directory for the linked worktree.
    #[arg(short, long)]
    path: Option<PathBuf>,
    /// Update an existing worktree to the pull request's latest commit or patch.
    #[arg(short, long)]
    update: bool,
    #[command(flatten)]
    signing: Signing,
}

#[derive(Args)]
struct PrRemoveArgs {
    /// Pull request event id (hex, prefix, `nevent1...`, `note1...`) or `pr/...` branch name.
    pr: String,
    /// Repository address (`naddr1...`, `nostr:naddr1...`, `30617:<pubkey>:<id>`) or local folder.
    #[arg(short, long)]
    repo: Option<String>,
    /// Remove even if the worktree has uncommitted or untracked changes.
    #[arg(short, long)]
    force: bool,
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
        Command::Status(args) => status(args, cx).await,
        Command::Delete(args) => delete(args, cx).await,
        Command::Pr(args) => match args.command {
            PrCommand::List(args) => pr_list(args, cx).await,
            PrCommand::Checkout(args) => pr_checkout(args, cx).await,
            PrCommand::Remove(args) => pr_remove(args, cx).await,
        },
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
    let (client, signer, bootstrap, lookup) = cx.update(|cx| {
        let backend = backend.read(cx);
        (
            backend.client(),
            backend.signer(),
            backend.bootstrap_relays().to_vec(),
            backend.lookup_relays().to_vec(),
        )
    });

    let relays = cx
        .background_executor()
        .spawn(async move {
            let list = match user_private_git_relays(&client, &signer, user).await? {
                Some(list) => Some(list),
                None => {
                    if let Err(error) = sync_bootstrap_only(
                        &client,
                        &bootstrap,
                        &lookup,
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

async fn resolve_cli_repo(
    repo_arg: Option<&str>,
    cx: &AsyncApp,
) -> anyhow::Result<(RepoAddr, Vec<RelayUrl>, Option<PathBuf>)> {
    if let Some(raw) = repo_arg.map(str::trim).filter(|value| !value.is_empty()) {
        if let Ok(addr) = raw.parse::<RepoAddr>() {
            let relay_hints =
                Nip19Coordinate::from_bech32(raw.strip_prefix("nostr:").unwrap_or(raw))
                    .map(|coordinate| coordinate.relays)
                    .unwrap_or_default();

            let addr_str = addr.to_string();
            let recorded_checkout = cx.update(|cx| {
                SettingsStore::global(cx)
                    .read(cx)
                    .settings()
                    .checkouts
                    .records
                    .iter()
                    .filter(|record| record.addr == addr_str && record.path.is_dir())
                    .max_by_key(|record| record.last_used)
                    .map(|record| record.path.clone())
            });

            return Ok((addr, relay_hints, recorded_checkout));
        }

        let path = Path::new(raw);
        if path.is_dir() {
            let canonical = path
                .canonicalize()
                .with_context(|| format!("cannot find the repository folder {}", path.display()))?;

            let (main_path, binding) = cx
                .background_executor()
                .spawn(async move {
                    let repo = Repo::discover(&canonical)?;
                    let main_path = repo.main_worktree_path()?.unwrap_or(canonical);
                    let binding = repo.nip34_binding();
                    Ok::<_, anyhow::Error>((main_path, binding))
                })
                .await?;

            let addr = binding
                .and_then(|binding| Some(RepoAddr::new(binding.owner?, binding.identifier?)))
                .with_context(|| {
                    format!(
                        "{} is not published to Nostr yet; run `si publish` first",
                        main_path.display()
                    )
                })?;

            return Ok((addr, Vec::new(), Some(main_path)));
        }

        bail!("`{raw}` is neither a repository address nor a local repository folder");
    }

    let discovered = cx
        .background_executor()
        .spawn(async move {
            let Ok(repo) = Repo::discover(Path::new(".")) else {
                return Ok::<_, anyhow::Error>(None);
            };
            let main_path = match repo.main_worktree_path()? {
                Some(path) => path,
                None => std::env::current_dir()?,
            };
            let Some(binding) = repo.nip34_binding() else {
                return Ok(None);
            };
            let Some((owner, identifier)) = binding.owner.zip(binding.identifier) else {
                return Ok(None);
            };
            Ok(Some((RepoAddr::new(owner, identifier), main_path)))
        })
        .await?;

    let (addr, main_path) =
        discovered.context("not inside a published repository, pass --repo <naddr|path>")?;

    Ok((addr, Vec::new(), Some(main_path)))
}

async fn load_cli_announcement(
    backend: &Entity<Backend>,
    receiver: &flume::Receiver<BackendEvent>,
    addr: &RepoAddr,
    relay_hints: &[RelayUrl],
    signing: &Signing,
    cx: &mut AsyncApp,
) -> anyhow::Result<(Announcement, Option<String>)> {
    let restored_user =
        try_restore_user(backend, receiver, signing.passphrase_file.as_deref(), cx).await?;

    let mut loaded = load_announcement(backend, addr, relay_hints, cx).await;
    let needs_unlock = restored_user.is_none()
        && cx.update(|cx| backend.read(cx).passphrase_required())
        && (matches!(loaded, Ok(None)) || loaded.is_err());

    if needs_unlock {
        sign_in(backend, receiver, signing.passphrase_file.as_deref(), cx).await?;
        loaded = load_announcement(backend, addr, relay_hints, cx).await;
    }

    loaded?.with_context(|| format!("no announcement of {addr} was found"))
}

fn resolve_pr_event<'a>(query: &str, pull_requests: &'a [Event]) -> anyhow::Result<&'a Event> {
    let trimmed = query.trim();
    let roots: Vec<&Event> = pull_requests
        .iter()
        .filter(|event| event.kind == Kind::GitPullRequest)
        .collect();

    let exact_id = EventId::parse(trimmed).ok().or_else(|| {
        Nip19Event::from_bech32(trimmed.strip_prefix("nostr:").unwrap_or(trimmed))
            .ok()
            .map(|event| event.event_id)
    });

    if let Some(event_id) = exact_id {
        return roots
            .into_iter()
            .find(|event| event.id == event_id)
            .with_context(|| format!("pull request `{trimmed}` not found"));
    }

    if trimmed.len() < 4 || !trimmed.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!(
            "invalid pull request id `{trimmed}`: pass an event id, `nevent1...`, or at least 4 hex characters"
        );
    }

    let prefix = trimmed.to_ascii_lowercase();
    let matches: Vec<&Event> = roots
        .into_iter()
        .filter(|event| event.id.to_hex().starts_with(&prefix))
        .collect();

    match matches.as_slice() {
        [] => bail!("pull request `{trimmed}` not found"),
        [only] => Ok(only),
        many => {
            let ids = many
                .iter()
                .map(|event| {
                    let hex = event.id.to_hex();
                    hex.get(..8).unwrap_or(&hex).to_owned()
                })
                .collect::<Vec<_>>()
                .join(", ");
            bail!("pull request prefix `{trimmed}` is ambiguous: {ids}")
        }
    }
}

fn status_label(status: RepoStatus) -> &'static str {
    match status {
        RepoStatus::Open => "open",
        RepoStatus::Applied => "applied",
        RepoStatus::Closed => "closed",
        RepoStatus::Draft => "draft",
    }
}

fn format_pr_list_line(
    short: &str,
    status: &str,
    branch: &str,
    subject: &str,
    labels: &[String],
    worktree_path: Option<&Path>,
) -> String {
    let mut line = format!("{short}  {status}  {branch}  {subject}");

    if !labels.is_empty() {
        line.push_str(&format!("  [{}]", labels.join(", ")));
    }

    if let Some(path) = worktree_path {
        line.push_str(&format!("  [worktree: {}]", path.display()));
    }

    line
}

async fn pr_list(args: PrListArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (backend, receiver, _subscription) = open(cx)?;
    let (addr, relay_hints, base_repo) = resolve_cli_repo(args.repo.as_deref(), cx).await?;
    let (announcement, default_branch) =
        load_cli_announcement(&backend, &receiver, &addr, &relay_hints, &args.signing, cx).await?;

    let activity = backend
        .read_with(cx, |backend, cx| {
            backend.load_repo_activity(announcement.clone(), cx)
        })
        .await?;

    let maintainers = announcement.effective_maintainers();
    let mut statuses_by_root: HashMap<EventId, Vec<&Event>> = HashMap::new();

    for event in &activity.statuses {
        for tag in event.tags.iter() {
            if matches!(tag.kind(), "e" | "E")
                && let Some(id) = tag.content().and_then(|hex| EventId::from_hex(hex).ok())
            {
                statuses_by_root.entry(id).or_default().push(event);
            }
        }
    }

    let mut rows: Vec<(String, &'static str, String, String, Vec<String>)> = Vec::new();
    for root in activity
        .pull_requests
        .iter()
        .filter(|event| event.kind == Kind::GitPullRequest)
    {
        let root_statuses = statuses_by_root
            .get(&root.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let status = RepoStatus::latest(root_statuses.iter().copied(), &root.pubkey, &maintainers)
            .and_then(|event| RepoStatus::from_kind(event.kind))
            .unwrap_or(RepoStatus::Open);

        if !args.all && status != RepoStatus::Open {
            continue;
        }

        let spec = PrCheckoutSpec::from_events(
            root,
            &activity.pull_requests,
            &activity.patches,
            Some(&announcement),
            default_branch.as_deref(),
        );

        let hex = root.id.to_hex();
        let short = hex.get(..8).unwrap_or(&hex).to_owned();

        rows.push((
            short,
            status_label(status),
            spec.branch,
            root.activity_subject(),
            root.labels(),
        ));
    }

    let local_candidates: Vec<PathBuf> = base_repo.into_iter().collect();
    let branches: Vec<String> = rows
        .iter()
        .map(|(_, _, branch, _, _)| branch.clone())
        .collect();

    let worktrees = cx
        .background_executor()
        .spawn(async move {
            branches
                .into_iter()
                .map(|branch| {
                    RepoStore::inspect_pr_worktree_blocking(&addr, &branch, &local_candidates)
                })
                .collect::<Vec<_>>()
        })
        .await;

    for ((short, status, branch, subject, labels), worktree) in rows.into_iter().zip(worktrees) {
        let worktree_path = worktree.as_ref().map(|item| item.path.as_path());
        println!(
            "{}",
            format_pr_list_line(&short, status, &branch, &subject, &labels, worktree_path)
        );
    }

    Ok(())
}

async fn pr_checkout(args: PrCheckoutArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (backend, receiver, _subscription) = open(cx)?;
    let (addr, relay_hints, base_repo) = resolve_cli_repo(args.repo.as_deref(), cx).await?;
    let (announcement, default_branch) =
        load_cli_announcement(&backend, &receiver, &addr, &relay_hints, &args.signing, cx).await?;

    let activity = backend
        .read_with(cx, |backend, cx| {
            backend.load_repo_activity(announcement.clone(), cx)
        })
        .await?;

    let root = resolve_pr_event(&args.pr, &activity.pull_requests)?;
    let spec = PrCheckoutSpec::from_events(
        root,
        &activity.pull_requests,
        &activity.patches,
        Some(&announcement),
        default_branch.as_deref(),
    );

    let auth = if announcement.private {
        sign_in(
            &backend,
            &receiver,
            args.signing.passphrase_file.as_deref(),
            cx,
        )
        .await?;
        let url_strings: Vec<String> = spec.clone_urls.iter().map(ToString::to_string).collect();
        let auth_task = cx.update(|cx| backend.read(cx).git_http_auth(url_strings, cx));
        Some(auth_task.await?)
    } else {
        None
    };

    let worktree_path = args.path;
    let update = args.update;

    let worktree = cx
        .background_executor()
        .spawn(async move {
            RepoStore::checkout_pr_worktree_blocking(
                &addr,
                &spec,
                base_repo.as_deref(),
                worktree_path.as_deref(),
                update,
                auth.as_ref(),
            )
        })
        .await?;

    println!("branch: {}", worktree.branch);
    println!("worktree: {}", worktree.path.display());

    if let Some(head) = &worktree.head {
        println!("commit: {head}");
    }

    if worktree.mirror_backed {
        println!("source: mirror");
    }

    Ok(())
}

async fn pr_remove(args: PrRemoveArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (backend, receiver, _subscription) = open(cx)?;
    let (addr, relay_hints, base_repo) = resolve_cli_repo(args.repo.as_deref(), cx).await?;

    let query = args.pr.trim();
    let branch = if query.starts_with("pr/") {
        query.to_owned()
    } else {
        let (announcement, _default_branch) =
            load_cli_announcement(&backend, &receiver, &addr, &relay_hints, &args.signing, cx)
                .await?;

        let activity = backend
            .read_with(cx, |backend, cx| {
                backend.load_repo_activity(announcement, cx)
            })
            .await?;

        let root = resolve_pr_event(query, &activity.pull_requests)?;

        Repo::pr_branch_name(
            &root.id.to_hex(),
            root.branch_name().as_deref(),
            &root.activity_subject(),
        )
    };

    let force = args.force;
    let removed_path = cx
        .background_executor()
        .spawn(async move {
            let mut candidates: Vec<PathBuf> = Vec::new();

            if let Some(path) = base_repo {
                candidates.push(path);
            }

            if GitCache::global().open(&addr)?.is_some() {
                candidates.push(GitCache::global().repo_path(&addr));
            }

            for candidate in candidates {
                let Ok(repo) = Repo::open(&candidate) else {
                    continue;
                };

                if let Some(worktree) = repo.worktree_for_branch(&branch)? {
                    if worktree.is_main {
                        bail!("cannot remove the main repository worktree");
                    }
                    repo.remove_worktree(&worktree.path, Some(&branch), force)?;
                    return Ok::<_, anyhow::Error>((branch, worktree.path));
                }
            }

            bail!("no worktree found for branch `{branch}`")
        })
        .await?;

    println!("removed {} ({})", removed_path.0, removed_path.1.display());

    Ok(())
}

fn short_hex(id: &EventId) -> String {
    let hex = id.to_hex();
    hex.get(..8).unwrap_or(&hex).to_owned()
}

fn format_status_lines(freshness: &signed_state::AnnouncementFreshness) -> Vec<String> {
    let display_name = freshness
        .announcement
        .name
        .as_deref()
        .unwrap_or(&freshness.announcement.id);

    let mut lines = vec![
        format!("repo: {display_name} ({})", freshness.announcement.addr()),
        format!(
            "latest: {} ({})",
            short_hex(&freshness.announcement.event_id),
            utils::relative_time(freshness.announcement.created_at),
        ),
        format!("relays: {}", freshness.summary()),
    ];

    if !freshness.relays.is_empty() {
        lines.push(String::new());
        let url_width = freshness
            .relays
            .iter()
            .map(|entry| entry.relay.as_str().len())
            .max()
            .unwrap_or(0);

        for entry in &freshness.relays {
            let url = entry.relay.as_str();
            let line = match &entry.status {
                signed_state::AnnouncementFreshnessStatus::UpToDate {
                    event_id,
                    created_at,
                } => format!(
                    "{url:<url_width$}  {:<11}  {} ({})",
                    "up-to-date",
                    short_hex(event_id),
                    utils::relative_time(*created_at),
                ),
                signed_state::AnnouncementFreshnessStatus::Stale {
                    event_id,
                    created_at,
                } => format!(
                    "{url:<url_width$}  {:<11}  {} ({})",
                    "stale",
                    short_hex(event_id),
                    utils::relative_time(*created_at),
                ),
                signed_state::AnnouncementFreshnessStatus::Missing => {
                    format!("{url:<url_width$}  missing")
                }
                signed_state::AnnouncementFreshnessStatus::Unreachable(reason) => format!(
                    "{url:<url_width$}  {:<11}  {}",
                    "unreachable",
                    utils::flatten_whitespace(reason),
                ),
            };
            lines.push(line);
        }
    }

    lines
}

async fn status(args: StatusArgs, cx: &mut AsyncApp) -> anyhow::Result<()> {
    let (backend, receiver, _subscription) = open(cx)?;
    let (addr, relay_hints, _base_repo) = resolve_cli_repo(args.repo.as_deref(), cx).await?;
    let (announcement, _default_branch) =
        load_cli_announcement(&backend, &receiver, &addr, &relay_hints, &args.signing, cx).await?;

    let mut seen = std::collections::HashSet::new();
    let hints: Vec<RelayUrl> = relay_hints
        .into_iter()
        .chain(announcement.relays.iter().cloned())
        .filter(|relay| seen.insert(relay.clone()))
        .collect();

    let freshness = backend
        .update(cx, |backend, cx| {
            backend.inspect_announcement_freshness(addr, hints, announcement.private, cx)
        })
        .await?;

    for line in format_status_lines(&freshness) {
        println!("{line}");
    }

    Ok(())
}
