//! `git-remote-nostr`: the git remote helper for `nostr://` URLs.

use std::collections::HashSet;
use std::io::{self, BufRead as _, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use gpui::AsyncApp;
use nostr::prelude::*;
use signed_cli::{load_announcement, open, sign_in, try_restore_user};
use signed_core::{Announcement, RepoAddr, git_http_authorization, nip11_supports_grasp08};
use signed_git::{GitHttpAuth, NostrOwner, Repo};
use signed_state::{Backend, GitRef, SyncState, grasp_clone_url, stage_state_event};

/// Where the answer of a request goes.
type Reply<T> = flume::Sender<anyhow::Result<T>>;

/// Work the git side needs the app's Nostr backend for.
enum Request {
    /// Loads the announcement of a repository the URL names no relay for.
    Announce(RepoAddr, Reply<Announcement>),
    /// Signs a GRASP-08 NIP-98 HTTP `Authorization` header for a private Git endpoint.
    HttpAuth { url: Url, reply: Reply<String> },
    /// Signs the state of a push, stages it at the grasp relay, and reports whether the repo is private.
    Stage {
        identifier: String,
        relay: RelayUrl,
        refs: Vec<GitRef>,
        head: Option<String>,
        reply: Reply<bool>,
    },
    /// Fans the staged state out to the relays once a grasp server accepted the push.
    Broadcast {
        private: bool,
        relays: Vec<RelayUrl>,
        staged_relay: RelayUrl,
        reply: Reply<()>,
    },
}

/// What one `push` command changes on the server.
enum Update {
    Delete(String),
    Set(GitRef),
}

/// The repository a `nostr://` URL names.
struct Remote {
    owner: PublicKey,
    identifier: String,
    relays: Vec<RelayUrl>,
    private: bool,
}

/// One parsed `push` refspec line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PushSpec<'a> {
    force: bool,
    source: &'a str,
    target: &'a str,
}

/// The state a batch of `push` commands has to declare.
struct Push {
    /// Push command lines that passed local fast-forward checks.
    accepted: Vec<String>,
    /// `(target, reason)` pairs refused locally before staging or forwarding.
    rejected: Vec<(String, String)>,
    /// The refs the server holds once accepted updates change branches or tags.
    state: Option<Vec<GitRef>>,
    /// The branch the local repository has checked out, the last resort for the default branch.
    local_head: Option<String>,
}

/// The channel to the Nostr side, which runs on the main thread.
#[derive(Clone)]
struct NostrChannel(flume::Sender<Request>);

/// The `git remote-http` process that serves the grasp URL.
struct Transport {
    child: Child,
    commands: Option<ChildStdin>,
    replies: BufReader<ChildStdout>,
}

/// Relays git's commands to the transport, staging the state of pushes.
struct Proxy {
    nostr: NostrChannel,
    remote: Remote,
    relay: RelayUrl,
    endpoint: Url,
    auth: Option<GitHttpAuth>,
    private: bool,
    transport: Transport,
    git_commands: BufReader<io::StdinLock<'static>>,
    git_replies: BufWriter<io::StdoutLock<'static>>,
    advertised: Vec<GitRef>,
    /// The default branch the server advertised.
    head: Option<String>,
    listed: bool,
    dry_run: bool,
    force: bool,
    atomic: bool,
}

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(tracing::Level::WARN)
        .init();

    let mut arguments = std::env::args_os().skip(1);
    let parsed = (
        arguments.next().map(|argument| argument.into_string()),
        arguments.next().map(|argument| argument.into_string()),
        arguments.next(),
    );

    let (Some(Ok(remote_name)), Some(Ok(url)), None) = parsed else {
        eprintln!("usage: git-remote-nostr <remote> <url>");
        std::process::exit(2);
    };

    let (sender, requests) = flume::unbounded();
    let nostr = NostrChannel(sender);

    std::thread::spawn(move || {
        // The platform loop on the main thread never returns, so the process ends here.
        let code = match serve(&remote_name, &url, nostr.clone()) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("error: {error:#}");
                1
            }
        };

        // The main thread ends the process once the channel is gone, so it lives until here.
        drop(nostr);

        std::process::exit(code);
    });

    // The platform starts only when a command needs Nostr, so a fetch never opens the app's stores.
    let Ok(first) = requests.recv() else {
        return;
    };

    gpui_platform::headless().run(move |cx| {
        cx.spawn(async move |cx| answer(first, requests, cx).await)
            .detach();
    });
}

