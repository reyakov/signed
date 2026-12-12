use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Error, anyhow, bail};
use gpui::{App, AppContext, Context, Entity, EventEmitter, Global, Task};
#[cfg(not(target_arch = "wasm32"))]
use gpui::{AsyncApp, WeakEntity};
use nostr::event::IntoEventBuilder;
#[cfg(not(target_arch = "wasm32"))]
use nostr::message::MachineReadablePrefix;
#[cfg(not(target_arch = "wasm32"))]
use nostr::nips::nip19::Nip19Coordinate;
#[cfg(target_arch = "wasm32")]
use nostr_browser_signer::BrowserSigner;
use nostr_connect::prelude::*;
use nostr_sdk::prelude::*;
use signed_core::{
    Announcement, Deletions, Filters, KIND_PRIVATE_GIT_RELAY_LIST, PrivateGitRelayList, RepoAddr,
    canonical_repository_url, git_http_authorization,
};
#[cfg(not(target_arch = "wasm32"))]
use signed_core::{AnnouncementOptions, PrivateRelayListError};
#[cfg(target_arch = "wasm32")]
use signed_git::WebHttpAuthorizer;
use signed_git::{GitCache, GitHttpAuth};
#[cfg(not(target_arch = "wasm32"))]
use signed_git::{Nip34Metadata, Repo};
use signed_nostr::{SignedAuthUrlHandler, UniversalSigner, Update};
use web_time::Instant;

use crate::bootstrap::{
    BOOTSTRAP_RELAYS, INDEXER_RELAYS, ensure_bootstrap_relays, subscribe_bootstrap_only,
    subscribe_relays_eose, sync_bootstrap_only, user_grasp_list_servers, user_private_git_relays,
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
const NIP98_REUSE_WINDOW: Duration = Duration::from_secs(30);

pub(crate) type AuthCache = Arc<Mutex<HashMap<(PublicKey, String), (Instant, String)>>>;
#[cfg(not(target_arch = "wasm32"))]
pub type LoadedAnnouncement = (Announcement, Option<String>);

#[cfg(not(target_arch = "wasm32"))]
struct TrackedSubscription {
    pending: HashSet<RelayUrl>,
    failed: usize,
    done: Option<futures::channel::oneshot::Sender<usize>>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Default)]
