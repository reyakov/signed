use std::collections::HashSet;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Error, anyhow, bail};
use gpui::{App, AppContext, Context, Entity, EventEmitter, Global, Task};
#[cfg(not(target_arch = "wasm32"))]
use gpui::{AsyncApp, WeakEntity};
use nostr::event::IntoEventBuilder;
#[cfg(not(target_arch = "wasm32"))]
use nostr::nips::nip19::Nip19Coordinate;
#[cfg(target_arch = "wasm32")]
use nostr_browser_signer::BrowserSigner;
use nostr_connect::prelude::*;
use nostr_sdk::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use signed_core::{Announcement, Deletions};
use signed_core::{Filters, RepoAddr};
#[cfg(not(target_arch = "wasm32"))]
use signed_git::{GitCache, Nip34Metadata, Repo};
use signed_nostr::{SignedAuthUrlHandler, UniversalSigner, Update};
use web_time::Instant;

use crate::bootstrap::{
    ensure_bootstrap_relays, subscribe_bootstrap_only, sync_bootstrap_only, user_grasp_list_servers,
};
use crate::inbox::Inbox;
#[cfg(not(target_arch = "wasm32"))]
use crate::push::{NonFastForwardError, PushOutcome, grasp_base_url, grasp_clone_url};
use crate::repos::RepoListStore;
#[cfg(not(target_arch = "wasm32"))]
use crate::state::{GitPushMode, GitPushPolicy, GitRef, PushStepStatus, SyncState};
use crate::{IoSpawn as _, credentials};

pub const USER_KEYRING: &str = "Signed Safe Storage";

/// The stored credential that marks a session kept through the browser extension.
#[cfg(target_arch = "wasm32")]
const EXTENSION_CREDENTIAL: &str = "extension";

const PUMP_DEBOUNCE: Duration = Duration::from_millis(200);
const MAX_SEEN_EVENT_IDS: usize = 65_536;

#[derive(Debug, Clone)]
pub enum BackendEvent {
    SignerRequired,
    PassphraseRequired,
    SignerChanged,
    ProfileUpdates(Vec<PublicKey>),
    RepoUpdates(Vec<Update>),
    Synced,
    #[cfg(not(target_arch = "wasm32"))]
    PushProgress {
        addr: RepoAddr,
        status: PushStepStatus,
    },
    Error(String),
}

impl BackendEvent {
    pub fn error<T>(error: T) -> Self
    where
        T: Into<String>,
    {
        Self::Error(error.into())
    }
}

enum UpdateEvent {
    Profile(PublicKey),
    Grasp(PublicKey),
    Repo(Update),
}

impl UpdateEvent {
    async fn next(
        notifications: &mut (impl futures::Stream<Item = ClientNotification> + Unpin),
        seen: &mut HashSet<EventId>,
    ) -> Option<Self> {
        loop {
            match notifications.next().await {
                Some(ClientNotification::Message { message, .. }) => {
                    let RelayMessage::Event { event, .. } = *message else {
                        continue;
                    };

                    let update = match event.kind {
                        Kind::Metadata => UpdateEvent::Profile(event.pubkey),
                        Kind::GitUserGraspList => UpdateEvent::Grasp(event.pubkey),
                        kind if Filters::is_repo_kind(kind) => {
                            UpdateEvent::Repo(Update::from_event(&event))
                        }
                        _ => continue,
                    };

                    if seen.insert(event.id) {
                        // Bounded, so a long session does not keep every event id.
                        if seen.len() >= MAX_SEEN_EVENT_IDS {
                            seen.clear();
                        }
                        return Some(update);
                    }
                }
                Some(_) => continue,
                None => return None,
            }
        }
    }
}

#[derive(Default)]
struct PendingUpdates {
    profiles: HashSet<PublicKey>,
    grasps: HashSet<PublicKey>,
    repos: Vec<Update>,
}

impl PendingUpdates {
    /// Queues one update; `false` when the notification stream ended.
    fn push(&mut self, next: Option<UpdateEvent>) -> bool {
        match next {
            Some(UpdateEvent::Profile(author)) => {
                self.profiles.insert(author);
                true
            }
            Some(UpdateEvent::Grasp(author)) => {
                self.grasps.insert(author);
                true
            }
            Some(UpdateEvent::Repo(update)) => {
                self.repos.push(update);
                true
            }
            None => false,
        }
    }
}

impl EventEmitter<BackendEvent> for Backend {}

struct GlobalBackend(Entity<Backend>);

impl Global for GlobalBackend {}

pub struct Backend {
    client: Client,
    signer: UniversalSigner,
    current_user: Option<PublicKey>,
    inbox: Entity<Inbox>,
    passphrase_required: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pushing_repos: HashSet<RepoAddr>,
    /// Bumped by every explicit identity action, results from an older session are dropped.
    session: u64,
    _pump: Task<Result<(), Error>>,
}