/// Converts a relay `ws://`/`wss://` URL to its NIP-11 HTTP(S) document URL.
fn relay_nip11_url(relay: &RelayUrl) -> Option<String> {
    let parsed = Url::parse(relay.as_str()).ok()?;
    let host = parsed.host_str()?;

    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();

    let scheme = if relay.scheme().is_secure() {
        "https"
    } else {
        "http"
    };

    let path = parsed.path();
    let suffix = if path.is_empty() { "/" } else { path };

    Some(format!("{scheme}://{host}{port}{suffix}"))
}

/// Probes a relay's NIP-11 document to check whether it advertises GRASP-08 support.
fn probe_grasp08_relay(relay: &RelayUrl) -> bool {
    let Some(url) = relay_nip11_url(relay) else {
        return false;
    };

    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return false;
    };

    let Ok(response) = client
        .get(url)
        .header("Accept", "application/nostr+json")
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
    else {
        return false;
    };

    let Ok(body) = response.text() else {
        return false;
    };

    nip11_supports_grasp08(&body)
}

/// Runs the git side of the helper until git ends the session.
fn serve(remote_name: &str, url: &str, nostr: NostrChannel) -> Result<i32> {
    let remote = Remote::resolve(url, &nostr)?;
    let (relay, endpoint) = remote.endpoint()?;

    let auth = if remote.private {
        let header = nostr.ask(|reply| Request::HttpAuth {
            url: endpoint.clone(),
            reply,
        })?;
        Some(GitHttpAuth::single(endpoint.as_str(), header))
    } else {
        None
    };

    let transport = Transport::start(remote_name, endpoint.as_str(), auth.as_ref())?;
    let private = remote.private;

    Proxy {
        nostr,
        remote,
        relay,
        endpoint,
        auth,
        private,
        transport,
        git_commands: BufReader::new(io::stdin().lock()),
        git_replies: BufWriter::new(io::stdout().lock()),
        advertised: Vec::new(),
        head: None,
        listed: false,
        dry_run: false,
        force: false,
        atomic: false,
    }
    .run()
}

/// Looks up the public key a NIP-05 address names.
fn resolve_nip05(address: &Nip05Address) -> Result<PublicKey> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("failed to build the NIP-05 client")?;

    let json = client
        .get(address.url().clone())
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::text)
        .with_context(|| format!("failed to look up the NIP-05 address {address}"))?;

    Nip05Profile::from_raw_json(address, &json)
        .map(|profile| profile.public_key)
        .with_context(|| format!("{address} does not name a Nostr public key"))
}