struct SubscriptionTracker {
    entries: Arc<Mutex<HashMap<SubscriptionId, TrackedSubscription>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl SubscriptionTracker {
    fn register(
        &self,
        id: SubscriptionId,
        pending: HashSet<RelayUrl>,
        failed: usize,
    ) -> futures::channel::oneshot::Receiver<usize> {
        let (sender, receiver) = futures::channel::oneshot::channel();
        if pending.is_empty() {
            if sender.send(failed).is_err() {
                log::debug!("subscription waiter dropped before immediate completion");
            }
            return receiver;
        }

        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(
            id,
            TrackedSubscription {
                pending,
                failed,
                done: Some(sender),
            },
        );
        receiver
    }

    fn finish_relay(&self, id: &SubscriptionId, relay: &RelayUrl, failed: bool) {
        let completed = {
            let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = guard.get_mut(id) else {
                return;
            };
            if !entry.pending.remove(relay) {
                return;
            }
            if failed {
                entry.failed += 1;
            }
            if entry.pending.is_empty() {
                guard.remove(id)
            } else {
                None
            }
        };

        if let Some(mut entry) = completed
            && let Some(done) = entry.done.take()
            && done.send(entry.failed).is_err()
        {
            log::debug!("subscription waiter dropped before relay completion");
        }
    }

    fn cancel(&self, id: &SubscriptionId) -> usize {
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .remove(id)
            .map_or(0, |entry| entry.failed + entry.pending.len())
    }
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    SignerRequired,
    PassphraseRequired,
    SignerChanged,
    PrivateRelaysChanged,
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
    PrivateRelays(PublicKey),
    Repo(Update),
}

impl UpdateEvent {
    async fn next(
        notifications: &mut (impl futures::Stream<Item = ClientNotification> + Unpin),
        seen: &mut HashSet<EventId>,
        #[cfg(not(target_arch = "wasm32"))] subscriptions: &SubscriptionTracker,
    ) -> Option<Self> {
        loop {
            match notifications.next().await {
                Some(ClientNotification::Message {
                    #[cfg(not(target_arch = "wasm32"))]
                    relay_url,
                    message,
                    ..
                }) => match *message {
                    RelayMessage::Event { event, .. } => {
                        let update = match event.kind {
                            Kind::Metadata => UpdateEvent::Profile(event.pubkey),
                            Kind::GitUserGraspList => UpdateEvent::Grasp(event.pubkey),
                            kind if kind == KIND_PRIVATE_GIT_RELAY_LIST => {
                                UpdateEvent::PrivateRelays(event.pubkey)
                            }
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
                    #[cfg(not(target_arch = "wasm32"))]
                    RelayMessage::EndOfStoredEvents {
                        subscription_id, ..
                    } => {
                        subscriptions.finish_relay(&subscription_id, &relay_url, false);
                    }
                    #[cfg(not(target_arch = "wasm32"))]
                    RelayMessage::Closed {
                        subscription_id,
                        message,
                    } => match MachineReadablePrefix::parse(&message) {
                        Some(MachineReadablePrefix::AuthRequired) => {}
                        prefix => {
                            subscriptions.finish_relay(
                                &subscription_id,
                                &relay_url,
                                prefix.is_some(),
                            );
                        }
                    },
                    _ => continue,
                },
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
    private_relays: HashSet<PublicKey>,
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
            Some(UpdateEvent::PrivateRelays(author)) => {
                self.private_relays.insert(author);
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
    session_restored: bool,
    private_relays: Vec<RelayUrl>,
    private_relays_error: Option<String>,
    tracked_private_relays: Arc<RwLock<HashSet<RelayUrl>>>,
    http_auth_cache: AuthCache,
    #[cfg(not(target_arch = "wasm32"))]
    subscriptions: SubscriptionTracker,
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
        cx.defer(move |cx| {
            weak.update(cx, |this, cx| {
                this.restore_session(cx);
            })
            .ok();
        });

        Self::with_pump(client, signer, None, cx)
    }

    fn with_pump(
        client: Client,
        signer: UniversalSigner,
        current_user: Option<PublicKey>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Subscribe to client notifications synchronously before returning so no early message is missed.
        let mut notifications = client.notifications();
        #[cfg(not(target_arch = "wasm32"))]
        let subscriptions = SubscriptionTracker::default();
        #[cfg(not(target_arch = "wasm32"))]
        let pump_subscriptions = subscriptions.clone();

        let pump: Task<Result<(), Error>> = cx.spawn(async move |this, cx| {
            let mut pending = PendingUpdates::default();
            let mut seen: HashSet<EventId> = HashSet::new();

            while pending.push(
                UpdateEvent::next(
                    &mut notifications,
                    &mut seen,
                    #[cfg(not(target_arch = "wasm32"))]
                    &pump_subscriptions,
                )
                .await,
            ) {
                let deadline = Instant::now() + PUMP_DEBOUNCE;

                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }

                    let timer = cx.background_executor().timer(deadline - now);
                    futures::pin_mut!(timer);

                    let next = UpdateEvent::next(
                        &mut notifications,
                        &mut seen,
                        #[cfg(not(target_arch = "wasm32"))]
                        &pump_subscriptions,
                    );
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
                let private_relays: Vec<PublicKey> = pending.private_relays.drain().collect();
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

                    for author in private_relays {
                        if this.current_user == Some(author) {
                            this.reload_private_relays(author, cx);
                        }
                    }
                })
                .ok();
            }

            Ok(())
        });

        Self {
            client,
            signer,
            current_user,
            inbox: cx.new(|_| Inbox::default()),
            passphrase_required: false,
            session_restored: current_user.is_some(),
            private_relays: Vec::new(),
            private_relays_error: None,
            tracked_private_relays: Arc::default(),
            http_auth_cache: Arc::default(),
            #[cfg(not(target_arch = "wasm32"))]
            subscriptions,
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
                            this.session_restored = true;
                            cx.emit(BackendEvent::SignerRequired);
                        }
                    })?;
                    return Ok(());
                }
                Err(error) => {
                    this.update(cx, |this, cx| {
                        if this.session == session {
                            this.session_restored = true;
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
                            this.session_restored = true;
                            this.passphrase_required = true;
                            cx.emit(BackendEvent::PassphraseRequired);
                        }
                    })?;
                } else {
                    this.update(cx, |this, cx| {
                        if this.session == session {
                            this.session_restored = true;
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
                        this.session_restored = true;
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
                let previous_user = this.current_user;
                if previous_user.is_some() && previous_user != Some(public_key) {
                    this.cleanup_private_state(previous_user, cx);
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

                let excluded_private = this.excluded_private_relays();
                let publishes = [
                    RelayList::new(relays).into_event_builder(),
                    metadata,
                    GitUserGraspList { grasp_servers }.into_event_builder(),
                ]
                .into_iter()
                .map(|builder| {
                    let client = this.client.clone();
                    let signer = this.signer.clone();
                    let excluded_private = excluded_private.clone();
                    cx.spawn_io(async move {
                        Backend::publish_builder_public(
                            &client,
                            &signer,
                            builder,
                            &excluded_private,
                        )
                        .await
                    })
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
        private: bool,
        action: &str,
    ) -> Result<(RepoAddr, String), Error> {
        if name.is_empty() {
            return Err(anyhow!("Repository name is required"));
        }

        if grasp_servers.is_empty() {
            return Err(anyhow!(if private {
                "Add at least one private grasp server"
            } else {
                "Add at least one grasp server"
            }));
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
    #[expect(clippy::too_many_arguments, reason = "announcement event fields")]
    fn build_announcement_event(
        repo_id: String,
        name: String,
        description: String,
        clone_urls: Vec<Url>,
        servers: Vec<RelayUrl>,
        euc: Option<Sha1Hash>,
        private: bool,
        options: &AnnouncementOptions,
    ) -> EventBuilder {
        let builder = GitRepositoryAnnouncement {
            id: repo_id,
            name: Some(name),
            description: (!description.is_empty()).then_some(description),
            web: options.normalized_web(),
            clone: clone_urls,
            relays: servers,
            euc,
            maintainers: Vec::new(),
        }
        .into_event_builder();

        let builder = options.apply_tags(builder);

        if private {
            builder.tag(["private", "true"])
        } else {
            builder
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(clippy::too_many_arguments, reason = "repository creation inputs")]
    pub fn create_repository(
        &mut self,
        name: &str,
        description: &str,
        folder: PathBuf,
        grasp_servers: Vec<RelayUrl>,
        private: bool,
        options: AnnouncementOptions,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Announcement, PathBuf), Error>> {
        let name = name.trim().to_owned();
        let description = description.trim().to_owned();

        let (addr, owner) = match self.new_repo_addr(&name, &grasp_servers, private, "create") {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };

        if !folder.is_dir() {
            return Task::ready(Err(anyhow!("Choose a folder for the repository")));
        }

        let repo_id = addr.identifier().to_owned();
        let user = addr.public_key();
        let servers = grasp_servers.clone();

        let client = self.client.clone();
        let signer = self.signer.clone();
        let auth_cache = Arc::clone(&self.http_auth_cache);
        let excluded_private = self.excluded_private_relays();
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
                    let repo = Repo::open(&destination)?;

                    if let Some(base) = servers.first().and_then(grasp_base_url) {
                        let url = format!("{base}/{owner}/{repo_id}.git");
                        repo.set_origin(&url)?;
                    }

                    if private {
                        repo.set_nostr_private(true)?;
                    }

                    Ok::<_, Error>(commit)
                }
            });

            let commit = work.await?;
            let commit_sha = Sha1Hash::from_str(&commit).map_err(|_| anyhow!("invalid id"))?;

            let clone_urls: Vec<Url> = servers
                .iter()
                .filter_map(|relay| grasp_clone_url(relay, &owner, &repo_id))
                .collect();

            let announcement_builder = Self::build_announcement_event(
                repo_id.clone(),
                name,
                description,
                clone_urls.clone(),
                servers.clone(),
                Some(commit_sha),
                private,
                &options,
            );

            let auth = if private {
                let urls: Vec<String> = clone_urls.iter().map(ToString::to_string).collect();
                Some(Self::build_git_http_auth(&signer, user, &auth_cache, &urls).await?)
            } else {
                None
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
            let event = Self::try_announce(
                &client,
                &signer,
                &state,
                announcement_builder,
                &repo_id,
                &servers,
                private,
                auth.as_ref(),
                &excluded_private,
                cx,
                on_step,
            )
            .await?;
            let announcement = Announcement::from_event(&event)?;

            if private {
                this.update(cx, |backend, cx| {
                    backend.ensure_private_git_relays(servers, cx);
                })?;
            }

            Ok((announcement, destination))
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(clippy::too_many_arguments, reason = "repository publish inputs")]
    pub fn publish_local_repo(
        &mut self,
        path: PathBuf,
        name: &str,
        description: &str,
        grasp_servers: Vec<RelayUrl>,
        default_branch: Option<String>,
        private: bool,
        options: AnnouncementOptions,
        cx: &mut Context<Self>,
    ) -> Task<Result<Announcement, Error>> {
        let name = name.trim().to_owned();
        let description = description.trim().to_owned();

        let (addr, owner) = match self.new_repo_addr(&name, &grasp_servers, private, "publish") {
            Ok(value) => value,
            Err(error) => return Task::ready(Err(error)),
        };

        let repo_id = addr.identifier().to_owned();
        let user = addr.public_key();
        let servers = grasp_servers.clone();

        let client = self.client.clone();
        let signer = self.signer.clone();
        let auth_cache = Arc::clone(&self.http_auth_cache);
        let excluded_private = self.excluded_private_relays();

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
            let clone_urls: Vec<Url> = servers
                .iter()
                .filter_map(|relay| grasp_clone_url(relay, &owner, &repo_id))
                .collect();

            let announcement_builder = Self::build_announcement_event(
                repo_id.clone(),
                name,
                description,
                clone_urls.clone(),
                servers.clone(),
                euc,
                private,
                &options,
            );

            let auth = if private {
                let urls: Vec<String> = clone_urls.iter().map(ToString::to_string).collect();
                Some(Self::build_git_http_auth(&signer, user, &auth_cache, &urls).await?)
            } else {
                None
            };

            let on_step = &mut Self::push_progress(this.clone(), addr.clone());

            let event = Self::try_announce(
                &client,
                &signer,
                &state,
                announcement_builder,
                &repo_id,
                &servers,
                private,
                auth.as_ref(),
                &excluded_private,
                cx,
                on_step,
            )
            .await?;

            let announcement = Announcement::from_event(&event)?;
            let metadata = Nip34Metadata::from_announcement(&announcement)?;
            let servers_for_list = servers.clone();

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

                if private && let Err(error) = repo.set_nostr_private(true) {
                    log::warn!("failed to record nostr.private: {error}");
                }

                if let Err(error) = repo.write_nip34_json(&metadata) {
                    log::warn!("failed to write nip34.json: {error:#}");
                }
            })
            .await;

            if private {
                this.update(cx, |backend, cx| {
                    backend.ensure_private_git_relays(servers_for_list, cx);
                })?;
            }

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
        let auth_cache = Arc::clone(&self.http_auth_cache);
        let excluded_private = self.excluded_private_relays();

        cx.spawn(async move |this, cx| {
            let _guard = cx.on_drop(&this, {
                let addr = addr.clone();
                move |backend, _cx| {
                    backend.pushing_repos.remove(&addr);
                }
            });

            let auth = if announcement.private {
                let owner = announcement.owner.to_bech32()?;
                let mut auth_urls: Vec<String> =
                    announcement.clone.iter().map(ToString::to_string).collect();
                for relay in &announcement.relays {
                    if let Some(url) = grasp_clone_url(relay, &owner, &announcement.id) {
                        auth_urls.push(url.to_string());
                    }
                }
                Some(Self::build_git_http_auth(&signer, user, &auth_cache, &auth_urls).await?)
            } else {
                None
            };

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
                    let ls_auth = auth.clone();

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
                                if let Ok(refs) = repo.ls_remote(url, ls_auth.as_ref()) {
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
                    state
                        .reconcile(&announcement, &published_state, auth.as_ref(), cx)
                        .await?;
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
                    .push_to_grasps(
                        &client,
                        event,
                        &announcement,
                        auth.as_ref(),
                        &excluded_private,
                        cx,
                        on_step,
                    )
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
        let excluded_private = self.excluded_private_relays();

        let addr = addr.clone();

        cx.spawn(async move |_this, cx| {
            let (ids, stored_announcement) = cx
                .spawn_io({
                    let client = client.clone();
                    let addr = addr.clone();

                    async move {
                        let db = client.database();
                        let deletions =
                            Deletions::from_events(db.query(Filters::deletions()).await?);
                        let stored =
                            Self::stored_announcement_with_privacy(&client, &addr, &deletions)
                                .await?;
                        let state_filter = stored
                            .as_ref()
                            .map(Announcement::state_filter)
                            .unwrap_or_else(|| addr.state_filter());

                        let mut ids = Vec::new();
                        for filter in [
                            addr.announcement_filter(),
                            state_filter,
                            addr.activity_filter(),
                        ] {
                            ids.extend(db.query(filter).await?.into_iter().map(|event| event.id));
                        }

                        Ok::<_, Error>((ids, stored))
                    }
                })
                .await?;

            if let Some(announcement) =
                stored_announcement.filter(|announcement| announcement.private)
            {
                Backend::retract_to_relays(&client, &signer, &ids, &announcement.relays).await?;

                let state_filter = announcement.state_filter();
                cx.spawn_io({
                    let client = client.clone();
                    let addr = addr.clone();
                    async move {
                        for filter in [
                            addr.announcement_filter(),
                            state_filter,
                            addr.activity_filter(),
                        ] {
                            if let Err(error) = client.database().delete(filter).await {
                                log::warn!(
                                    "failed to purge deleted private repository events: {error}"
                                );
                            }
                        }
                        if let Some(cache) = GitCache::try_global() {
                            cache.evict(&addr);
                        }
                    }
                })
                .await;

                Ok(())
            } else {
                Backend::retract_public(&client, &signer, &ids, &excluded_private).await
            }
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn subscribe_relays_and_wait(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        relays: &[RelayUrl],
        filters: Vec<Filter>,
        timeout: impl Future<Output = ()>,
    ) -> usize {
        if relays.is_empty() || filters.is_empty() {
            return 0;
        }

        let mut target: HashMap<RelayUrl, Vec<Filter>> = HashMap::new();
        let mut connected: HashSet<RelayUrl> = HashSet::new();
        let mut failed = 0usize;

        for relay in relays {
            if let Err(error) = client.add_relay(relay).and_connect().await {
                log::warn!("failed to connect private relay {relay}: {error}");
                failed += 1;
                continue;
            }
            connected.insert(relay.clone());
            target.insert(relay.clone(), filters.clone());
        }

        if target.is_empty() {
            return failed;
        }

        let id = SubscriptionId::generate();
        let done = subscriptions.register(id.clone(), connected, failed);
        let opts = SubscribeAutoCloseOptions::default()
            .exit_policy(ReqExitPolicy::ExitOnEOSE)
            .timeout(Some(Duration::from_secs(10)));

        match client
            .subscribe(target)
            .with_id(id.clone())
            .close_on(opts)
            .await
        {
            Ok(output) => {
                for relay in output.failed.keys() {
                    subscriptions.finish_relay(&id, relay, true);
                }
            }
            Err(error) => {
                log::warn!("failed to subscribe private relays: {error}");
                return subscriptions.cancel(&id);
            }
        }

        futures::pin_mut!(done);
        futures::pin_mut!(timeout);

        match futures::future::select(done, timeout).await {
            futures::future::Either::Left((Ok(failed_count), _)) => failed_count,
            futures::future::Either::Left((Err(_), _)) | futures::future::Either::Right(_) => {
                subscriptions.cancel(&id)
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Reads `addr` from DB first, then subscribes to private relays (hints + kind 10318) or bootstrap relays without leaking failed private lookups.
    pub fn load_announcement(
        &self,
        addr: RepoAddr,
        relay_hints: Vec<RelayUrl>,
        cx: &App,
    ) -> Task<Result<Option<LoadedAnnouncement>, Error>> {
        let client = self.client.clone();
        let signer = self.signer.clone();
        let user = self.current_user;
        let subscriptions = self.subscriptions.clone();
        let executor = cx.background_executor().clone();

        cx.spawn_io(async move {
            if let Some(found) = Self::stored_announcement(&client, &addr).await? {
                return Ok(Some(found));
            }

            let mut candidate_relays: Vec<RelayUrl> = Vec::new();
            for relay in relay_hints {
                if !candidate_relays.contains(&relay) {
                    candidate_relays.push(relay);
                }
            }

            let mut had_stored_private_list = false;
            if let Some(user) = user {
                match user_private_git_relays(&client, &signer, user).await {
                    Ok(Some(list)) => {
                        had_stored_private_list = true;
                        for relay in list.relays {
                            if !candidate_relays.contains(&relay) {
                                candidate_relays.push(relay);
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error @ PrivateRelayListError::Signer(_)) => return Err(error.into()),
                    Err(PrivateRelayListError::Invalid(reason)) => {
                        log::warn!("invalid kind 10318 list: {reason}");
                    }
                }
            }

            let filters = vec![
                Filter::new()
                    .kind(Kind::GitRepoAnnouncement)
                    .identifier(addr.identifier()),
                addr.state_filter(),
            ];

            if !candidate_relays.is_empty() {
                let failed_count = Self::subscribe_relays_and_wait(
                    &client,
                    &subscriptions,
                    &candidate_relays,
                    filters.clone(),
                    executor.timer(Duration::from_secs(10)),
                )
                .await;
                if let Some(found) = Self::stored_announcement(&client, &addr).await? {
                    return Ok(Some(found));
                }
                if failed_count > 0 {
                    bail!("private relay lookup failed; refusing to query public bootstrap relays");
                }
            }

            if let Some(user) = user
                && !had_stored_private_list
            {
                if let Err(error) = sync_bootstrap_only(
                    &client,
                    Filters::private_git_relay_list(user).limit(1),
                    SyncOptions::default(),
                )
                .await
                {
                    log::warn!("failed to sync kind 10318 from bootstrap relays: {error}");
                }

                let synced_relays = match user_private_git_relays(&client, &signer, user).await {
                    Ok(Some(list)) => list
                        .relays
                        .into_iter()
                        .filter(|relay| !candidate_relays.contains(relay))
                        .collect::<Vec<_>>(),
                    Ok(None) => Vec::new(),
                    Err(error @ PrivateRelayListError::Signer(_)) => return Err(error.into()),
                    Err(PrivateRelayListError::Invalid(reason)) => {
                        log::warn!("invalid kind 10318 list: {reason}");
                        Vec::new()
                    }
                };

                if !synced_relays.is_empty() {
                    let failed_count = Self::subscribe_relays_and_wait(
                        &client,
                        &subscriptions,
                        &synced_relays,
                        filters,
                        executor.timer(Duration::from_secs(10)),
                    )
                    .await;
                    if let Some(found) = Self::stored_announcement(&client, &addr).await? {
                        return Ok(Some(found));
                    }
                    if failed_count > 0 {
                        bail!(
                            "private relay lookup failed; refusing to query public bootstrap relays"
                        );
                    }
                }
            }

            sync_bootstrap_only(&client, addr.announcement_filter(), SyncOptions::default())
                .await?;
            Self::stored_announcement(&client, &addr).await
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Re-subscribes/syncs the announcement of `addr`, querying only `relays` when `private` is true.
    pub fn refresh_announcement(
        &self,
        addr: RepoAddr,
        relays: Vec<RelayUrl>,
        private: bool,
        cx: &App,
    ) -> Task<Result<Option<LoadedAnnouncement>, Error>> {
        let client = self.client.clone();
        let subscriptions = self.subscriptions.clone();
        let timeout = cx.background_executor().timer(Duration::from_secs(10));

        cx.spawn_io(async move {
            if private {
                let filters = vec![
                    Filter::new()
                        .kind(Kind::GitRepoAnnouncement)
                        .identifier(addr.identifier()),
                    addr.state_filter(),
                ];
                let failed_count = Self::subscribe_relays_and_wait(
                    &client,
                    &subscriptions,
                    &relays,
                    filters,
                    timeout,
                )
                .await;
                if failed_count > 0 {
                    log::warn!(
                        "private announcement refresh had {failed_count} failed relay subscription(s)"
                    );
                }
                return Self::stored_announcement(&client, &addr).await;
            }

            let filter = addr.announcement_filter();
            if let Err(error) =
                sync_bootstrap_only(&client, filter.clone(), SyncOptions::default()).await
            {
                log::warn!("failed to refresh announcement from bootstrap relays: {error}");
            }

            let mut targets = Vec::new();
            for relay in &relays {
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

            Self::stored_announcement(&client, &addr).await
        })
    }

    async fn stored_announcement_with_privacy(
        client: &Client,
        addr: &RepoAddr,
        deletions: &Deletions,
    ) -> Result<Option<Announcement>, Error> {
        let db = client.database();
        let events = db
            .query(
                Filter::new()
                    .kind(Kind::GitRepoAnnouncement)
                    .identifier(addr.identifier()),
            )
            .await?;

        let mut by_repo: HashMap<RepoAddr, Announcement> = HashMap::new();
        for event in events {
            if deletions.is_deleted(&event) {
                continue;
            }
            let Ok(announcement) = Announcement::from_event(&event) else {
                continue;
            };
            let entry_addr = announcement.addr();
            match by_repo.get(&entry_addr) {
                Some(existing) if existing.created_at >= announcement.created_at => {}
                _ => {
                    by_repo.insert(entry_addr, announcement);
                }
            }
        }

        let mut announcements: Vec<Announcement> = by_repo.into_values().collect();
        Announcement::apply_recursive_privacy(&mut announcements);

        Ok(announcements
            .into_iter()
            .find(|announcement| announcement.addr() == *addr))
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Returns whether any live announcement for `identifier` writable by `user` is effectively private.
    pub async fn repo_is_private(
        client: &Client,
        identifier: &str,
        user: &PublicKey,
    ) -> Result<bool, Error> {
        let db = client.database();
        let deletions = Deletions::from_events(db.query(Filters::deletions()).await?);
        let events = db
            .query(
                Filter::new()
                    .kind(Kind::GitRepoAnnouncement)
                    .identifier(identifier),
            )
            .await?;

        let mut by_repo: HashMap<RepoAddr, Announcement> = HashMap::new();
        for event in events {
            if deletions.is_deleted(&event) {
                continue;
            }
            let Ok(announcement) = Announcement::from_event(&event) else {
                continue;
            };
            let addr = announcement.addr();
            match by_repo.get(&addr) {
                Some(existing) if existing.created_at >= announcement.created_at => {}
                _ => {
                    by_repo.insert(addr, announcement);
                }
            }
        }

        let mut announcements: Vec<Announcement> = by_repo.into_values().collect();
        Announcement::apply_recursive_privacy(&mut announcements);

        Ok(announcements
            .iter()
            .any(|announcement| announcement.private && announcement.can_push(user)))
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn stored_announcement(
        client: &Client,
        addr: &RepoAddr,
    ) -> Result<Option<LoadedAnnouncement>, Error> {
        let db = client.database();
        let deletions = Deletions::from_events(db.query(Filters::deletions()).await?);

        let Some(announcement) =
            Self::stored_announcement_with_privacy(client, addr, &deletions).await?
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
        // Read stored kind 10318 private relays from the local database first;
        // newly subscribed events update them through the global notification pump.
        self.reload_private_relays(public_key, cx);

        let client = self.client.clone();

        cx.spawn(async move |this, cx| {
            let result: Result<(), anyhow::Error> = cx
                .spawn_io(async move {
                    ensure_bootstrap_relays(&client).await?;

                    for filter in Filters::user_metadata(public_key) {
                        client.sync(filter).await?;
                    }

                    if let Err(error) = subscribe_bootstrap_only(
                        &client,
                        vec![Filters::private_git_relay_list(public_key).limit(1)],
                    )
                    .await
                    {
                        log::warn!("failed to subscribe kind 10318 on bootstrap relays: {error}");
                    }

                    Ok(())
                })
                .await;

            if let Err(error) = result {
                this.update(cx, |_this, cx| {
                    cx.emit(BackendEvent::error(error.to_string()));
                })?;
            }

            Ok::<(), Error>(())
        })
        .detach();
    }

    fn reload_private_relays(&mut self, public_key: PublicKey, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let signer = self.signer.clone();
        let session = self.session;

        let load =
            cx.spawn_io(async move { user_private_git_relays(&client, &signer, public_key).await });

        cx.spawn(async move |this, cx| {
            let loaded = load.await;
            this.update(cx, |this, cx| {
                if this.session != session || this.current_user != Some(public_key) {
                    return;
                }

                match loaded {
                    Ok(Some(list)) => {
                        let removed: Vec<RelayUrl> = this
                            .private_relays
                            .iter()
                            .filter(|relay| !list.relays.contains(relay))
                            .cloned()
                            .collect();
                        this.private_relays = list.relays.clone();
                        this.private_relays_error = None;
                        this.disconnect_private_relays(removed, cx);
                        this.track_private_relays(&list.relays);
                        this.subscribe_private_relays(
                            list.relays,
                            vec![
                                Filters::all_announcements(),
                                Filters::all_states(),
                                Filters::deletions(),
                            ],
                            cx,
                        );
                        this.sync_inbox(cx);
                        cx.emit(BackendEvent::PrivateRelaysChanged);
                        cx.notify();
                    }
                    Ok(None) => {
                        let removed = std::mem::take(&mut this.private_relays);
                        this.private_relays_error = None;
                        this.disconnect_private_relays(removed, cx);
                        cx.emit(BackendEvent::PrivateRelaysChanged);
                        cx.notify();
                    }
                    Err(error) => {
                        this.private_relays_error = Some(error.to_string());
                        cx.notify();
                    }
                }
            })?;

            Ok::<(), Error>(())
        })
        .detach();
    }

    /// Saves and publishes the user's NIP-44 encrypted kind 10318 private Git relay list.
    pub fn save_private_git_relays(
        &mut self,
        relays: Vec<RelayUrl>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<RelayUrl>, Error>> {
        let Some(public_key) = self.current_user else {
            return Task::ready(Err(anyhow!("Sign in to update private Git relays")));
        };

        let list = PrivateGitRelayList::new(relays);
        let client = self.client.clone();
        let signer = self.signer.clone();
        let session = self.session;
        let excluded_private = self.excluded_private_relays();

        cx.spawn(async move |this, cx| {
            let published_relays = list.relays.clone();
            cx.spawn_io(async move {
                let previous = client
                    .database()
                    .query(Filters::private_git_relay_list(public_key))
                    .await?
                    .into_iter()
                    .map(|event| event.created_at)
                    .max();

                let event = list.to_event(&signer, previous).await?;
                ensure_bootstrap_relays(&client).await?;
                Backend::publish_public(&client, &event, &excluded_private).await?;

                if let Err(error) = client.send_event(&event).to_nip65().await {
                    log::debug!("best-effort NIP-65 publish for kind 10318 failed: {error}");
                }

                Ok::<_, Error>(())
            })
            .await?;

            this.update(cx, |this, cx| {
                if this.session != session || this.current_user != Some(public_key) {
                    return;
                }

                let removed: Vec<RelayUrl> = this
                    .private_relays
                    .iter()
                    .filter(|relay| !published_relays.contains(relay))
                    .cloned()
                    .collect();
                let added: Vec<RelayUrl> = published_relays
                    .iter()
                    .filter(|relay| !this.private_relays.contains(relay))
                    .cloned()
                    .collect();

                this.private_relays = published_relays.clone();
                this.private_relays_error = None;
                this.disconnect_private_relays(removed, cx);
                this.track_private_relays(&published_relays);
                if !added.is_empty() {
                    this.subscribe_private_relays(
                        added,
                        vec![
                            Filters::all_announcements(),
                            Filters::all_states(),
                            Filters::deletions(),
                        ],
                        cx,
                    );
                }
                this.sync_inbox(cx);
                cx.emit(BackendEvent::PrivateRelaysChanged);
                cx.notify();
            })?;

            Ok(published_relays)
        })
    }

    /// Appends any missing `relays` to the user's kind 10318 list in the background.
    pub fn ensure_private_git_relays(&mut self, relays: Vec<RelayUrl>, cx: &mut Context<Self>) {
        if self.current_user.is_none() {
            return;
        }

        let missing: Vec<RelayUrl> = relays
            .into_iter()
            .filter(|relay| !self.private_relays.contains(relay))
            .collect();
        if missing.is_empty() {
            return;
        }

        let mut updated = self.private_relays.clone();
        updated.extend(missing);
        let save = self.save_private_git_relays(updated, cx);

        cx.spawn(async move |_this, _cx| {
            if let Err(error) = save.await {
                log::warn!("failed to add servers to private Git relay list: {error}");
            }
        })
        .detach();
    }

    /// Subscribes to private relays using NIP-42-safe `REQ` and tracks them for sign-out cleanup.
    pub fn subscribe_private_relays(
        &mut self,
        relays: Vec<RelayUrl>,
        filters: Vec<Filter>,
        cx: &mut Context<Self>,
    ) {
        if self.current_user.is_none() || relays.is_empty() || filters.is_empty() {
            return;
        }

        self.track_private_relays(&relays);
        let client = self.client.clone();

        cx.spawn_io(async move {
            if let Err(error) = subscribe_relays_eose(&client, &relays, filters).await {
                log::warn!("private relay subscription failed: {error}");
            }
            Ok::<(), Error>(())
        })
        .detach();
    }

    fn track_private_relays(&self, relays: &[RelayUrl]) {
        let mut tracked = self
            .tracked_private_relays
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        tracked.extend(relays.iter().cloned());
    }

    fn disconnect_private_relays(&self, relays: Vec<RelayUrl>, cx: &mut Context<Self>) {
        if relays.is_empty() {
            return;
        }

        {
            let mut tracked = self
                .tracked_private_relays
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            for relay in &relays {
                tracked.remove(relay);
            }
        }

        let protected = Self::protected_relays();
        let to_disconnect: Vec<RelayUrl> = relays
            .into_iter()
            .filter(|relay| !protected.contains(relay))
            .collect();
        if to_disconnect.is_empty() {
            return;
        }

        let client = self.client.clone();
        cx.spawn_io(async move {
            for relay in to_disconnect {
                if let Err(error) = client.remove_relay(&relay).force().await {
                    log::warn!("failed to disconnect removed private relay {relay}: {error}");
                }
            }
        })
        .detach();
    }

    fn cleanup_private_state(&mut self, previous_user: Option<PublicKey>, cx: &mut Context<Self>) {
        self.http_auth_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.private_relays.clear();
        self.private_relays_error = None;

        let tracked: Vec<RelayUrl> = std::mem::take(
            &mut *self
                .tracked_private_relays
                .write()
                .unwrap_or_else(PoisonError::into_inner),
        )
        .into_iter()
        .collect();

        let client = self.client.clone();
        cx.spawn_io(async move {
            if let Err(error) = Self::purge_private_data(client, tracked, previous_user).await {
                log::warn!("failed to purge private repository state: {error}");
            }
        })
        .detach();
    }

    /// Disconnects tracked private relays, evicts private mirrors, and removes private events from DB.
    pub async fn purge_private_data(
        client: Client,
        tracked_private_relays: Vec<RelayUrl>,
        previous_user: Option<PublicKey>,
    ) -> Result<(), Error> {
        let protected = Self::protected_relays();
        for relay in tracked_private_relays {
            if protected.contains(&relay) {
                continue;
            }
            if let Err(error) = client.remove_relay(&relay).force().await {
                log::warn!("failed to disconnect private relay {relay}: {error}");
            }
        }

        let db = client.database();
        let events = db.query(Filters::all_announcements()).await?;
        let mut by_repo: HashMap<RepoAddr, Announcement> = HashMap::new();
        for event in events {
            let Ok(announcement) = Announcement::from_event(&event) else {
                continue;
            };
            let addr = announcement.addr();
            match by_repo.get(&addr) {
                Some(existing) if existing.created_at >= announcement.created_at => {}
                _ => {
                    by_repo.insert(addr, announcement);
                }
            }
        }

        let mut announcements: Vec<Announcement> = by_repo.into_values().collect();
        Announcement::apply_recursive_privacy(&mut announcements);

        for announcement in announcements
            .into_iter()
            .filter(|announcement| announcement.private)
        {
            let addr = announcement.addr();
            if let Some(cache) = GitCache::try_global() {
                cache.evict(&addr);
            }
            for filter in [
                addr.announcement_filter(),
                announcement.state_filter(),
                addr.activity_filter(),
            ] {
                if let Err(error) = db.delete(filter).await {
                    log::warn!("failed to delete private repository events for {addr}: {error}");
                }
            }
        }

        if let Some(previous_user) = previous_user
            && let Err(error) = db
                .delete(Filters::private_git_relay_list(previous_user))
                .await
        {
            log::warn!("failed to delete cached kind 10318 event: {error}");
        }

        Ok(())
    }

    fn protected_relays() -> HashSet<RelayUrl> {
        BOOTSTRAP_RELAYS
            .iter()
            .chain(INDEXER_RELAYS.iter())
            .filter_map(|url| RelayUrl::parse(url).ok())
            .collect()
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

    pub fn session_restored(&self) -> bool {
        self.session_restored
    }

    pub fn private_git_relays(&self) -> &[RelayUrl] {
        &self.private_relays
    }

    pub fn private_relays_error(&self) -> Option<&str> {
        self.private_relays_error.as_deref()
    }

    pub(crate) fn excluded_private_relays(&self) -> HashSet<RelayUrl> {
        self.tracked_private_relays
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn auth_cache(&self) -> AuthCache {
        Arc::clone(&self.http_auth_cache)
    }

    async fn prepare_http_auth_header(
        signer: &UniversalSigner,
        user: PublicKey,
        cache: &AuthCache,
        url: &str,
    ) -> Result<Option<String>, Error> {
        let Some(canonical) = canonical_repository_url(url) else {
            return Ok(None);
        };
        let key = (user, canonical.to_string());

        {
            let guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((created_at, header)) = guard.get(&key)
                && created_at.elapsed() < NIP98_REUSE_WINDOW
            {
                return Ok(Some(header.clone()));
            }
        }

        let Some(header) = git_http_authorization(canonical.as_str(), signer).await? else {
            return Ok(None);
        };

        {
            let mut guard = cache.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.len() > 256 {
                guard.retain(|_, (created_at, _)| created_at.elapsed() < NIP98_REUSE_WINDOW);
            }
            guard.insert(key, (Instant::now(), header.clone()));
        }

        Ok(Some(header))
    }

    pub(crate) async fn build_git_http_auth(
        signer: &UniversalSigner,
        user: PublicKey,
        cache: &AuthCache,
        urls: &[String],
    ) -> Result<GitHttpAuth, Error> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut seen = HashSet::new();
            let mut pairs = Vec::new();
            for url in urls {
                let Some(canonical) = canonical_repository_url(url) else {
                    continue;
                };
                if !seen.insert(canonical.to_string()) {
                    continue;
                }
                if let Some(header) =
                    Self::prepare_http_auth_header(signer, user, cache, canonical.as_str()).await?
                {
                    pairs.push((canonical.to_string(), header));
                }
            }
            Ok(GitHttpAuth::from_pairs(pairs))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = urls;
            let signer = signer.clone();
            let cache = Arc::clone(cache);
            let authorizer: WebHttpAuthorizer = Arc::new(move |url| {
                let signer = signer.clone();
                let cache = Arc::clone(&cache);
                Box::pin(async move {
                    Self::prepare_http_auth_header(&signer, user, &cache, &url).await
                })
            });
            Ok(GitHttpAuth::from_authorizer(authorizer))
        }
    }

    /// Prepares GRASP-08 NIP-98 HTTP authorization covering `urls` for the active signed-in user.
    pub fn git_http_auth(&self, urls: Vec<String>, cx: &App) -> Task<Result<GitHttpAuth, Error>> {
        let Some(user) = self.current_user else {
            return Task::ready(Err(anyhow!("Sign in to access private repositories")));
        };
        let signer = self.signer.clone();
        let cache = Arc::clone(&self.http_auth_cache);

        cx.spawn_io(async move { Self::build_git_http_auth(&signer, user, &cache, &urls).await })
    }

    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        self.supersede_session();

        let previous_user = self.current_user.take();
        // Nothing may be signed with the identity the user just left.
        self.signer.swap_inner(Keys::generate());
        self.passphrase_required = false;
        self.cleanup_private_state(previous_user, cx);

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

            let announcements = repo_store.read(cx).accessible_announcements_for(&me);
            let public_relays: HashSet<RelayUrl> = announcements
                .iter()
                .filter(|announcement| !announcement.private && announcement.can_push(&me))
                .flat_map(|announcement| announcement.relays.iter().cloned())
                .collect();

            let mut private_relays: HashSet<RelayUrl> =
                self.private_relays.iter().cloned().collect();
            private_relays.extend(
                announcements
                    .iter()
                    .filter(|announcement| announcement.private)
                    .flat_map(|announcement| announcement.relays.iter().cloned()),
            );

            if !public_relays.is_empty() {
                let relays: Vec<RelayUrl> = public_relays.into_iter().collect();
                self.connect_repo_relays(relays, filters.clone(), cx);
            }

            if !private_relays.is_empty() {
                let relays: Vec<RelayUrl> = private_relays.into_iter().collect();
                self.subscribe_private_relays(relays, filters, cx);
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
                        let previous_user = this.current_user;
                        if previous_user.is_some() && previous_user != Some(public_key) {
                            this.cleanup_private_state(previous_user, cx);
                        }
                        this.signer.swap_inner(new_signer);
                        this.current_user = Some(public_key);
                        this.passphrase_required = false;
                        this.session_restored = true;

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

    /// Publishes `event` exclusively to `relays`, never falling back to broadcast or NIP-65 gossip.
    pub async fn publish_to_relays(
        client: &Client,
        event: &Event,
        relays: &[RelayUrl],
    ) -> Result<(), Error> {
        if relays.is_empty() {
            bail!("private repository lists no relays");
        }

        for relay in relays {
            if let Err(error) = client.add_relay(relay).and_connect().await {
                log::warn!("failed to connect relay {relay}: {error}");
            }
        }

        let output = client.send_event(event).to(relays.iter().cloned()).await?;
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

    /// Signs `builder` and publishes it exclusively to `relays`.
    pub async fn publish_builder_to_relays<S>(
        client: &Client,
        signer: &S,
        builder: EventBuilder,
        relays: &[RelayUrl],
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        let event = builder.finalize_async(signer).await?;
        Self::publish_to_relays(client, &event, relays).await?;
        Ok(event)
    }

    /// Publishes a deletion request for `ids` exclusively to `relays`.
    pub async fn retract_to_relays<S>(
        client: &Client,
        signer: &S,
        ids: &[EventId],
        relays: &[RelayUrl],
    ) -> Result<(), Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        Self::publish_builder_to_relays(
            client,
            signer,
            EventDeletionRequest::new()
                .ids(ids.iter().copied())
                .into_event_builder(),
            relays,
        )
        .await
        .map(|_| ())
    }

    /// Publishes a public event to write relays while excluding any tracked private relays.
    pub async fn publish_public(
        client: &Client,
        event: &Event,
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<(), Error> {
        let mut targets: Vec<RelayUrl> = client
            .relays()
            .with_capabilities(RelayCapabilities::WRITE)
            .await
            .into_keys()
            .filter(|relay| !excluded_private.contains(relay))
            .collect();

        if targets.is_empty() {
            ensure_bootstrap_relays(client).await?;
            targets = BOOTSTRAP_RELAYS
                .iter()
                .filter_map(|url| RelayUrl::parse(url).ok())
                .filter(|relay| !excluded_private.contains(relay))
                .collect();
        }

        let output = client.send_event(event).to(targets).await?;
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

    /// Signs and publishes a public `builder` to write relays excluding tracked private relays.
    pub(crate) async fn publish_builder_public<S>(
        client: &Client,
        signer: &S,
        builder: EventBuilder,
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        let event = builder.finalize_async(signer).await?;
        Self::publish_public(client, &event, excluded_private).await?;
        Ok(event)
    }

    /// Publishes one deletion request for `ids` to public write relays.
    pub(crate) async fn retract_public<S>(
        client: &Client,
        signer: &S,
        ids: &[EventId],
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<(), Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        Self::publish_builder_public(
            client,
            signer,
            EventDeletionRequest::new()
                .ids(ids.iter().copied())
                .into_event_builder(),
            excluded_private,
        )
        .await
        .map(|_| ())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::too_many_arguments,
        reason = "announcement and retraction inputs"
    )]
    /// Announces the repository and pushes its refs to the grasp servers,
    /// retracting the announcement on failure.
    ///
    /// The error says whether the retraction succeeded.
    async fn try_announce<S, P>(
        client: &Client,
        signer: &S,
        state: &SyncState,
        announcement_builder: EventBuilder,
        repo_id: &str,
        servers: &[RelayUrl],
        private: bool,
        auth: Option<&GitHttpAuth>,
        excluded_private: &HashSet<RelayUrl>,
        cx: &mut AsyncApp,
        on_step: &mut P,
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
        P: FnMut(PushStepStatus, &mut AsyncApp) -> Result<(), Error>,
    {
        let state_event = state.state_event(repo_id).finalize_async(signer).await?;
        let announcement_event = announcement_builder.finalize_async(signer).await?;

        match state
            .announce_and_push(
                client,
                announcement_event.clone(),
                state_event,
                auth,
                excluded_private,
                cx,
                on_step,
            )
            .await
        {
            Ok(event) => Ok(event),
            Err(e) => {
                let retracted = if private {
                    Backend::retract_to_relays(client, signer, &[announcement_event.id], servers)
                        .await
                } else {
                    Backend::retract_public(
                        client,
                        signer,
                        &[announcement_event.id],
                        excluded_private,
                    )
                    .await
                };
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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use gpui::TestAppContext;
    use nostr_memory::MemoryDatabase;
    use nostr_sdk::authenticator::SignerAuthenticator;
    use nostr_sdk::local_relay::{
        LocalRelay, LocalRelayBuilderNip42, LocalRelayBuilderNip42Mode, PolicyContext, QueryPolicy,
        QueryPolicyResult, WritePolicy, WritePolicyResult,
    };

    use super::*;

    #[derive(Debug)]
    struct WhitelistedAuthPolicy {
        allowed: PublicKey,
    }

    impl WritePolicy for WhitelistedAuthPolicy {
        fn admit_event<'a>(
            &'a self,
            _event: &'a Event,
            context: PolicyContext<'a>,
        ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
            let allowed = self.allowed;
            Box::pin(async move {
                match context.authenticated_public_key() {
                    Some(pubkey) if *pubkey == allowed => WritePolicyResult::Accept,
                    Some(_) => WritePolicyResult::reject(
                        MachineReadablePrefix::Restricted,
                        "not authorized",
                    ),
                    None => WritePolicyResult::reject(
                        MachineReadablePrefix::AuthRequired,
                        "authentication required",
                    ),
                }
            })
        }
    }

    impl QueryPolicy for WhitelistedAuthPolicy {
        fn admit_query<'a>(
            &'a self,
            _query: &'a mut Filter,
            context: PolicyContext<'a>,
        ) -> Pin<Box<dyn Future<Output = QueryPolicyResult> + Send + 'a>> {
            let allowed = self.allowed;
            Box::pin(async move {
                match context.authenticated_public_key() {
                    Some(pubkey) if *pubkey == allowed => QueryPolicyResult::Accept,
                    Some(_) => QueryPolicyResult::reject(
                        MachineReadablePrefix::Restricted,
                        "not authorized",
                    ),
                    None => QueryPolicyResult::reject(
                        MachineReadablePrefix::AuthRequired,
                        "authentication required",
                    ),
                }
            })
        }
    }

    #[derive(Debug)]
    struct CountingQueryPolicy {
        queries: Arc<AtomicUsize>,
    }

    impl QueryPolicy for CountingQueryPolicy {
        fn admit_query<'a>(
            &'a self,
            _query: &'a mut Filter,
            _context: PolicyContext<'a>,
        ) -> Pin<Box<dyn Future<Output = QueryPolicyResult> + Send + 'a>> {
            let queries = Arc::clone(&self.queries);
            Box::pin(async move {
                queries.fetch_add(1, Ordering::SeqCst);
                QueryPolicyResult::Accept
            })
        }
    }

    fn client_with_signer(signer: UniversalSigner) -> Client {
        ClientBuilder::default()
            .database(MemoryDatabase::unbounded())
            .authenticator(SignerAuthenticator::new(signer))
            .build()
    }

    #[gpui::test]
    async fn load_announcement_discovers_private_repo_via_global_notifications_and_blocks_leaks(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        let owner_keys = Keys::generate();
        let owner_signer = UniversalSigner::new(owner_keys.clone());
        let outsider_keys = Keys::generate();
        let outsider_signer = UniversalSigner::new(outsider_keys.clone());

        let public_queries = Arc::new(AtomicUsize::new(0));
        let (public_relay, public_url, private_relay, private_url) = runtime.block_on(async {
            let public_relay = LocalRelay::builder()
                .database(MemoryDatabase::unbounded())
                .query_policy(CountingQueryPolicy {
                    queries: Arc::clone(&public_queries),
                })
                .build();
            public_relay.run().await.expect("start public relay");
            let public_url = public_relay.url().await;

            let private_relay = LocalRelay::builder()
                .database(MemoryDatabase::unbounded())
                .nip42(LocalRelayBuilderNip42 {
                    mode: LocalRelayBuilderNip42Mode::ReadAndWrite,
                    ..Default::default()
                })
                .write_policy(WhitelistedAuthPolicy {
                    allowed: owner_keys.public_key(),
                })
                .query_policy(WhitelistedAuthPolicy {
                    allowed: owner_keys.public_key(),
                })
                .build();
            private_relay.run().await.expect("start private relay");
            let private_url = private_relay.url().await;

            let publisher = client_with_signer(owner_signer.clone());
            Backend::publish_builder_to_relays(
                &publisher,
                &owner_signer,
                EventBuilder::new(Kind::GitRepoAnnouncement)
                    .tag(["d", "vault"])
                    .tag(["name", "Vault"])
                    .tag(["relays", private_url.as_str()])
                    .tag(["private", "true"]),
                std::slice::from_ref(&private_url),
            )
            .await
            .expect("publish private announcement");

            (public_relay, public_url, private_relay, private_url)
        });

        let addr = RepoAddr::new(owner_keys.public_key(), "vault");

        // Authorized Backend subscribes via kind 10318 stored in DB and receives the private announcement
        // through Backend's global notification pump without manual event saving.
        let owner_client = client_with_signer(owner_signer.clone());
        let list_event = runtime.block_on(async {
            let event = PrivateGitRelayList::new(vec![private_url.clone()])
                .to_event(&owner_signer, None)
                .await
                .expect("encrypt kind 10318");
            owner_client
                .database()
                .save_event(&event)
                .await
                .expect("store kind 10318");
            event
        });
        assert!(list_event.tags.is_empty());

        let owner_backend = cx.new(|cx| {
            Backend::with_pump(
                owner_client,
                owner_signer.clone(),
                Some(owner_keys.public_key()),
                cx,
            )
        });

        let (found, _head) = owner_backend
            .read_with(cx, |backend, cx| {
                backend.load_announcement(addr.clone(), Vec::new(), cx)
            })
            .await
            .expect("load private announcement")
            .expect("announcement found");
        assert_eq!(found.id, "vault");
        assert!(found.private);

        // Unauthorized Backend fails private lookup via global notification pump and refuses public fallback.
        let queries_before = public_queries.load(Ordering::SeqCst);
        let outsider_client = client_with_signer(outsider_signer.clone());
        runtime.block_on(async {
            outsider_client
                .add_relay(&public_url)
                .and_connect()
                .await
                .expect("connect public relay");
        });
        let outsider_backend = cx.new(|cx| {
            Backend::with_pump(
                outsider_client,
                outsider_signer.clone(),
                Some(outsider_keys.public_key()),
                cx,
            )
        });

        let missing_addr = RepoAddr::new(owner_keys.public_key(), "never-leak-me");
        let result = outsider_backend
            .read_with(cx, |backend, cx| {
                backend.load_announcement(missing_addr, vec![private_url.clone()], cx)
            })
            .await;
        assert!(
            result.is_err(),
            "failed private relay subscription must return an error instead of falling back to public relays"
        );
        assert_eq!(
            public_queries.load(Ordering::SeqCst),
            queries_before,
            "public relay must receive 0 queries after failed private relay lookup"
        );

        drop((public_relay, private_relay, runtime));
    }
}