impl Backend {
    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalBackend>().0.clone()
    }

    pub(crate) fn set_global(entity: Entity<Self>, cx: &mut App) {
        cx.set_global(GlobalBackend(entity));
    }

    pub(crate) fn new(client: Client, signer: UniversalSigner, cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        let pump_client = client.clone();

        let pump: Task<Result<(), Error>> = cx.spawn(async move |this, cx| {
            let mut notifications = pump_client.notifications();
            let mut pending = PendingUpdates::default();
            let mut seen: HashSet<EventId> = HashSet::new();

            while pending.push(UpdateEvent::next(&mut notifications, &mut seen).await) {
                let deadline = Instant::now() + PUMP_DEBOUNCE;

                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }

                    let timer = cx.background_executor().timer(deadline - now);
                    futures::pin_mut!(timer);

                    let next = UpdateEvent::next(&mut notifications, &mut seen);
                    futures::pin_mut!(next);

                    match futures::future::select(next, timer).await {
                        futures::future::Either::Left((next, _)) => {
                            if !pending.push(next) {
                                return Ok(());
                            }
                        }
                        futures::future::Either::Right(_) => break,
                    }
                }

                let profiles: Vec<PublicKey> = pending.profiles.drain().collect();
                let grasps: Vec<PublicKey> = pending.grasps.drain().collect();
                let repos = std::mem::take(&mut pending.repos);

                this.update(cx, |this, cx| {
                    if !profiles.is_empty() {
                        cx.emit(BackendEvent::ProfileUpdates(profiles));
                    }

                    if !repos.is_empty() {
                        cx.emit(BackendEvent::RepoUpdates(repos));
                    }

                    for author in grasps {
                        if this.current_user == Some(author) {
                            this.connect_grasp_relays(author, cx);
                        }
                    }
                })
                .ok();
            }

            Ok(())
        });

        cx.defer(move |cx| {
            weak.update(cx, |this, cx| {
                this.restore_session(cx);
            })
            .ok();
        });

        Self {
            client,
            signer,
            current_user: None,
            inbox: cx.new(|_| Inbox::default()),
            passphrase_required: false,
            #[cfg(not(target_arch = "wasm32"))]
            pushing_repos: HashSet::new(),
            session: 0,
            _pump: pump,
        }
    }

    fn restore_session(&mut self, cx: &mut Context<Self>) {
        let user = credentials::read(cx);
        let session = self.session;

        let task: Task<Result<(), Error>> = cx.spawn(async move |this, cx| {
            let content = match user.await {
                Ok(Some((_username, secret))) => String::from_utf8(secret)?,
                Ok(None) => {
                    this.update(cx, |this, cx| {
                        if this.session == session {
                            cx.emit(BackendEvent::SignerRequired);
                        }
                    })?;
                    return Ok(());
                }
                Err(error) => {
                    this.update(cx, |this, cx| {
                        if this.session == session {
                            cx.emit(BackendEvent::error(format!(
                                "failed to read the stored credential: {error}"
                            )));
                            cx.emit(BackendEvent::SignerRequired);
                        }
                    })?;
                    return Ok(());
                }
            };

            let result = async {
                #[cfg(target_arch = "wasm32")]
                if content == EXTENSION_CREDENTIAL {
                    let (connect, session) = this.update(cx, |this, cx| {
                        let connect = this.connect_extension(cx);
                        (connect, this.session)
                    })?;
                    if let Err(e) = connect.await {
                        this.update(cx, |this, cx| {
                            if this.session == session {
                                cx.emit(BackendEvent::error(format!(
                                    "failed to reconnect the browser extension: {e}"
                                )));
                                cx.emit(BackendEvent::SignerRequired);
                            }
                        })?;
                    }

                    return Ok(());
                }

                if content.starts_with("nsec1") {
                    let keys = Keys::new(SecretKey::parse(&content)?);
                    this.update(cx, |this, cx| {
                        this.set_signer(keys, session, cx);
                    })?;
                } else if content.starts_with("bunker://") {
                    let (base, keys) = Self::extract_master_key(&content)?;
                    let uri = NostrConnectUri::parse(base)?;
                    let signer = NostrConnect::builder(uri, keys)
                        .auth_url_handler(Arc::new(SignedAuthUrlHandler))
                        .build()?;

                    this.update(cx, |this, cx| {
                        this.set_signer(signer, session, cx);
                    })?;
                } else if content.starts_with("ncryptsec1") {
                    this.update(cx, |this, cx| {
                        if this.session == session {
                            this.passphrase_required = true;
                            cx.emit(BackendEvent::PassphraseRequired);
                        }
                    })?;
                } else {
                    this.update(cx, |this, cx| {
                        if this.session == session {
                            cx.emit(BackendEvent::SignerRequired);
                        }
                    })?;
                }

                Ok::<_, Error>(())
            }
            .await;

            if let Err(e) = result {
                this.update(cx, |this, cx| {
                    if this.session == session {
                        cx.emit(BackendEvent::error(e.to_string()));
                        cx.emit(BackendEvent::SignerRequired);
                    }
                })?;
            }

            Ok(())
        });
        task.detach();
    }

    pub fn restore_with_passphrase(
        &mut self,
        password: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<PublicKey, Error>> {
        let session = self.supersede_session();
        let password = password.to_owned();
        let user = credentials::read(cx);

        cx.spawn(async move |this, cx| {
            let content = user
                .await?
                .map(|(_username, secret)| String::from_utf8(secret))
                .transpose()?
                .ok_or_else(|| anyhow!("no stored credential; nothing to unlock"))?;

            if !content.starts_with("ncryptsec1") {
                return Err(anyhow!("stored credential is not passphrase-encrypted"));
            }

            let decrypt_task = cx.background_spawn(async move {
                let encrypted = EncryptedSecretKey::from_bech32(&content)?;
                let secret = encrypted.decrypt(&password)?;
                Ok::<_, Error>(Keys::new(secret))
            });

            let keys = decrypt_task.await?;
            let public_key = keys.public_key();

            this.update(cx, |this, cx| {
                this.set_signer(keys, session, cx);
            })?;

            Ok(public_key)
        })
    }

    /// Import an `nsec1...` secret key, storing it NIP-49 encrypted with `password`.
    pub fn import_nsec(
        &mut self,
        nsec: &str,
        password: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<PublicKey, Error>> {
        let keys = match SecretKey::parse(nsec.trim()) {
            Ok(secret) => Keys::new(secret),
            Err(e) => return Task::ready(Err(anyhow!(e))),
        };

        if password.is_empty() {
            return Task::ready(Err(anyhow!("Passphrase must not be empty")));
        }

        let password = password.to_owned();
        let session = self.supersede_session();

        cx.spawn(async move |this, cx| {
            let job = cx.background_spawn(async move {
                let encrypted =
                    EncryptedSecretKey::new(keys.secret_key(), &password, 16, KeySecurity::Medium)?;
                let ncryptsec = encrypted.to_bech32()?;
                Ok::<_, Error>((keys, ncryptsec))
            });

            let (keys, ncryptsec) = job.await?;
            let public_key = keys.public_key();

            let write =
                cx.update(|cx| credentials::write(cx, &public_key.to_hex(), ncryptsec.as_bytes()));
            write.await?;

            this.update(cx, |this, cx| {
                this.set_signer(keys, session, cx);
            })?;

            Ok(public_key)
        })
    }

    /// Import an NIP-49 encrypted secret key (`ncryptsec1...`), decrypting it with `password`.
    pub fn import_ncryptsec(
        &mut self,
        ncryptsec: &str,
        password: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<PublicKey, Error>> {
        if password.is_empty() {
            return Task::ready(Err(anyhow!("Passphrase must not be empty")));
        }

        let ncryptsec = ncryptsec.trim().to_owned();
        let password = password.to_owned();
        let session = self.supersede_session();

        cx.spawn(async move |this, cx| {
            let stored = ncryptsec.clone();
            let decrypt_task = cx.background_spawn(async move {
                let encrypted = EncryptedSecretKey::from_bech32(&ncryptsec)?;
                let secret = encrypted.decrypt(&password)?;
                Ok::<_, Error>(Keys::new(secret))
            });

            let keys = decrypt_task.await?;
            let public_key = keys.public_key();

            let write =
                cx.update(|cx| credentials::write(cx, &public_key.to_hex(), stored.as_bytes()));
            write.await?;

            this.update(cx, |this, cx| {
                this.set_signer(keys, session, cx);
            })?;

            Ok(public_key)
        })
    }

    /// Import a `bunker://...` URI (NIP-46), connecting to the remote signer.
    pub fn import_bunker(
        &mut self,
        uri: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<PublicKey, Error>> {
        let uri_string = uri.trim().to_owned();

        let connect_uri = match NostrConnectUri::parse(&uri_string) {
            Ok(uri) => uri,
            Err(e) => return Task::ready(Err(anyhow!(e))),
        };

        let keys = Keys::generate();
        let credential = Self::with_master_key(&uri_string, &keys);
        let write = credentials::write(cx, "bunker", credential.as_bytes());
        let session = self.supersede_session();

        cx.spawn(async move |this, cx| {
            let signer = NostrConnect::builder(connect_uri, keys)
                .auth_url_handler(Arc::new(SignedAuthUrlHandler))
                .build()?;

            // Verify the bunker responds before persisting the credential.
            let public_key = signer.get_public_key_async().await?;
            write.await?;

            this.update(cx, |this, cx| {
                this.set_signer(signer, session, cx);
            })?;

            Ok(public_key)
        })
    }

    /// Signs in with the browser extension (NIP-07), remembering it for the next session.
    #[cfg(target_arch = "wasm32")]
    pub fn connect_extension(&mut self, cx: &mut Context<Self>) -> Task<Result<PublicKey, Error>> {
        let signer = match BrowserSigner::new() {
            Ok(signer) => signer,
            Err(e) => return Task::ready(Err(anyhow!("No Nostr extension found: {e}"))),
        };
        let write = credentials::write(cx, "extension", EXTENSION_CREDENTIAL.as_bytes());
        let session = self.supersede_session();

        cx.spawn(async move |this, cx| {
            let public_key = signer.get_public_key_async().await?;
            write.await?;
            this.update(cx, |this, cx| this.set_signer(signer, session, cx))?;
            Ok(public_key)
        })
    }

    pub fn create_identity(
        &mut self,
        name: &str,
        password: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<PublicKey, Error>> {
        let name = name.trim().to_owned();
        let password = password.to_owned();

        if name.is_empty() || name.chars().count() > 255 {
            return Task::ready(Err(anyhow!("Name must be 1-255 characters")));
        }
        if password.is_empty() {
            return Task::ready(Err(anyhow!("Passphrase must not be empty")));
        }

        let session = self.supersede_session();

        cx.spawn(async move |this, cx| {
            let job = cx.background_spawn(async move {
                let keys = Keys::generate();
                let encrypted =
                    EncryptedSecretKey::new(keys.secret_key(), &password, 16, KeySecurity::Medium)?;
                let ncryptsec = encrypted.to_bech32()?;
                Ok::<_, Error>((keys, ncryptsec))
            });

            let (keys, ncryptsec) = job.await?;
            let public_key = keys.public_key();

            let write =
                cx.update(|cx| credentials::write(cx, &public_key.to_hex(), ncryptsec.as_bytes()));
            write.await?;

            this.update(cx, |this, cx| {
                if this.session != session {
                    return;
                }
                this.signer.swap_inner(keys);
                this.current_user = Some(public_key);
                this.bootstrap_user(public_key, cx);

                cx.emit(BackendEvent::SignerChanged);
                cx.notify();

                let relays: Vec<(RelayUrl, Option<RelayMetadata>)> = [
                    (
                        RelayUrl::parse("wss://relay.primal.net")
                            .expect("hardcoded relay URL parses"),
                        Some(RelayMetadata::Read),
                    ),
                    (
                        RelayUrl::parse("wss://relay.ditto.pub")
                            .expect("hardcoded relay URL parses"),
                        Some(RelayMetadata::Read),
                    ),
                    (
                        RelayUrl::parse("wss://relay.nostr.net")
                            .expect("hardcoded relay URL parses"),
                        Some(RelayMetadata::Write),
                    ),
                    (
                        RelayUrl::parse("wss://nos.lol").expect("hardcoded relay URL parses"),
                        Some(RelayMetadata::Write),
                    ),
                ]
                .to_vec();

                let metadata = Metadata::new()
                    .name(&name)
                    .display_name(&name)
                    .into_event_builder();

                let grasp_servers: Vec<RelayUrl> = ["wss://gitnostr.com", "wss://relay.ngit.dev"]
                    .into_iter()
                    .map(|url| RelayUrl::parse(url).expect("valid relay URL"))
                    .collect();

                let publishes = [
                    RelayList::new(relays).into_event_builder(),
                    metadata,
                    GitUserGraspList { grasp_servers }.into_event_builder(),
                ]
                .into_iter()
                .map(|builder| {
                    let client = this.client.clone();
                    let signer = this.signer.clone();
                    cx.spawn_io(
                        async move { Backend::publish_builder(&client, &signer, builder).await },
                    )
                })
                .collect::<Vec<_>>();

                cx.spawn(async move |this, cx| {
                    if let Err(error) = futures::future::try_join_all(publishes).await {
                        this.update(cx, |_this, cx| {
                            cx.emit(BackendEvent::error(format!(
                                "identity created, but publishing it failed: {error}"
                            )));
                        })?;
                    }

                    Ok::<(), anyhow::Error>(())
                })
                .detach();
            })?;

            Ok(public_key)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Validates the name and servers of a repository action, returning its address and owner npub.
    fn new_repo_addr(
        &self,
        name: &str,
        grasp_servers: &[RelayUrl],
        action: &str,
    ) -> Result<(RepoAddr, String), Error> {
        if name.is_empty() {
            return Err(anyhow!("Repository name is required"));
        }

        if grasp_servers.is_empty() {
            return Err(anyhow!("Add at least one grasp server"));
        }

        let Some(public_key) = self.current_user else {
            return Err(anyhow!("Sign in to {action} a repository"));
        };

        let repo_id = RepoAddr::identifier_from_name(name);

        if repo_id.is_empty() || repo_id.len() > 100 {
            return Err(anyhow!(
                "Repository name must produce an identifier of 1-100 characters"
            ));
        }

        if !repo_id.chars().any(|c| c.is_ascii_alphanumeric()) {
            return Err(anyhow!(
                "Repository name must contain at least one alphanumeric character"
            ));
        }

        Ok((RepoAddr::new(public_key, repo_id), public_key.to_bech32()?))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn create_repository(
        &mut self,
        name: &str,
        description: &str,
        folder: PathBuf,
        grasp_servers: Vec<RelayUrl>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Announcement, PathBuf), Error>> {
        let name = name.trim().to_owned();
        let description = description.trim().to_owned();

        let (addr, owner) = match self.new_repo_addr(&name, &grasp_servers, "create") {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };

        if !folder.is_dir() {
            return Task::ready(Err(anyhow!("Choose a folder for the repository")));
        }

        let repo_id = addr.identifier().to_owned();
        let servers = grasp_servers.clone();

        let client = self.client.clone();
        let signer = self.signer.clone();
        let destination = folder.join(GitCache::checkout_name(&name));

        cx.spawn(async move |this, cx| {
            let work = cx.background_spawn({
                let destination = destination.clone();
                let name = name.clone();
                let description = description.clone();
                let owner = owner.clone();
                let repo_id = repo_id.clone();
                let servers = servers.clone();

                async move {
                    if destination.exists() {
                        bail!("destination {} already exists", destination.display());
                    }

                    let commit = Repo::init(&destination, &name, &description)?;

                    if let Some(base) = servers.first().and_then(grasp_base_url) {
                        let url = format!("{base}/{owner}/{repo_id}.git");
                        Repo::open(&destination)?.set_origin(&url)?;
                    }

                    Ok::<_, Error>(commit)
                }
            });

            let commit = work.await?;
            let commit_sha = Sha1Hash::from_str(&commit).map_err(|_| anyhow!("invalid id"))?;

            let announcement = GitRepositoryAnnouncement {
                id: repo_id.clone(),
                name: Some(name.clone()),
                description: (!description.is_empty()).then(|| description.clone()),
                web: Vec::new(),
                clone: servers
                    .iter()
                    .filter_map(|relay| grasp_clone_url(relay, &owner, &repo_id))
                    .collect(),
                relays: servers.clone(),
                euc: Some(commit_sha),
                maintainers: Vec::new(),
            };

            let state = SyncState {
                refs: vec![GitRef {
                    name: "refs/heads/main".to_owned(),
                    commit: commit_sha,
                }],
                head: Some("main".to_owned()),
                path: Some(destination.clone()),
                mode: GitPushMode::Main,
                policy: GitPushPolicy::default(),
                force: false,
            };

            let on_step = &mut Self::push_progress(this.clone(), addr.clone());
            let event =
                Self::try_announce(&client, &signer, &state, announcement, cx, on_step).await?;
            let announcement = Announcement::from_event(&event)?;

            Ok((announcement, destination))
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn publish_local_repo(
        &mut self,
        path: PathBuf,
        name: &str,
        description: &str,
        grasp_servers: Vec<RelayUrl>,
        default_branch: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Announcement, Error>> {
        let name = name.trim().to_owned();
        let description = description.trim().to_owned();

        let (addr, owner) = match self.new_repo_addr(&name, &grasp_servers, "publish") {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };

        let repo_id = addr.identifier().to_owned();
        let servers = grasp_servers.clone();

        let client = self.client.clone();
        let signer = self.signer.clone();

        cx.spawn(async move |this, cx| {
            let (mut state, euc) = cx
                .background_spawn({
                    let path = path.clone();
                    async move {
                        let repo = Repo::open(&path)?;
                        let euc = repo.root_commit()?;
                        let state = SyncState::from_repo(&path)?;
                        Ok::<_, Error>((state, euc))
                    }
                })
                .await?;

            let chosen = default_branch
                .as_deref()
                .map(str::trim)
                .filter(|branch| !branch.is_empty());

            if let Some(branch) = chosen {
                let wanted = format!("refs/heads/{branch}");
                if state.refs.iter().any(|git_ref| git_ref.name == wanted) {
                    state.head = Some(branch.to_owned());
                }
            }

            let euc = euc.and_then(|commit: String| Sha1Hash::from_str(&commit).ok());
            let ann = GitRepositoryAnnouncement {
                id: repo_id.clone(),
                name: Some(name.clone()),
                description: (!description.is_empty()).then(|| description.clone()),
                web: Vec::new(),
                clone: servers
                    .iter()
                    .filter_map(|relay| grasp_clone_url(relay, &owner, &repo_id))
                    .collect(),
                relays: servers.clone(),
                euc,
                maintainers: Vec::new(),
            };

            let on_step = &mut Self::push_progress(this.clone(), addr.clone());
            let event = Self::try_announce(&client, &signer, &state, ann, cx, on_step).await?;

            let announcement = Announcement::from_event(&event)?;
            let metadata = Nip34Metadata::from_announcement(&announcement)?;

            cx.background_spawn(async move {
                let repo = match Repo::open(&path) {
                    Ok(repo) => repo,
                    Err(error) => {
                        log::warn!("failed to open the repository: {error:#}");
                        return;
                    }
                };

                if let Some(base) = servers.first().and_then(grasp_base_url) {
                    let url = format!("{base}/{owner}/{repo_id}.git");
                    if let Err(e) = repo.ensure_origin(&url) {
                        log::warn!("failed to ensure origin: {e}");
                    }
                }

                let coordinate = RepoAddr::new(event.pubkey, repo_id.clone());
                match Nip19Coordinate::new(coordinate.into(), servers.clone()).to_bech32() {
                    Ok(naddr) => {
                        if let Err(e) = repo.set_nostr_repo(&naddr) {
                            log::warn!("failed to record the NIP-34 marker: {e}");
                        }
                    }
                    Err(error) => log::warn!("failed to encode the repository coordinate: {error}"),
                }

                if let Err(error) = repo.write_nip34_json(&metadata) {
                    log::warn!("failed to write nip34.json: {error:#}");
                }
            })
            .await;

            Ok(announcement)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    // Errors when no grasp server accepted the push.
    pub fn push_repository(
        &mut self,
        announcement: Announcement,
        cx: &mut Context<Self>,
    ) -> Task<Result<PushOutcome, Error>> {
        let path = GitCache::global().repo_path(&announcement.addr());
        self.push_repo_from(
            announcement,
            path,
            None,
            GitPushPolicy::Reconcile,
            None,
            false,
            cx,
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Republishes the mirror and deletes grasp refs the mirror does not have.
    pub fn reset_repository(
        &mut self,
        announcement: Announcement,
        cx: &mut Context<Self>,
    ) -> Task<Result<PushOutcome, Error>> {
        let path = GitCache::global().repo_path(&announcement.addr());
        self.push_repo_from(
            announcement,
            path,
            None,
            GitPushPolicy::ResetRemote,
            None,
            true,
            cx,
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn push_checkout_commit(
        &mut self,
        announcement: Announcement,
        checkout: PathBuf,
        announced_head: Option<String>,
        commit: String,
        force: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<PushOutcome, Error>> {
        self.push_repo_from(
            announcement,
            checkout,
            announced_head,
            GitPushPolicy::Reconcile,
            Some(commit),
            force,
            cx,
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Reports push steps for `addr` as `BackendEvent::PushProgress`.
    fn push_progress(
        this: WeakEntity<Self>,
        addr: RepoAddr,
    ) -> impl FnMut(PushStepStatus, &mut AsyncApp) -> Result<(), Error> {
        move |status, cx| {
            this.update(cx, |_, cx| {
                cx.emit(BackendEvent::PushProgress {
                    addr: addr.clone(),
                    status,
                });
            })?;
            Ok(())
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(clippy::too_many_arguments, reason = "internal push funnel")]
    fn push_repo_from(
        &mut self,
        announcement: Announcement,
        path: PathBuf,
        announced_head: Option<String>,
        policy: GitPushPolicy,
        tip: Option<String>,
        force: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<PushOutcome, Error>> {
        let Some(user) = self.current_user else {
            return Task::ready(Err(anyhow!("Sign in to push to this repository")));
        };

        if !announcement.can_push(&user) {
            return Task::ready(Err(anyhow!(
                "Only the repository owner or a maintainer can push to it"
            )));
        }

        let addr = announcement.addr();

        if !self.pushing_repos.insert(addr.clone()) {
            return Task::ready(Err(anyhow!(
                "A push to this repository is already in progress"
            )));
        }

        let client = self.client.clone();
        let signer = self.signer.clone();

        cx.spawn(async move |this, cx| {
            let _guard = cx.on_drop(&this, {
                let addr = addr.clone();
                move |backend, _cx| {
                    backend.pushing_repos.remove(&addr);
                }
            });

            let effective_force = force || policy == GitPushPolicy::ResetRemote;
            let published_state = if effective_force {
                Vec::new()
            } else {
                let client = client.clone();
                let filter = announcement.state_filter();
                cx.background_spawn(async move {
                    let db = client.database();
                    let deletions = Deletions::from_events(db.query(Filters::deletions()).await?);
                    let states = db
                        .query(filter)
                        .await?
                        .into_iter()
                        .filter(|event| !deletions.is_deleted(event));
                    let refs = utils::latest(states)
                        .map(|event| SyncState::parse(&event).refs)
                        .unwrap_or_default();
                    Ok::<_, Error>(refs)
                })
                .await?
            };

            let mut state = match tip {
                Some(commit) => {
                    let owner = announcement.owner.to_bech32()?;
                    let ls_path = path.clone();
                    let target = commit.clone();

                    let published_state_refs: Vec<(String, String)> = published_state
                        .iter()
                        .map(|git_ref| (git_ref.name.clone(), git_ref.commit.to_string()))
                        .collect();

                    let urls: Vec<String> = announcement
                        .relays
                        .iter()
                        .filter_map(grasp_base_url)
                        .map(|base| format!("{base}/{owner}/{}.git", announcement.id))
                        .collect();

                    let (branch, published) = cx
                        .background_spawn(async move {
                            let repo = Repo::open(&ls_path)?;

                            let Some(branch) = repo.current_branch() else {
                                bail!("the checkout has a detached HEAD");
                            };

                            let Some(tip) = repo.head() else {
                                bail!("the checkout has no commits");
                            };

                            if !repo.is_ancestor(&target, &tip)? {
                                bail!("commit {target} is not on {branch}");
                            }

                            let name = format!("refs/heads/{branch}");

                            if !force
                                && let Some((_, state_oid)) = published_state_refs
                                    .iter()
                                    .find(|(refname, _)| refname == &name)
                                && let Some(rejection) =
                                    repo.check_fast_forward(&name, state_oid, &target)?
                            {
                                return Err(Error::new(NonFastForwardError {
                                    rejections: vec![rejection],
                                }));
                            }

                            for url in &urls {
                                if let Ok(refs) = repo.ls_remote(url) {
                                    if !force
                                        && let Some((_, published)) =
                                            refs.iter().find(|(refname, _)| refname == &name)
                                        && let Some(rejection) =
                                            repo.check_fast_forward(&name, published, &target)?
                                    {
                                        return Err(Error::new(NonFastForwardError {
                                            rejections: vec![rejection],
                                        }));
                                    }

                                    return Ok::<_, Error>((branch, refs));
                                }
                            }

                            bail!("could not read the published refs from any grasp server")
                        })
                        .await?;

                    let name = format!("refs/heads/{branch}");
                    let commit = Sha1Hash::from_str(&commit)?;

                    let mut refs = published
                        .into_iter()
                        .map(|(name, commit)| GitRef::new(name, &commit))
                        .collect::<Result<Vec<_>, Error>>()?;

                    match refs.iter_mut().find(|git_ref| git_ref.name == name) {
                        Some(git_ref) => git_ref.commit = commit,
                        None => refs.push(GitRef {
                            name: name.clone(),
                            commit,
                        }),
                    }

                    SyncState {
                        refs,
                        head: Some(branch),
                        path: Some(path.clone()),
                        mode: GitPushMode::Ref(name),
                        policy: GitPushPolicy::Reconcile,
                        force,
                    }
                }
                None => {
                    let mut state = {
                        let work = cx.background_spawn({
                            let path = path.clone();
                            async move { SyncState::from_repo(&path) }
                        });
                        work.await?
                    };
                    state.policy = policy;
                    state.force = effective_force;
                    state.reconcile(&announcement, &published_state, cx).await?;
                    state
                }
            };

            // Keep the announced default branch in `HEAD` when it is among the pushed refs.
            if let Some(head) = announced_head
                && state
                    .refs
                    .iter()
                    .any(|git_ref| git_ref.name.strip_prefix("refs/heads/") == Some(head.as_str()))
            {
                state.head = Some(head);
            }

            let outcome = if state.refs.is_empty() {
                PushOutcome::default()
            } else {
                // Grasp servers authorize a push by the state event they hold in purgatory.
                let builder = state.state_event(&announcement.id);
                let event = builder.finalize_async(&signer).await?;

                let on_step = &mut Self::push_progress(this.clone(), addr.clone());

                state
                    .push_to_grasps(&client, event, &announcement, cx, on_step)
                    .await?
            };

            if !state.refs.is_empty() && outcome.accepted() == 0 {
                bail!(
                    "could not push the repository to any grasp server: {}",
                    outcome.failure_summary()
                );
            }

            Ok(outcome)
        })
    }

    pub fn delete_repository(
        &mut self,
        addr: RepoAddr,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        let Some(public_key) = self.current_user else {
            return Task::ready(Err(anyhow!("Sign in to delete a repository")));
        };

        if public_key != addr.public_key() {
            return Task::ready(Err(anyhow!("Only the repository owner can delete it")));
        }

        let client = self.client.clone();
        let signer = self.signer.clone();

        let addr = addr.clone();

        cx.spawn(async move |_this, cx| {
            let ids = cx
                .spawn_io({
                    let client = client.clone();

                    async move {
                        let db = client.database();
                        let mut ids = Vec::new();

                        for filter in [
                            addr.announcement_filter(),
                            addr.state_filter(),
                            addr.activity_filter(),
                        ] {
                            ids.extend(db.query(filter).await?.into_iter().map(|event| event.id));
                        }

                        Ok::<_, Error>(ids)
                    }
                })
                .await?;

            Backend::retract(&client, &signer, &ids).await
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The latest announcement of `addr` and its latest state's `HEAD`, syncing the bootstrap relays when the database has neither.
    pub async fn load_announcement(
        client: &Client,
        addr: &RepoAddr,
    ) -> Result<Option<(Announcement, Option<String>)>, Error> {
        if let Some(found) = Self::stored_announcement(client, addr).await? {
            return Ok(Some(found));
        }

        sync_bootstrap_only(client, addr.announcement_filter(), SyncOptions::default()).await?;
        Self::stored_announcement(client, addr).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Re-syncs the announcement of `addr` from bootstrap relays and `relays`, returning the latest stored copy.
    pub async fn refresh_announcement(
        client: &Client,
        addr: &RepoAddr,
        relays: &[RelayUrl],
    ) -> Result<Option<(Announcement, Option<String>)>, Error> {
        let filter = addr.announcement_filter();
        if let Err(error) =
            sync_bootstrap_only(client, filter.clone(), SyncOptions::default()).await
        {
            log::warn!("failed to refresh announcement from bootstrap relays: {error}");
        }

        let mut targets = Vec::new();
        for relay in relays {
            if let Err(error) = client.add_relay(relay).and_connect().await {
                log::warn!(
                    "failed to connect relay {relay} while refreshing announcement: {error}"
                );
                continue;
            }
            targets.push(relay.clone());
        }

        if !targets.is_empty()
            && let Err(error) = client.sync(filter).with(targets.iter()).await
        {
            log::warn!("failed to refresh announcement from repository relays: {error}");
        }

        Self::stored_announcement(client, addr).await
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn stored_announcement(
        client: &Client,
        addr: &RepoAddr,
    ) -> Result<Option<(Announcement, Option<String>)>, Error> {
        let db = client.database();
        let deletions = Deletions::from_events(db.query(Filters::deletions()).await?);

        let Some(announcement) = db
            .query(addr.announcement_filter())
            .await?
            .into_iter()
            .filter(|event| !deletions.is_deleted(event))
            .max_by_key(|event| event.created_at)
            .map(|event| Announcement::from_event(&event))
            .transpose()?
        else {
            return Ok(None);
        };

        let head = db
            .query(announcement.state_filter())
            .await?
            .into_iter()
            .filter(|event| !deletions.is_deleted(event))
            .max_by_key(|event| event.created_at)
            .and_then(|event| SyncState::parse(&event).head);

        Ok(Some((announcement, head)))
    }

    fn bootstrap_user(&mut self, public_key: PublicKey, cx: &mut Context<Self>) {
        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            let result: Result<(), anyhow::Error> = cx
                .spawn_io(async move {
                    ensure_bootstrap_relays(&client).await?;

                    for filter in Filters::user_metadata(public_key) {
                        client.sync(filter).await?;
                    }

                    Ok(())
                })
                .await;

            if let Err(e) = result {
                this.update(cx, |_this, cx| {
                    cx.emit(BackendEvent::error(e.to_string()));
                })?;
            }

            Ok::<(), Error>(())
        })
        .detach();
    }

    /// Runs when the pump sees the user's grasp list event arrive.
    fn connect_grasp_relays(&mut self, public_key: PublicKey, cx: &mut Context<Self>) {
        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            match user_grasp_list_servers(&client, public_key).await {
                Ok(servers) => {
                    for url in servers {
                        if let Err(e) = client.add_relay(&url).and_connect().await {
                            log::warn!("failed to connect grasp relay {url}: {e}");
                        }
                    }
                    this.update(cx, |this, cx| {
                        this.sync_inbox(cx);
                    })?;
                }
                Err(e) => {
                    this.update(cx, |_this, cx| {
                        cx.emit(BackendEvent::error(e.to_string()));
                    })?;
                }
            }

            Ok::<(), Error>(())
        })
        .detach();
    }

    pub fn client(&self) -> Client {
        self.client.clone()
    }

    pub fn signer(&self) -> UniversalSigner {
        self.signer.clone()
    }

    pub fn inbox(&self) -> Entity<Inbox> {
        self.inbox.clone()
    }

    pub fn current_user(&self) -> Option<PublicKey> {
        self.current_user
    }

    pub fn passphrase_required(&self) -> bool {
        self.passphrase_required
    }

    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        self.supersede_session();

        // Nothing may be signed with the identity the user just left.
        self.signer.swap_inner(Keys::generate());
        self.current_user = None;
        self.passphrase_required = false;

        self.inbox.update(cx, |inbox, cx| {
            inbox.reset(cx);
        });

        let delete = credentials::delete(cx);
        cx.spawn(async move |this, cx| {
            if let Err(error) = delete.await {
                this.update(cx, |_this, cx| {
                    cx.emit(BackendEvent::error(format!(
                        "failed to remove the stored credential: {error}"
                    )));
                })?;
            }

            Ok::<(), Error>(())
        })
        .detach();

        cx.emit(BackendEvent::SignerChanged);
        cx.emit(BackendEvent::SignerRequired);

        cx.notify();
    }

    fn sync_inbox(&mut self, cx: &mut Context<Self>) {
        let repo_store = RepoListStore::global(cx);
        let client = self.client.clone();
        let me = self.current_user;

        if let Some(me) = me {
            let mut filters = Filters::notifications(me);
            filters.push(Filters::authored_activity(me));
            self.subscribe_bootstrap(filters.clone(), cx);

            let relays: HashSet<RelayUrl> = repo_store
                .read(cx)
                .writable_announcements_of(&me)
                .into_iter()
                .flat_map(|announcement| announcement.relays)
                .collect();

            if !relays.is_empty() {
                let relays: Vec<RelayUrl> = relays.into_iter().collect();
                self.connect_repo_relays(relays, filters, cx);
            }
        }

        self.inbox.update(cx, |inbox, cx| match me {
            Some(me) => inbox.activate(me, client, cx),
            None => inbox.reset(cx),
        });
    }

    fn supersede_session(&mut self) -> u64 {
        self.session += 1;
        self.session
    }

    fn set_signer<T>(&mut self, new_signer: T, session: u64, cx: &mut Context<Self>)
    where
        T: AsyncGetPublicKey + AsyncSignEvent + AsyncNip44 + 'static,
        <T as AsyncGetPublicKey>::Error: std::error::Error + Send + Sync + 'static,
        <T as AsyncSignEvent>::Error: std::error::Error + Send + Sync + 'static,
        <T as AsyncNip44>::Error: std::error::Error + Send + Sync + 'static,
    {
        cx.spawn(async move |this, cx| {
            match new_signer.get_public_key_async().await {
                Ok(public_key) => {
                    this.update(cx, |this, cx| {
                        if this.session != session {
                            return;
                        }
                        this.signer.swap_inner(new_signer);
                        this.current_user = Some(public_key);
                        this.passphrase_required = false;

                        this.bootstrap_user(public_key, cx);

                        cx.emit(BackendEvent::SignerChanged);
                        cx.notify();
                    })?;
                }
                Err(e) => {
                    this.update(cx, |_this, cx| {
                        cx.emit(BackendEvent::error(e.to_string()));
                    })?;
                }
            }

            Ok::<(), Error>(())
        })
        .detach();
    }

    pub fn connect_repo_relays(
        &mut self,
        relays: Vec<RelayUrl>,
        filters: Vec<Filter>,
        cx: &mut Context<Self>,
    ) {
        if relays.is_empty() || filters.is_empty() {
            return;
        }

        let client = self.client.clone();

        cx.spawn_io(async move {
            let connected: Result<(), Error> = async {
                for url in relays.iter() {
                    client.add_relay(url).and_connect().await?;
                }
                Ok(())
            }
            .await;

            if let Err(e) = connected {
                log::warn!("repo relay fetch failed: {e}");
                return Ok::<(), Error>(());
            }

            for filter in filters.into_iter() {
                if let Err(e) = client.sync(filter).with(relays.iter()).await {
                    log::warn!("repo relay negentropy sync failed: {e}");
                }
            }

            Ok::<(), Error>(())
        })
        .detach();
    }

    pub fn sync_auto(&mut self, filters: Vec<Filter>, cx: &mut Context<Self>) {
        let client = self.client.clone();

        cx.spawn(async move |_this, _cx| {
            for filter in filters {
                if let Err(e) = client.sync(filter).await {
                    log::warn!("gossip relay fetch failed: {e}");
                }
            }
            Ok::<(), Error>(())
        })
        .detach();
    }

    pub fn subscribe_bootstrap(&mut self, filters: Vec<Filter>, cx: &mut Context<Self>) {
        let client = self.client.clone();

        let fetch = cx.spawn_io(async move { subscribe_bootstrap_only(&client, filters).await });

        cx.spawn(async move |this, cx| {
            if let Err(e) = fetch.await {
                this.update(cx, |_this, cx| {
                    cx.emit(BackendEvent::error(e.to_string()));
                })?;
            }
            Ok::<(), Error>(())
        })
        .detach();
    }

    pub fn sync_bootstraps(&mut self, filters: Vec<Filter>, cx: &mut Context<Self>) {
        let client = self.client.clone();

        let sync = cx.spawn_io(async move {
            let mut first_error = None;

            for filter in filters {
                if let Err(error) =
                    sync_bootstrap_only(&client, filter, SyncOptions::default()).await
                {
                    first_error.get_or_insert(error);
                }
            }

            match first_error {
                Some(error) => Err(error),
                None => Ok(()),
            }
        });

        cx.spawn(async move |this, cx| {
            match sync.await {
                Ok(_) => {
                    this.update(cx, |_this, cx| {
                        cx.emit(BackendEvent::Synced);
                    })?;
                }
                Err(e) => {
                    this.update(cx, |_this, cx| cx.emit(BackendEvent::error(e.to_string())))?;
                }
            }

            Ok::<(), anyhow::Error>(())
        })
        .detach();
    }

    /// Publishes a signed event, failing when no relay accepts it.
    pub(crate) async fn publish(client: &Client, event: &Event) -> Result<(), Error> {
        let output = client.send_event(event).broadcast().await?;

        if output.success.is_empty() {
            bail!(
                "event not accepted by any relay: {}",
                output
                    .failed
                    .values()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        Ok(())
    }

    /// Signs and publishes `builder`, returning the event.
    pub(crate) async fn publish_builder<S>(
        client: &Client,
        signer: &S,
        builder: EventBuilder,
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        let event = builder.finalize_async(signer).await?;
        Self::publish(client, &event).await?;
        Ok(event)
    }

    /// Publishes one deletion request for `ids`.
    pub(crate) async fn retract<S>(
        client: &Client,
        signer: &S,
        ids: &[EventId],
    ) -> Result<(), Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        Self::publish_builder(
            client,
            signer,
            EventDeletionRequest::new()
                .ids(ids.iter().copied())
                .into_event_builder(),
        )
        .await
        .map(|_| ())
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Announces the repository and pushes its refs to the grasp servers,
    /// retracting the announcement on failure.
    ///
    /// The error says whether the retraction succeeded.
    async fn try_announce<S, P>(
        client: &Client,
        signer: &S,
        state: &SyncState,
        announcement: GitRepositoryAnnouncement,
        cx: &mut AsyncApp,
        on_step: &mut P,
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
        P: FnMut(PushStepStatus, &mut AsyncApp) -> Result<(), Error>,
    {
        let state_event = state
            .state_event(&announcement.id)
            .finalize_async(signer)
            .await?;
        let announcement_event = announcement.finalize_async(signer).await?;

        match state
            .announce_and_push(client, announcement_event.clone(), state_event, cx, on_step)
            .await
        {
            Ok(event) => Ok(event),
            Err(e) => {
                let retracted = Backend::retract(client, signer, &[announcement_event.id]).await;
                let retraction = match retracted {
                    Ok(()) => "The announcement has been retracted".to_owned(),
                    Err(error) => format!(
                        "Retracting the announcement failed: {error}, delete the repository to clean it up"
                    ),
                };

                bail!("{e}. {retraction}");
            }
        }
    }

    fn extract_master_key(credential: &str) -> Result<(&str, Keys), Error> {
        match credential.split_once("master=") {
            Some((base, nsec)) => {
                let keys = Keys::new(SecretKey::parse(nsec)?);
                Ok((base.trim_end_matches(['?', '&']), keys))
            }
            None => Ok((credential, Keys::generate())),
        }
    }

    fn with_master_key(uri: &str, keys: &Keys) -> String {
        let separator = if uri.contains('?') { '&' } else { '?' };
        let nsec = keys.secret_key().to_bech32().expect("infallible");
        format!("{uri}{separator}master={nsec}")
    }
}