/// Answers the proxy's requests with the app's identity and nostr backend.
async fn answer(first: Request, requests: flume::Receiver<Request>, cx: &mut AsyncApp) {
    let (backend, events, _subscription) = match open(cx) {
        Ok(opened) => opened,
        Err(error) => {
            // Nothing can be answered without the app's stores.
            first.fail(error);
            while let Ok(request) = requests.recv_async().await {
                request.fail(anyhow!("the nostr backend did not start"));
            }

            return;
        }
    };

    let mut staged: Option<Event> = None;
    let mut pending = Some(first);

    while let Some(request) = match pending.take() {
        Some(first) => Some(first),
        None => requests.recv_async().await.ok(),
    } {
        match request {
            Request::Announce(addr, reply) => {
                let restored = try_restore_user(&backend, &events, None, cx).await;
                let mut loaded = load_announcement(&backend, &addr, &[], cx).await;

                let needs_unlock = matches!(restored, Ok(None))
                    && cx.update(|cx| backend.read(cx).passphrase_required())
                    && (matches!(loaded, Ok(None)) || loaded.is_err());

                if needs_unlock && sign_in(&backend, &events, None, cx).await.is_ok() {
                    loaded = load_announcement(&backend, &addr, &[], cx).await;
                }

                let found = loaded
                    .and_then(|found| {
                        found.with_context(|| format!("no announcement of {addr} was found"))
                    })
                    .map(|(announcement, _head)| announcement);

                reply.send(found).ok();
            }
            Request::HttpAuth { url, reply } => {
                let result = async {
                    sign_in(&backend, &events, None, cx)
                        .await
                        .with_context(|| "could not unlock the identity")?;
                    let signer = cx.update(|cx| backend.read(cx).signer());
                    cx.background_executor()
                        .spawn(async move {
                            git_http_authorization(url.as_str(), &signer)
                                .await?
                                .with_context(|| {
                                    format!("cannot build NIP-98 authorization for {url}")
                                })
                        })
                        .await
                }
                .await;

                reply.send(result).ok();
            }
            Request::Stage {
                identifier,
                relay,
                refs,
                head,
                reply,
            } => {
                let result = async {
                    let user = sign_in(&backend, &events, None, cx)
                        .await
                        .with_context(|| "could not unlock the identity")?;

                    let (client, signer) = cx.update(|cx| {
                        let backend = backend.read(cx);
                        (backend.client(), backend.signer())
                    });

                    cx.background_executor()
                        .spawn(async move {
                            let is_private = Backend::repo_is_private(&client, &identifier, &user)
                                .await
                                .unwrap_or(false);
                            let event = SyncState::build(&identifier, &refs, head.as_deref())
                                .finalize_async(&signer)
                                .await?;

                            client.add_relay(&relay).and_connect().await?;
                            stage_state_event(&client, &event, &relay).await?;

                            Ok::<(Event, bool), anyhow::Error>((event, is_private))
                        })
                        .await
                }
                .await;

                let reply_value = match result {
                    Ok((event, is_private)) => {
                        staged = Some(event);
                        Ok(is_private)
                    }
                    Err(error) => {
                        staged = None;
                        Err(error)
                    }
                };
                // Sending fails only once git stopped waiting.
                reply.send(reply_value).ok();
            }
            Request::Broadcast {
                private,
                relays,
                staged_relay,
                reply,
            } => {
                let result = match staged.take() {
                    None => Ok(()),
                    Some(event) => {
                        let (client, excluded_private) = cx.update(|cx| {
                            let backend = backend.read(cx);
                            (
                                backend.client(),
                                backend
                                    .private_git_relays()
                                    .iter()
                                    .cloned()
                                    .collect::<HashSet<RelayUrl>>(),
                            )
                        });

                        cx.background_executor()
                            .spawn(async move {
                                if private {
                                    let remaining: Vec<RelayUrl> = relays
                                        .into_iter()
                                        .filter(|relay| relay != &staged_relay)
                                        .collect();
                                    if !remaining.is_empty() {
                                        Backend::publish_to_relays(&client, &event, &remaining)
                                            .await?;
                                    }
                                } else {
                                    Backend::publish_public(&client, &event, &excluded_private)
                                        .await?;
                                }

                                Ok::<(), anyhow::Error>(())
                            })
                            .await
                    }
                };

                reply.send(result).ok();
            }
        }
    }
}

impl Request {
    /// Answers with `error`, for when the app's stores cannot be opened.
    fn fail(self, error: anyhow::Error) {
        match self {
            Self::Announce(_, reply) => {
                reply.send(Err(error)).ok();
            }
            Self::HttpAuth { reply, .. } => {
                reply.send(Err(error)).ok();
            }
            Self::Stage { reply, .. } => {
                reply.send(Err(error)).ok();
            }
            Self::Broadcast { reply, .. } => {
                reply.send(Err(error)).ok();
            }
        }
    }
}

impl NostrChannel {
    /// Sends a request and waits for its answer.
    fn ask<T>(&self, make: impl FnOnce(Reply<T>) -> Request) -> Result<T> {
        let (reply, receiver) = flume::unbounded();

        self.0
            .send(make(reply))
            .map_err(|_| anyhow!("the Nostr side of the helper stopped"))?;

        receiver
            .recv()
            .map_err(|_| anyhow!("the Nostr side of the helper stopped"))?
    }
}

impl Remote {
    /// Resolves the owner and relays of the repository a `nostr://` URL names.
    fn resolve(url: &str, nostr: &NostrChannel) -> Result<Self> {
        let parsed = Repo::parse_nostr_url(url)
            .with_context(|| format!("`{url}` is not a nostr repository URL"))?;

        let owner = match parsed.owner {
            NostrOwner::PublicKey(public_key) => public_key,
            NostrOwner::Nip05(address) => resolve_nip05(&address)?,
        };

        let (relays, private) = if parsed.relays.is_empty() {
            let addr = RepoAddr::new(owner, parsed.identifier.clone());
            let announcement = nostr.ask(|reply| Request::Announce(addr, reply))?;
            (announcement.relays, announcement.private)
        } else {
            let private = Proxy::repository()
                .ok()
                .is_some_and(|repo| repo.is_nostr_private())
                || parsed.relays.first().is_some_and(probe_grasp08_relay);
            (parsed.relays, private)
        };

        Ok(Self {
            owner,
            identifier: parsed.identifier,
            relays,
            private,
        })
    }

    /// The first relay that serves the repository over smart HTTP, with the git URL it serves.
    fn endpoint(&self) -> Result<(RelayUrl, Url)> {
        let owner = self.owner.to_bech32()?;

        self.relays
            .iter()
            .find_map(|relay| {
                grasp_clone_url(relay, &owner, &self.identifier).map(|url| (relay.clone(), url))
            })
            .with_context(|| {
                format!(
                    "no grasp server is known for {}, use a nostr:// URL with a relay hint",
                    self.identifier
                )
            })
    }
}

impl Update {
    /// The full name of the ref the update changes.
    fn name(&self) -> &str {
        match self {
            Self::Delete(name) => name,
            Self::Set(git_ref) => &git_ref.name,
        }
    }

    /// Whether the update changes a branch or a tag, which the state event declares.
    fn is_state_ref(&self) -> bool {
        self.name().starts_with("refs/heads/") || self.name().starts_with("refs/tags/")
    }

    /// The ref the update sets, `None` for a deletion.
    fn as_set(&self) -> Option<&GitRef> {
        match self {
            Self::Delete(_) => None,
            Self::Set(git_ref) => Some(git_ref),
        }
    }
}

impl Push {
    /// Splits a `push` command line into its force flag, source and target.
    fn parse(line: &str) -> Result<PushSpec<'_>> {
        let spec = line
            .strip_prefix("push ")
            .with_context(|| format!("`{line}` is not a push command"))?;

        let (force, spec) = match spec.strip_prefix('+') {
            Some(rest) => (true, rest),
            None => (false, spec),
        };

        let (source, target) = spec
            .split_once(':')
            .with_context(|| format!("`{spec}` is not a push refspec"))?;

        Ok(PushSpec {
            force,
            source,
            target,
        })
    }

    /// Applies a batch of `push` commands to the refs the server advertised.
    fn new(
        batch: &[String],
        advertised: &[GitRef],
        dry_run: bool,
        force: bool,
        atomic: bool,
        repository: &Repo,
    ) -> Result<Self> {
        let mut updates = Vec::new();
        let mut accepted = Vec::new();
        let mut rejected = Vec::new();

        for line in batch {
            let spec = Self::parse(line)?;

            if spec.source.is_empty() {
                updates.push(Update::Delete(spec.target.to_owned()));
                accepted.push(line.clone());
                continue;
            }

            let oid = repository.resolve(spec.source)?;
            let git_ref = GitRef::new(spec.target, &oid)?;

            if !(force || spec.force)
                && let Some(existing) = advertised.iter().find(|r| r.name == spec.target)
                && let Some(rejection) = repository.check_fast_forward(
                    spec.target,
                    &existing.commit.to_string(),
                    &oid,
                )?
            {
                rejected.push((
                    spec.target.to_owned(),
                    format!("{rejection}; use --force to override"),
                ));
                continue;
            }

            updates.push(Update::Set(git_ref));
            accepted.push(line.clone());
        }

        if atomic && !rejected.is_empty() {
            for line in accepted.drain(..) {
                if let Ok(spec) = Self::parse(&line) {
                    rejected.push((spec.target.to_owned(), "atomic push failed".to_owned()));
                }
            }
            updates.clear();
        }

        let state = (!dry_run && !accepted.is_empty() && updates.iter().any(Update::is_state_ref))
            .then(|| {
                let mut refs = Vec::with_capacity(advertised.len() + updates.len());

                // Every update replaces the advertised ref of the same name, or adds its ref.
                refs.extend(
                    advertised
                        .iter()
                        .filter(|git_ref| {
                            !updates.iter().any(|update| update.name() == git_ref.name)
                        })
                        .cloned(),
                );
                refs.extend(
                    updates
                        .iter()
                        .filter(|update| update.is_state_ref())
                        .filter_map(Update::as_set)
                        .cloned(),
                );
                refs.sort_by(|a, b| a.name.cmp(&b.name));

                refs
            });

        Ok(Self {
            accepted,
            rejected,
            state,
            local_head: repository.current_branch(),
        })
    }

    /// The default branch the state declares: the server's, else the local checkout's.
    fn head(&self, server_head: Option<&str>) -> Option<String> {
        let refs = self.state.as_ref()?;

        [server_head, self.local_head.as_deref()]
            .into_iter()
            .flatten()
            .find(|head| {
                refs.iter()
                    .any(|git_ref| git_ref.name.strip_prefix("refs/heads/") == Some(*head))
            })
            .map(str::to_owned)
    }
}

impl Transport {
    /// Starts `git remote-http` for the git URL of the repository.
    fn start(name: &str, url: &str, auth: Option<&GitHttpAuth>) -> Result<Self> {
        let mut command = Command::new("git");
        if let Some(header) = auth.and_then(|auth| auth.extra_header(url)) {
            command.args(["-c", &format!("http.extraHeader={header}")]);
        }

        let mut child = command
            .args(["remote-http", name, url])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to start git remote-http")?;

        let commands = child.stdin.take().context("git remote-http has no stdin")?;
        let replies = child
            .stdout
            .take()
            .context("git remote-http has no stdout")?;

        Ok(Self {
            child,
            commands: Some(commands),
            replies: BufReader::new(replies),
        })
    }

    /// Sends one command line.
    fn send(&mut self, line: &str) -> Result<()> {
        let commands = self.commands.as_mut().context("git remote-http stopped")?;

        writeln!(commands, "{line}").context("git remote-http stopped")
    }

    /// Reads the next reply line, `None` after the transport's end of output.
    fn recv(&mut self) -> Result<Option<String>> {
        let mut line = String::new();
        let read = self
            .replies
            .read_line(&mut line)
            .context("failed to read git remote-http")?;

        Ok((read != 0).then(|| line.trim_end_matches(['\r', '\n']).to_owned()))
    }

    /// Closes the transport's input, waits for it and returns its exit code.
    fn finish(&mut self) -> Result<i32> {
        drop(self.commands.take());

        Ok(self.child.wait()?.code().unwrap_or(1))
    }
}

impl Proxy {
    /// Reads the next command line from git, `None` after git ends the session.
    fn read_command(&mut self) -> Result<Option<String>> {
        let mut line = String::new();
        let read = self
            .git_commands
            .read_line(&mut line)
            .context("failed to read from git")?;

        Ok((read != 0).then(|| line.trim_end_matches(['\r', '\n']).to_owned()))
    }

    /// Reads the lines of a command's batch through the empty line that ends it.
    fn read_batch(&mut self, command: &str) -> Result<Vec<String>> {
        let mut lines = Vec::new();

        loop {
            match self.read_command()? {
                Some(line) if !line.is_empty() => lines.push(line),
                Some(_) => return Ok(lines),
                None => bail!("git ended the session inside a {command} batch"),
            }
        }
    }

    /// Writes one reply line to git.
    fn write_line(&mut self, line: &str) -> Result<()> {
        writeln!(self.git_replies, "{line}").context("failed to write to git")?;

        self.git_replies.flush().context("failed to write to git")
    }

    /// Copies the transport's lines to git through the first empty one, which ends a block.
    fn relay_block(&mut self) -> Result<Vec<String>> {
        let mut lines = Vec::new();

        loop {
            let line = self
                .transport
                .recv()?
                .context("git remote-http closed the connection")?;

            self.write_line(&line)?;

            if line.is_empty() {
                return Ok(lines);
            }

            lines.push(line);
        }
    }

    /// Reads the refs and the default branch the server offers a push.
    fn list_for_push(&mut self) -> Result<()> {
        self.advertised.clear();
        self.head = None;

        for line in self.relay_block()? {
            let Some((value, name)) = line.split_once(' ') else {
                continue;
            };

            if value.starts_with('@') {
                if name == "HEAD" {
                    self.head = value
                        .strip_prefix('@')
                        .and_then(|target| target.strip_prefix("refs/heads/"))
                        .map(str::to_owned);
                }
            } else if name.starts_with("refs/heads/") || name.starts_with("refs/tags/") {
                self.advertised.push(GitRef::new(name, value)?);
            }
        }

        self.listed = true;

        Ok(())
    }

    /// The repository git runs in.
    fn repository() -> Result<Repo> {
        let dir = std::env::var_os("GIT_DIR").map_or_else(|| ".".into(), PathBuf::from);

        Repo::open(&dir).context("failed to open the repository git is pushing from")
    }

    /// Stages the state of a push batch, then sends the batch to the server.
    fn push(&mut self, batch: &[String]) -> Result<()> {
        let repository = Self::repository()?;

        let push = match Push::new(
            batch,
            &self.advertised,
            self.dry_run,
            self.force,
            self.atomic,
            &repository,
        ) {
            Ok(push) => push,
            Err(error) => return self.refuse(&[], batch, &error),
        };

        if push.accepted.is_empty() {
            for (target, reason) in &push.rejected {
                self.write_line(&format!("error {target} {reason}"))?;
            }
            return self.write_line("");
        }

        let mut staged_private = false;
        let staged = push.state.is_some();

        if let Some(refs) = &push.state {
            if !self.listed {
                return self.refuse(
                    &push.rejected,
                    &push.accepted,
                    &anyhow!("git listed no refs before pushing"),
                );
            }

            // Grasp servers name no default branch in a push advertisement.
            if self.head.is_none() {
                self.head = match repository.remote_head(self.endpoint.as_str(), self.auth.as_ref())
                {
                    Ok(head) => head,
                    Err(error) => return self.refuse(&push.rejected, &push.accepted, &error),
                };
            }

            match self.nostr.ask(|reply| Request::Stage {
                identifier: self.remote.identifier.clone(),
                relay: self.relay.clone(),
                refs: refs.clone(),
                head: push.head(self.head.as_deref()),
                reply,
            }) {
                Ok(private) => staged_private = private,
                Err(error) => return self.refuse(&push.rejected, &push.accepted, &error),
            }
        }

        for line in &push.accepted {
            self.transport.send(line)?;
        }

        self.transport.send("")?;

        for (target, reason) in &push.rejected {
            self.write_line(&format!("error {target} {reason}"))?;
        }

        let status = self.relay_block()?;

        if staged && status.iter().any(|line| line.starts_with("ok ")) {
            let private = self.private || staged_private;
            let relays = self.remote.relays.clone();
            let staged_relay = self.relay.clone();
            self.nostr.ask(|reply| Request::Broadcast {
                private,
                relays,
                staged_relay,
                reply,
            })?;
        }

        Ok(())
    }

    /// Rejects every update of a batch, which git reports as a remote rejection.
    fn refuse(
        &mut self,
        rejected: &[(String, String)],
        batch: &[String],
        error: &anyhow::Error,
    ) -> Result<()> {
        let reason = format!("{error:#}").replace('\n', " ");

        for (target, rejected_reason) in rejected {
            self.write_line(&format!("error {target} {rejected_reason}"))?;
        }

        for line in batch {
            if let Ok(spec) = Push::parse(line) {
                self.write_line(&format!("error {} {reason}", spec.target))?;
            }
        }

        self.write_line("")
    }

    /// Runs the remote helper protocol until git ends the session.
    fn run(mut self) -> Result<i32> {
        while let Some(command) = self.read_command()? {
            if command.starts_with("push ") {
                // Nothing reaches the server before the state is staged.
                let mut batch = vec![command];
                batch.extend(self.read_batch("push")?);

                self.push(&batch)?;
                continue;
            }

            self.transport.send(&command)?;

            match command.as_str() {
                // Git ends the session with an empty line.
                "" => break,
                "capabilities" | "list" => {
                    self.relay_block()?;
                }
                "list for-push" => self.list_for_push()?,
                _ if command.starts_with("fetch ") => {
                    for line in self.read_batch("fetch")? {
                        self.transport.send(&line)?;
                    }

                    self.transport.send("")?;
                    self.relay_block()?;
                }
                _ if command.starts_with("option ") => {
                    let Some(reply) = self.transport.recv()? else {
                        bail!("git remote-http closed the connection");
                    };

                    self.write_line(&reply)?;

                    if reply == "ok" {
                        match command.as_str() {
                            "option dry-run true" => self.dry_run = true,
                            "option dry-run false" => self.dry_run = false,
                            "option force true" => self.force = true,
                            "option force false" => self.force = false,
                            "option atomic true" => self.atomic = true,
                            "option atomic false" => self.atomic = false,
                            _ => {}
                        }
                    }
                }
                _ if command.starts_with("stateless-connect ") => {
                    let Some(reply) = self.transport.recv()? else {
                        bail!("git remote-http closed the connection");
                    };

                    self.write_line(&reply)?;

                    // Anything but a fallback switches git to its own protocol.
                    if !reply.is_empty() {
                        continue;
                    }

                    return self.pump();
                }
                // `get` writes to a file instead of answering.
                _ => {}
            }
        }

        self.git_replies.flush()?;
        self.transport.finish()
    }

    /// Copies git's protocol exchange with the transport verbatim until git ends it.
    fn pump(mut self) -> Result<i32> {
        let Transport {
            mut child,
            commands,
            mut replies,
        } = self.transport;

        let mut commands = commands.context("git remote-http has no stdin")?;
        let (sender, receiver) = flume::unbounded();

        // Git must see the end of the transport's output, so no other handle on stdout may outlive it.
        drop(self.git_replies);

        std::thread::spawn(move || {
            let mut stdout = io::stdout().lock();
            let copied = Self::relay(&mut replies, &mut stdout);

            // Sending fails only once the proxy stopped waiting.
            sender.send(copied).ok();
        });

        // Git closes its side when the exchange ends; dropping `commands` then closes the transport's stdin.
        if let Err(error) = Self::relay(&mut self.git_commands, &mut commands) {
            tracing::error!("failed to forward git's protocol messages: {error}");
        }

        drop(commands);

        if let Ok(Err(error)) = receiver.recv() {
            tracing::error!("failed to write the protocol of git remote-http to git: {error}");
        }

        Ok(child.wait()?.code().unwrap_or(1))
    }

    /// Copies a protocol stream chunk by chunk, flushing each one for the reader that waits on it.
    fn relay(reader: &mut impl Read, writer: &mut impl Write) -> io::Result<u64> {
        let mut buffer = [0u8; 16 * 1024];
        let mut total = 0;

        loop {
            let read = match reader.read(&mut buffer) {
                Ok(0) => return Ok(total),
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            };

            writer.write_all(&buffer[..read])?;
            // Stdout buffers lines only, and git's packets do not end with one.
            writer.flush()?;
            total += read as u64;
        }
    }
}
