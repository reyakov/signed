use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Duration;

use anyhow::{Error, anyhow, bail};
use gpui::{App, AppContext, Context, Entity, EventEmitter, Global, Subscription, Task};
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
use settings::{DEFAULT_BOOTSTRAP_RELAYS, DEFAULT_LOOKUP_RELAYS, RelaysSettings, SettingsStore};
use signed_core::{
    Announcement, Deletions, Filters, KIND_PRIVATE_GIT_RELAY_LIST, PrivateGitRelayList, RepoAddr,
    canonical_repository_url, git_http_authorization,
};
#[cfg(not(target_arch = "wasm32"))]
use signed_core::{AnnouncementOptions, PrivateRelayListError, RepoStatus};
#[cfg(target_arch = "wasm32")]
use signed_git::WebHttpAuthorizer;
use signed_git::{GitCache, GitHttpAuth};
#[cfg(not(target_arch = "wasm32"))]
use signed_git::{Nip34Metadata, Repo};
use signed_nostr::{SignedAuthUrlHandler, UniversalSigner, Update};
use web_time::Instant;

use crate::bootstrap::{
    default_bootstrap_relays, default_lookup_relays, ensure_bootstrap_relays,
    next_replaceable_timestamp, normalize_relay_list, parse_relay_urls, subscribe_bootstrap_only,
    subscribe_relays_eose, sync_bootstrap_only, user_grasp_list_event, user_private_git_relays,
    user_relay_list,
};
use crate::inbox::Inbox;
#[cfg(not(target_arch = "wasm32"))]
use crate::push::{NonFastForwardError, PushOutcome, grasp_base_url, grasp_clone_url};
use crate::repos::RepoListStore;
#[cfg(not(target_arch = "wasm32"))]
use crate::state::{GitPushMode, GitPushPolicy, GitRef, PushStep, PushStepStatus, SyncState};
use crate::{IoSpawn as _, credentials};

pub const USER_KEYRING: &str = "Signed Safe Storage";

/// The stored credential that marks a session kept through the browser extension.
#[cfg(target_arch = "wasm32")]
const EXTENSION_CREDENTIAL: &str = "extension";

const PUMP_DEBOUNCE: Duration = Duration::from_millis(200);
const MAX_SEEN_EVENT_IDS: usize = 65_536;
const NIP98_REUSE_WINDOW: Duration = Duration::from_secs(30);
const ANNOUNCEMENT_RELAY_TIMEOUT: Duration = Duration::from_secs(8);
const OUTBOX_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_OUTBOX_RELAYS: usize = 5;
const MAX_ANNOUNCEMENT_DISCOVERY_ROUNDS: usize = 3;

pub(crate) type AuthCache = Arc<Mutex<HashMap<(PublicKey, String), (Instant, String)>>>;
#[cfg(not(target_arch = "wasm32"))]
pub type LoadedAnnouncement = (Announcement, Option<String>);

#[cfg(not(target_arch = "wasm32"))]
/// One-shot pull request, patch, and status events loaded for a repository.
#[derive(Debug, Clone, Default)]
pub struct RepoActivity {
    pub pull_requests: Vec<Event>,
    pub patches: Vec<Event>,
    pub statuses: Vec<Event>,
}

#[cfg(not(target_arch = "wasm32"))]
struct TrackedSubscription {
    pending: HashSet<RelayUrl>,
    failed: usize,
    done: Option<futures::channel::oneshot::Sender<usize>>,
}

struct TrackedRelayQuery {
    relay: RelayUrl,
    latest: Option<Event>,
    done: Option<futures::channel::oneshot::Sender<Result<Option<Event>, String>>>,
}

#[derive(Clone, Default)]
struct SubscriptionTracker {
    #[cfg(not(target_arch = "wasm32"))]
    entries: Arc<Mutex<HashMap<SubscriptionId, TrackedSubscription>>>,
    relay_queries: Arc<Mutex<HashMap<SubscriptionId, TrackedRelayQuery>>>,
}

impl SubscriptionTracker {
    #[cfg(not(target_arch = "wasm32"))]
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

    fn register_relay_query(
        &self,
        id: SubscriptionId,
        relay: RelayUrl,
    ) -> futures::channel::oneshot::Receiver<Result<Option<Event>, String>> {
        let (sender, receiver) = futures::channel::oneshot::channel();
        let mut guard = self
            .relay_queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        guard.insert(
            id,
            TrackedRelayQuery {
                relay,
                latest: None,
                done: Some(sender),
            },
        );

        receiver
    }

    fn record_event(&self, id: &SubscriptionId, relay: &RelayUrl, event: &Event) {
        let mut guard = self
            .relay_queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        let Some(query) = guard.get_mut(id) else {
            return;
        };

        if &query.relay != relay {
            return;
        }

        if query
            .latest
            .as_ref()
            .is_none_or(|current| Backend::is_newer_event(event, current))
        {
            query.latest = Some(event.clone());
        }
    }

    fn finish_relay(&self, id: &SubscriptionId, relay: &RelayUrl, failed: bool) {
        self.finish_relay_closed(id, relay, failed, "subscription closed");
    }

    fn finish_relay_closed(
        &self,
        id: &SubscriptionId,
        relay: &RelayUrl,
        failed: bool,
        reason: &str,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let completed = {
                let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(entry) = guard.get_mut(id)
                    && entry.pending.remove(relay)
                {
                    if failed {
                        entry.failed += 1;
                    }
                    if entry.pending.is_empty() {
                        guard.remove(id)
                    } else {
                        None
                    }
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

        let completed_query = {
            let mut guard = self
                .relay_queries
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            match guard.get(id) {
                Some(query) if &query.relay == relay => guard.remove(id),
                _ => None,
            }
        };

        if let Some(mut query) = completed_query
            && let Some(done) = query.done.take()
        {
            let result = if failed {
                Err(reason.to_owned())
            } else {
                Ok(query.latest)
            };
            if done.send(result).is_err() {
                log::debug!("relay query waiter dropped before completion");
            }
        }
    }

    fn cancel_relay_query(&self, id: &SubscriptionId) {
        let mut guard = self
            .relay_queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.remove(id);
    }

    #[cfg(not(target_arch = "wasm32"))]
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
    RelaysChanged,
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

/// Outcome for one target relay during announcement reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnouncementRelayStatus {
    /// Relay already served the latest signed announcement event.
    UpToDate,
    /// Relay missed or held an older announcement and accepted the latest event.
    Republished,
    /// Relay could not be queried or rejected the latest event.
    Failed(String),
}

/// Reconciliation outcome for one relay listed in the announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncementRelayResult {
    pub relay: RelayUrl,
    pub status: AnnouncementRelayStatus,
}

/// Result of reconciling a repository's kind `30617` announcement across its relays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncementSyncOutcome {
    /// The latest non-deleted announcement found across local storage and queried relays.
    pub announcement: Announcement,
    /// Reconciliation status for each deduplicated relay in `announcement.relays`.
    pub relays: Vec<AnnouncementRelayResult>,
}

impl AnnouncementSyncOutcome {
    pub fn up_to_date_count(&self) -> usize {
        self.relays
            .iter()
            .filter(|entry| matches!(entry.status, AnnouncementRelayStatus::UpToDate))
            .count()
    }

    pub fn republished_count(&self) -> usize {
        self.relays
            .iter()
            .filter(|entry| matches!(entry.status, AnnouncementRelayStatus::Republished))
            .count()
    }

    pub fn failed_count(&self) -> usize {
        self.relays
            .iter()
            .filter(|entry| matches!(entry.status, AnnouncementRelayStatus::Failed(_)))
            .count()
    }

    pub fn failure_summary(&self) -> String {
        self.relays
            .iter()
            .filter_map(|entry| match &entry.status {
                AnnouncementRelayStatus::Failed(reason) => {
                    let reason = utils::flatten_whitespace(reason);
                    Some(format!("{}: {reason}", entry.relay))
                }
                AnnouncementRelayStatus::UpToDate | AnnouncementRelayStatus::Republished => None,
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    pub fn warning(&self) -> Option<String> {
        let failed = self.failed_count();
        let republished = self.republished_count();

        if failed == 0 {
            return None;
        }

        if republished > 0 {
            let outdated = republished + failed;
            Some(format!(
                "Re-published announcement to {republished} of {outdated} outdated relays: {}",
                self.failure_summary()
            ))
        } else {
            Some(format!(
                "Could not re-publish announcement to {failed} {}: {}",
                if failed == 1 { "relay" } else { "relays" },
                self.failure_summary()
            ))
        }
    }

    pub fn summary(&self) -> String {
        if self.relays.is_empty() {
            return "Repository lists no relays to sync".to_owned();
        }

        if let Some(warning) = self.warning() {
            return warning;
        }

        match self.republished_count() {
            0 => "All relays have the latest announcement".to_owned(),
            1 => "Re-published announcement to 1 relay".to_owned(),
            republished => format!("Re-published announcement to {republished} relays"),
        }
    }

    pub fn freshness(&self) -> AnnouncementFreshness {
        let event_id = self.announcement.event_id;
        let created_at = self.announcement.created_at;

        let relays = self
            .relays
            .iter()
            .map(|entry| {
                let status = match &entry.status {
                    AnnouncementRelayStatus::UpToDate | AnnouncementRelayStatus::Republished => {
                        AnnouncementFreshnessStatus::UpToDate {
                            event_id,
                            created_at,
                        }
                    }
                    AnnouncementRelayStatus::Failed(reason) => {
                        AnnouncementFreshnessStatus::Unreachable(reason.clone())
                    }
                };
                AnnouncementRelayFreshness {
                    relay: entry.relay.clone(),
                    status,
                }
            })
            .collect();

        AnnouncementFreshness {
            announcement: self.announcement.clone(),
            checked_at: Timestamp::now(),
            relays,
        }
    }
}

/// Announcement freshness for one grasp relay listed in the repository announcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnouncementFreshnessStatus {
    /// Relay already holds the latest signed announcement event.
    UpToDate {
        event_id: EventId,
        created_at: Timestamp,
    },
    /// Relay holds an older (or NIP-01 tie-break losing) announcement event.
    Stale {
        event_id: EventId,
        created_at: Timestamp,
    },
    /// Relay responded cleanly but has no non-deleted announcement for this repository.
    Missing,
    /// Relay could not be connected to or queried, or rejected a write during sync.
    Unreachable(String),
}

/// Per-relay freshness result inside [`AnnouncementFreshness`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncementRelayFreshness {
    pub relay: RelayUrl,
    pub status: AnnouncementFreshnessStatus,
}

/// Read-only per-grasp-server announcement freshness snapshot for a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnnouncementFreshness {
    /// The latest non-deleted announcement found across local storage and queried relays.
    pub announcement: Announcement,
    /// Timestamp when this check completed.
    pub checked_at: Timestamp,
    /// Freshness status for each deduplicated relay in `announcement.relays`.
    pub relays: Vec<AnnouncementRelayFreshness>,
}

impl AnnouncementFreshness {
    pub fn up_to_date_count(&self) -> usize {
        self.relays
            .iter()
            .filter(|entry| matches!(entry.status, AnnouncementFreshnessStatus::UpToDate { .. }))
            .count()
    }

    pub fn stale_count(&self) -> usize {
        self.relays
            .iter()
            .filter(|entry| matches!(entry.status, AnnouncementFreshnessStatus::Stale { .. }))
            .count()
    }

    pub fn missing_count(&self) -> usize {
        self.relays
            .iter()
            .filter(|entry| matches!(entry.status, AnnouncementFreshnessStatus::Missing))
            .count()
    }

    pub fn unreachable_count(&self) -> usize {
        self.relays
            .iter()
            .filter(|entry| matches!(entry.status, AnnouncementFreshnessStatus::Unreachable(_)))
            .count()
    }

    pub fn outdated_count(&self) -> usize {
        self.stale_count() + self.missing_count()
    }

    pub fn needs_sync(&self) -> bool {
        self.outdated_count() > 0
    }

    pub fn is_all_up_to_date(&self) -> bool {
        !self.relays.is_empty() && self.up_to_date_count() == self.relays.len()
    }

    pub fn summary(&self) -> String {
        if self.relays.is_empty() {
            return "Repository lists no grasp relays".to_owned();
        }

        if self.is_all_up_to_date() {
            return match self.relays.len() {
                1 => "1 grasp relay up to date".to_owned(),
                count => format!("All {count} grasp relays up to date"),
            };
        }

        let mut parts = Vec::new();
        let up_to_date = self.up_to_date_count();
        let stale = self.stale_count();
        let missing = self.missing_count();
        let unreachable = self.unreachable_count();

        if up_to_date > 0 {
            parts.push(format!("{up_to_date} up to date"));
        }
        if stale > 0 {
            parts.push(format!("{stale} stale"));
        }
        if missing > 0 {
            parts.push(format!("{missing} missing"));
        }
        if unreachable > 0 {
            parts.push(format!("{unreachable} unreachable"));
        }

        parts.join(", ")
    }
}

struct DiscoveredAnnouncement {
    event: Event,
    announcement: Announcement,
    target_relays: Vec<RelayUrl>,
    observed: HashMap<RelayUrl, Result<Option<Event>, String>>,
    ephemeral_relays: HashSet<RelayUrl>,
}

enum UpdateEvent {
    Profile(PublicKey),
    RelayList(PublicKey),
    Grasp(PublicKey),
    PrivateRelays(PublicKey),
    Repo(Update),
}

impl UpdateEvent {
    async fn next(
        notifications: &mut (impl futures::Stream<Item = ClientNotification> + Unpin),
        seen: &mut HashSet<EventId>,
        subscriptions: &SubscriptionTracker,
    ) -> Option<Self> {
        loop {
            match notifications.next().await {
                Some(ClientNotification::Message {
                    relay_url, message, ..
                }) => match *message {
                    RelayMessage::Event {
                        subscription_id,
                        event,
                    } => {
                        subscriptions.record_event(&subscription_id, &relay_url, &event);
                        let update = match event.kind {
                            Kind::Metadata => UpdateEvent::Profile(event.pubkey),
                            Kind::RelayList => UpdateEvent::RelayList(event.pubkey),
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
                    RelayMessage::EndOfStoredEvents {
                        subscription_id, ..
                    } => {
                        subscriptions.finish_relay(&subscription_id, &relay_url, false);
                    }
                    RelayMessage::Closed {
                        subscription_id,
                        message,
                    } => match MachineReadablePrefix::parse(&message) {
                        Some(MachineReadablePrefix::AuthRequired) => {}
                        prefix => {
                            subscriptions.finish_relay_closed(
                                &subscription_id,
                                &relay_url,
                                prefix.is_some(),
                                &message,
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
    relay_lists: HashSet<PublicKey>,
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
            Some(UpdateEvent::RelayList(author)) => {
                self.relay_lists.insert(author);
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
    bootstrap_relays: Vec<RelayUrl>,
    lookup_relays: Vec<RelayUrl>,
    relay_list: Vec<(RelayUrl, Option<RelayMetadata>)>,
    has_published_relay_list: bool,
    grasp_servers: Vec<RelayUrl>,
    has_published_grasp_list: bool,
    private_relays: Vec<RelayUrl>,
    private_relays_error: Option<String>,
    tracked_private_relays: Arc<RwLock<HashSet<RelayUrl>>>,
    http_auth_cache: AuthCache,
    subscriptions: SubscriptionTracker,
    #[cfg(not(target_arch = "wasm32"))]
    pushing_repos: HashSet<RepoAddr>,
    /// Bumped by every explicit identity action, results from an older session are dropped.
    session: u64,
    _settings_subscription: Option<Subscription>,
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
                let initial: Vec<RelayUrl> = this
                    .bootstrap_relays
                    .iter()
                    .chain(this.lookup_relays.iter())
                    .cloned()
                    .collect();
                this.reconcile_pool_relays(initial, cx);
                this.restore_session(cx);
            })
            .ok();
        });

        Self::with_pump(client, signer, None, cx)
    }

    pub(crate) fn with_pump(
        client: Client,
        signer: UniversalSigner,
        current_user: Option<PublicKey>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Subscribe to client notifications synchronously before returning so no early message is missed.
        let mut notifications = client.notifications();
        let subscriptions = SubscriptionTracker::default();
        let pump_subscriptions = subscriptions.clone();

        let pump: Task<Result<(), Error>> = cx.spawn(async move |this, cx| {
            let mut pending = PendingUpdates::default();
            let mut seen: HashSet<EventId> = HashSet::new();

            while pending
                .push(UpdateEvent::next(&mut notifications, &mut seen, &pump_subscriptions).await)
            {
                let deadline = Instant::now() + PUMP_DEBOUNCE;

                loop {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }

                    let timer = cx.background_executor().timer(deadline - now);
                    futures::pin_mut!(timer);

                    let next =
                        UpdateEvent::next(&mut notifications, &mut seen, &pump_subscriptions);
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
                let relay_lists: Vec<PublicKey> = pending.relay_lists.drain().collect();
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

                    for author in relay_lists {
                        if this.current_user == Some(author) {
                            this.reload_relay_list(author, cx);
                        }
                    }

                    for author in grasps {
                        if this.current_user == Some(author) {
                            this.reload_grasp_servers(author, cx);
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

        let (bootstrap_relays, lookup_relays, settings_subscription) =
            if let Some(store) = SettingsStore::try_global(cx) {
                let relays = &store.read(cx).settings().relays;
                let bootstrap = parse_relay_urls(&relays.bootstrap(), &DEFAULT_BOOTSTRAP_RELAYS);
                let lookup = parse_relay_urls(&relays.lookup(), &DEFAULT_LOOKUP_RELAYS);
                let subscription = cx.observe(&store, |this, store, cx| {
                    let relays = store.read(cx).settings().relays.clone();
                    this.apply_relay_settings(&relays, cx);
                });
                (bootstrap, lookup, Some(subscription))
            } else {
                (default_bootstrap_relays(), default_lookup_relays(), None)
            };

        Self {
            client,
            signer,
            current_user,
            inbox: cx.new(|_| Inbox::default()),
            passphrase_required: false,
            session_restored: current_user.is_some(),
            bootstrap_relays,
            lookup_relays,
            relay_list: Vec::new(),
            has_published_relay_list: false,
            grasp_servers: Vec::new(),
            has_published_grasp_list: false,
            private_relays: Vec::new(),
            private_relays_error: None,
            tracked_private_relays: Arc::default(),
            http_auth_cache: Arc::default(),
            subscriptions,
            #[cfg(not(target_arch = "wasm32"))]
            pushing_repos: HashSet::new(),
            session: 0,
            _settings_subscription: settings_subscription,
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
                    this.clear_user_relay_lists(cx);
                }

                this.signer.swap_inner(keys);
                this.current_user = Some(public_key);
                this.bootstrap_user(public_key, cx);

                let relays = normalize_relay_list([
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
                ]);

                let metadata = Metadata::new()
                    .name(&name)
                    .display_name(&name)
                    .into_event_builder();

                let grasp_servers: Vec<RelayUrl> = ["wss://gitnostr.com", "wss://relay.ngit.dev"]
                    .into_iter()
                    .map(|url| RelayUrl::parse(url).expect("valid relay URL"))
                    .collect();

                this.relay_list = relays.clone();
                this.has_published_relay_list = true;
                this.grasp_servers = grasp_servers.clone();
                this.has_published_grasp_list = true;

                let affected: Vec<RelayUrl> = relays
                    .iter()
                    .map(|(url, _)| url.clone())
                    .chain(grasp_servers.iter().cloned())
                    .collect();
                this.reconcile_pool_relays(affected, cx);

                cx.emit(BackendEvent::SignerChanged);
                cx.emit(BackendEvent::RelaysChanged);
                cx.notify();

                let excluded_private = this.excluded_private_relays();
                let bootstrap = this.bootstrap_relays.clone();
                let lookup = this.lookup_relays.clone();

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
                    let bootstrap = bootstrap.clone();
                    let lookup = lookup.clone();
                    cx.spawn_io(async move {
                        Backend::publish_builder_public_with_fallback(
                            &client,
                            &signer,
                            builder,
                            &excluded_private,
                            &bootstrap,
                            &lookup,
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
            maintainers: options.normalized_maintainers(),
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
        let subscriptions = self.subscriptions.clone();
        let signer = self.signer.clone();
        let auth_cache = Arc::clone(&self.http_auth_cache);
        let excluded_private = self.excluded_private_relays();
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

        cx.spawn(async move |this, cx| {
            let mut announcement = announcement;
            let mut excluded_private = excluded_private;

            let _guard = cx.on_drop(&this, {
                let addr = addr.clone();
                move |backend, _cx| {
                    backend.pushing_repos.remove(&addr);
                }
            });

            let mut on_step = Self::push_progress(this.clone(), addr.clone());
            on_step(PushStepStatus::Running(PushStep::SyncAnnouncement), cx)?;

            let sync_result = cx
                .spawn_io({
                    let client = client.clone();
                    let subscriptions = subscriptions.clone();
                    let addr = addr.clone();
                    let hint_relays = announcement.relays.clone();
                    let is_private = announcement.private;
                    let excluded_private = excluded_private.clone();
                    let bootstrap = bootstrap.clone();
                    let lookup = lookup.clone();
                    async move {
                        Self::reconcile_announcement_on_client(
                            &client,
                            &subscriptions,
                            &addr,
                            &hint_relays,
                            is_private,
                            &excluded_private,
                            &bootstrap,
                            &lookup,
                        )
                        .await
                    }
                })
                .await;

            let announcement_sync = match sync_result {
                Ok(sync_outcome) => {
                    announcement = sync_outcome.announcement.clone();
                    if announcement.private {
                        this.update(cx, |backend, _| {
                            backend.track_private_relays(&announcement.relays);
                        })?;
                        excluded_private =
                            this.read_with(cx, |backend, _| backend.excluded_private_relays())?;
                    }

                    if !announcement.can_push(&user) {
                        bail!("Only the repository owner or a maintainer can push to it");
                    }

                    if let Some(warning) = sync_outcome.warning() {
                        on_step(
                            PushStepStatus::Failed(PushStep::SyncAnnouncement, warning),
                            cx,
                        )?;
                    } else {
                        on_step(PushStepStatus::Done(PushStep::SyncAnnouncement), cx)?;
                    }

                    Some(sync_outcome)
                }
                Err(error) => {
                    let reason = format!("{error:#}");
                    log::warn!("failed to reconcile repository announcement before push: {reason}");
                    on_step(
                        PushStepStatus::Failed(PushStep::SyncAnnouncement, reason),
                        cx,
                    )?;
                    None
                }
            };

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

            let mut outcome = if state.refs.is_empty() {
                PushOutcome::default()
            } else {
                // Grasp servers authorize a push by the state event they hold in purgatory.
                let builder = state.state_event(&announcement.id);
                let event = builder.finalize_async(&signer).await?;

                state
                    .push_to_grasps(
                        &client,
                        event,
                        &announcement,
                        auth.as_ref(),
                        &excluded_private,
                        cx,
                        &mut on_step,
                    )
                    .await?
            };

            if !state.refs.is_empty() && outcome.accepted() == 0 {
                bail!(
                    "could not push the repository to any grasp server: {}",
                    outcome.failure_summary()
                );
            }

            outcome.announcement_sync = announcement_sync;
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
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();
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
                    &bootstrap,
                    &lookup,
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

            sync_bootstrap_only(
                &client,
                &bootstrap,
                &lookup,
                addr.announcement_filter(),
                SyncOptions::default(),
            )
            .await?;
            Self::stored_announcement(&client, &addr).await
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Fetches a repository's pull requests, patches, and statuses once from its relays and LMDB.
    pub fn load_repo_activity(
        &self,
        announcement: Announcement,
        cx: &App,
    ) -> Task<Result<RepoActivity, Error>> {
        let client = self.client.clone();
        let subscriptions = self.subscriptions.clone();
        let bootstrap = self.bootstrap_relays.clone();
        let executor = cx.background_executor().clone();

        cx.spawn_io(async move {
            let addr = announcement.addr();
            let mut filters = vec![addr.activity_filter()];
            filters.extend(addr.deletion_filters());

            let mut target_relays = Self::dedup_relays(&announcement.relays, None);
            if !announcement.private {
                for relay in &bootstrap {
                    if !target_relays.contains(relay) {
                        target_relays.push(relay.clone());
                    }
                }
            }

            if !target_relays.is_empty() {
                Self::subscribe_relays_and_wait(
                    &client,
                    &subscriptions,
                    &target_relays,
                    filters,
                    executor.timer(Duration::from_secs(10)),
                )
                .await;
            }

            let db = client.database();
            let activity = db.query(addr.activity_filter()).await?;
            let deletion_events = db.query(Filters::deletions()).await?;
            let deletions = Deletions::from_events(deletion_events);

            let mut pull_requests = Vec::new();
            let mut patches = Vec::new();
            let mut statuses = Vec::new();

            for event in activity {
                if deletions.is_deleted(&event) {
                    continue;
                }

                match event.kind {
                    Kind::GitPullRequest | Kind::GitPullRequestUpdate => {
                        pull_requests.push(event);
                    }
                    Kind::GitPatch => patches.push(event),
                    kind if RepoStatus::from_kind(kind).is_some() => statuses.push(event),
                    _ => {}
                }
            }

            let mut seen_statuses: HashSet<EventId> =
                statuses.iter().map(|event| event.id).collect();
            let pr_ids: Vec<EventId> = pull_requests.iter().map(|event| event.id).collect();
            if !pr_ids.is_empty() {
                for event in db.query(Filters::statuses_for(pr_ids)).await? {
                    if !deletions.is_deleted(&event) && seen_statuses.insert(event.id) {
                        statuses.push(event);
                    }
                }
            }

            utils::sort_newest_first(&mut pull_requests);
            utils::sort_newest_first(&mut patches);

            Ok(RepoActivity {
                pull_requests,
                patches,
                statuses,
            })
        })
    }

    fn is_newer_event(candidate: &Event, current: &Event) -> bool {
        match candidate.created_at.cmp(&current.created_at) {
            Ordering::Greater => true,
            Ordering::Equal => candidate.id < current.id,
            Ordering::Less => false,
        }
    }

    fn dedup_relays(relays: &[RelayUrl], exclude: Option<&HashSet<RelayUrl>>) -> Vec<RelayUrl> {
        let mut seen = HashSet::with_capacity(relays.len());
        let mut result = Vec::with_capacity(relays.len());
        for relay in relays {
            if exclude.is_some_and(|excluded| excluded.contains(relay)) {
                continue;
            }
            if seen.insert(relay.clone()) {
                result.push(relay.clone());
            }
        }
        result
    }

    async fn cleanup_ephemeral_relays(
        client: &Client,
        ephemeral: &HashSet<RelayUrl>,
        keep: &HashSet<RelayUrl>,
    ) {
        for relay in ephemeral {
            if keep.contains(relay) {
                continue;
            }

            if let Err(error) = client.remove_relay(relay).await {
                log::debug!("failed to remove ephemeral discovery relay {relay}: {error}");
            }
        }
    }

    async fn query_relay_latest_event(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        url: &RelayUrl,
        filter: Filter,
        read_only: bool,
        timeout: Duration,
    ) -> (bool, Result<Option<Event>, String>) {
        let (added, relay) = if read_only {
            match client.relay(url).await {
                Ok(Some(relay)) if relay.capabilities().can_read() => (false, relay),
                _ => {
                    let added = match client
                        .add_relay(url)
                        .capabilities(RelayCapabilities::READ)
                        .await
                    {
                        Ok(added) => added,
                        Err(error) => return (false, Err(error.to_string())),
                    };
                    match client.relay(url).await {
                        Ok(Some(relay)) => (added, relay),
                        Ok(None) => {
                            return (added, Err("relay was not added to the pool".to_owned()));
                        }
                        Err(error) => return (added, Err(error.to_string())),
                    }
                }
            }
        } else {
            let added = match client.add_relay(url).await {
                Ok(added) => added,
                Err(error) => return (false, Err(error.to_string())),
            };
            match client.relay(url).await {
                Ok(Some(relay)) => (added, relay),
                Ok(None) => return (added, Err("relay was not added to the pool".to_owned())),
                Err(error) => return (added, Err(error.to_string())),
            }
        };

        if let Err(error) = relay.try_connect().timeout(timeout).await {
            return (added, Err(error.to_string()));
        }

        let sub_id = SubscriptionId::generate();
        let done = subscriptions.register_relay_query(sub_id.clone(), url.clone());
        let opts = SubscribeAutoCloseOptions::default()
            .exit_policy(ReqExitPolicy::ExitOnEOSE)
            .timeout(Some(timeout));

        if let Err(error) = relay
            .subscribe(filter)
            .with_id(sub_id.clone())
            .close_on(opts)
            .await
        {
            subscriptions.cancel_relay_query(&sub_id);
            return (added, Err(error.to_string()));
        }

        let outcome = match done.await {
            Ok(result) => result,
            Err(_) => Err("subscription waiter closed".to_owned()),
        };

        (added, outcome)
    }

    async fn run_with_client_notifications<F, T>(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        future: F,
    ) -> T
    where
        F: Future<Output = T>,
    {
        let mut notifications = client.notifications();
        let mut seen = HashSet::new();

        let pump = async {
            while UpdateEvent::next(&mut notifications, &mut seen, subscriptions)
                .await
                .is_some()
            {}
        };

        futures::pin_mut!(future);
        futures::pin_mut!(pump);

        match futures::future::select(future, pump).await {
            futures::future::Either::Left((result, _)) => result,
            futures::future::Either::Right(((), remaining)) => remaining.await,
        }
    }

    async fn owner_outbox_relays(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        owner: PublicKey,
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Vec<RelayUrl> {
        let filter = Filter::new().kind(Kind::RelayList).author(owner);
        let mut latest: Option<Event> = match client.database().query(filter.clone()).await {
            Ok(events) => events.into_iter().fold(None, |best, event| match best {
                Some(current) if !Self::is_newer_event(&event, &current) => Some(current),
                _ => Some(event),
            }),
            Err(error) => {
                log::warn!("failed to query local NIP-65 relay list for {owner}: {error}");
                None
            }
        };

        if latest.is_none() {
            let mut seen = HashSet::new();
            let sources: Vec<RelayUrl> = lookup
                .iter()
                .chain(bootstrap.iter())
                .filter(|relay| !excluded_private.contains(*relay) && seen.insert((*relay).clone()))
                .cloned()
                .collect();

            let query_filter = filter.limit(1);
            let results = futures::future::join_all(sources.iter().map(|url| {
                let query_filter = query_filter.clone();
                async move {
                    let (added, result) = Self::query_relay_latest_event(
                        client,
                        subscriptions,
                        url,
                        query_filter,
                        true,
                        OUTBOX_DISCOVERY_TIMEOUT,
                    )
                    .await;
                    (url.clone(), added, result)
                }
            }))
            .await;

            let mut ephemeral = HashSet::new();
            for (url, added, result) in results {
                if added {
                    ephemeral.insert(url);
                }

                if let Ok(Some(event)) = result
                    && latest
                        .as_ref()
                        .is_none_or(|current| Self::is_newer_event(&event, current))
                {
                    latest = Some(event);
                }
            }

            Self::cleanup_ephemeral_relays(client, &ephemeral, &HashSet::new()).await;
        }

        let Some(event) = latest else {
            return Vec::new();
        };

        let mut seen = HashSet::new();
        let mut outbox = Vec::new();
        for (relay, metadata) in nostr::nips::nip65::extract_relay_list(&event) {
            if metadata.is_some_and(|meta| meta != RelayMetadata::Write) {
                continue;
            }
            if excluded_private.contains(&relay) {
                continue;
            }
            if seen.insert(relay.clone()) {
                outbox.push(relay);
                if outbox.len() >= MAX_OUTBOX_RELAYS {
                    break;
                }
            }
        }
        outbox
    }

    async fn stored_announcement_event_with_privacy(
        client: &Client,
        addr: &RepoAddr,
        deletions: &Deletions,
    ) -> Result<Option<(Event, Announcement)>, Error> {
        let db = client.database();
        let events = db
            .query(
                Filter::new()
                    .kind(Kind::GitRepoAnnouncement)
                    .identifier(addr.identifier()),
            )
            .await?;

        let mut by_repo: HashMap<RepoAddr, (Event, Announcement)> = HashMap::new();
        for event in events {
            if deletions.is_deleted(&event) {
                continue;
            }

            let Ok(announcement) = Announcement::from_event(&event) else {
                continue;
            };
            let entry_addr = announcement.addr();

            match by_repo.get(&entry_addr) {
                Some((existing, _)) if !Self::is_newer_event(&event, existing) => {}
                _ => {
                    by_repo.insert(entry_addr, (event, announcement));
                }
            }
        }

        let mut announcements: Vec<Announcement> = by_repo
            .values()
            .map(|(_, announcement)| announcement.clone())
            .collect();
        Announcement::apply_recursive_privacy(&mut announcements);

        let Some(announcement) = announcements
            .into_iter()
            .find(|announcement| announcement.addr() == *addr)
        else {
            return Ok(None);
        };

        Ok(by_repo.remove(addr).map(|(event, _)| (event, announcement)))
    }

    async fn stored_announcement_with_privacy(
        client: &Client,
        addr: &RepoAddr,
        deletions: &Deletions,
    ) -> Result<Option<Announcement>, Error> {
        Ok(
            Self::stored_announcement_event_with_privacy(client, addr, deletions)
                .await?
                .map(|(_, announcement)| announcement),
        )
    }

    async fn announcement_is_effectively_private(
        client: &Client,
        candidate: &Announcement,
        deletions: &Deletions,
    ) -> Result<bool, Error> {
        if candidate.private {
            return Ok(true);
        }

        let events = client
            .database()
            .query(
                Filter::new()
                    .kind(Kind::GitRepoAnnouncement)
                    .identifier(&candidate.id),
            )
            .await?;

        let mut by_repo: HashMap<RepoAddr, (Event, Announcement)> = HashMap::new();
        for event in events {
            if deletions.is_deleted(&event) {
                continue;
            }
            let Ok(announcement) = Announcement::from_event(&event) else {
                continue;
            };
            let entry_addr = announcement.addr();
            match by_repo.get(&entry_addr) {
                Some((existing, _)) if !Self::is_newer_event(&event, existing) => {}
                _ => {
                    by_repo.insert(entry_addr, (event, announcement));
                }
            }
        }

        let mut announcements: Vec<Announcement> = by_repo
            .into_values()
            .map(|(_, announcement)| announcement)
            .collect();

        if let Some(existing) = announcements
            .iter_mut()
            .find(|announcement| announcement.addr() == candidate.addr())
        {
            *existing = candidate.clone();
        } else {
            announcements.push(candidate.clone());
        }

        Ok(candidate.is_effectively_private(&announcements))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "discovery sources and privacy context"
    )]
    async fn discover_announcement_with_sources(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        addr: &RepoAddr,
        hint_relays: &[RelayUrl],
        discovery_relays: &[RelayUrl],
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
        read_only_targets: bool,
    ) -> Result<DiscoveredAnnouncement, Error> {
        let deletions =
            Deletions::from_events(client.database().query(Filters::deletions()).await?);

        let (local_latest, local_announcement) =
            match Self::stored_announcement_event_with_privacy(client, addr, &deletions).await? {
                Some((event, announcement)) => (Some(event), Some(announcement)),
                None => (None, None),
            };

        let mut effective_private = known_private
            || local_announcement
                .as_ref()
                .is_some_and(|announcement| announcement.private);

        let mut observed: HashMap<RelayUrl, Result<Option<Event>, String>> = HashMap::new();
        let mut ephemeral_relays: HashSet<RelayUrl> = HashSet::new();

        let mut seen_pass1 = HashSet::new();
        let mut query_relays: Vec<(RelayUrl, bool)> = Vec::new();

        for relay in hint_relays.iter().chain(
            local_announcement
                .iter()
                .flat_map(|item| item.relays.iter()),
        ) {
            if !effective_private && excluded_private.contains(relay) {
                continue;
            }

            if seen_pass1.insert(relay.clone()) {
                query_relays.push((relay.clone(), read_only_targets));
            }
        }

        if !effective_private {
            for relay in discovery_relays {
                if excluded_private.contains(relay) {
                    continue;
                }
                if seen_pass1.insert(relay.clone()) {
                    query_relays.push((relay.clone(), true));
                }
            }
        }

        let probe_client =
            (read_only_targets && !effective_private).then(|| ClientBuilder::default().build());
        let probe_subscriptions = SubscriptionTracker::default();
        let (query_client, query_subscriptions) = match &probe_client {
            Some(probe) => (probe, &probe_subscriptions),
            None => (client, subscriptions),
        };

        let filter = addr.announcement_filter();
        let pass1_fut = futures::future::join_all(query_relays.iter().map(|(url, read_only)| {
            let filter = filter.clone();
            let read_only = *read_only;
            async move {
                let (added, result) = Self::query_relay_latest_event(
                    query_client,
                    query_subscriptions,
                    url,
                    filter,
                    read_only,
                    ANNOUNCEMENT_RELAY_TIMEOUT,
                )
                .await;
                (url.clone(), read_only, added, result)
            }
        }));

        let pass1 = if let Some(probe) = &probe_client {
            Self::run_with_client_notifications(probe, &probe_subscriptions, pass1_fut).await
        } else {
            pass1_fut.await
        };

        let mut latest_event = local_latest;
        for (url, read_only, added, result) in pass1 {
            if read_only && added {
                ephemeral_relays.insert(url.clone());
            }
            let normalized = result.map(|maybe_event| {
                maybe_event.filter(|event| {
                    !deletions.is_deleted(event) && Announcement::from_event(event).is_ok()
                })
            });
            if let Ok(Some(event)) = &normalized
                && latest_event
                    .as_ref()
                    .is_none_or(|current| Self::is_newer_event(event, current))
            {
                latest_event = Some(event.clone());
            }
            observed.insert(url, normalized);
        }

        for _ in 1..MAX_ANNOUNCEMENT_DISCOVERY_ROUNDS {
            let Some(event) = &latest_event else {
                break;
            };

            let Ok(candidate) = Announcement::from_event(event) else {
                break;
            };

            if !effective_private {
                match Self::announcement_is_effectively_private(client, &candidate, &deletions)
                    .await
                {
                    Ok(true) => effective_private = true,
                    Ok(false) => {}
                    Err(error) => {
                        Self::cleanup_ephemeral_relays(client, &ephemeral_relays, &HashSet::new())
                            .await;
                        return Err(error);
                    }
                }
            }

            let targets = Self::dedup_relays(
                &candidate.relays,
                (!effective_private).then_some(excluded_private),
            );

            let missing: Vec<RelayUrl> = targets
                .into_iter()
                .filter(|relay| !observed.contains_key(relay))
                .collect();

            if missing.is_empty() {
                break;
            }

            let round_fut = futures::future::join_all(missing.iter().map(|url| {
                let filter = filter.clone();
                async move {
                    let (added, result) = Self::query_relay_latest_event(
                        query_client,
                        query_subscriptions,
                        url,
                        filter,
                        read_only_targets,
                        ANNOUNCEMENT_RELAY_TIMEOUT,
                    )
                    .await;
                    (url.clone(), added, result)
                }
            }));

            let round_results = if let Some(probe) = &probe_client {
                Self::run_with_client_notifications(probe, &probe_subscriptions, round_fut).await
            } else {
                round_fut.await
            };

            for (url, added, result) in round_results {
                if read_only_targets && added {
                    ephemeral_relays.insert(url.clone());
                }
                let normalized = result.map(|maybe_event| {
                    maybe_event.filter(|event| {
                        !deletions.is_deleted(event) && Announcement::from_event(event).is_ok()
                    })
                });

                if let Ok(Some(event)) = &normalized
                    && latest_event
                        .as_ref()
                        .is_none_or(|current| Self::is_newer_event(event, current))
                {
                    latest_event = Some(event.clone());
                }

                observed.insert(url, normalized);
            }
        }

        if let Some(probe) = &probe_client {
            probe.shutdown().await;
            ephemeral_relays.clear();
        }

        let Some(latest_event) = latest_event else {
            Self::cleanup_ephemeral_relays(client, &ephemeral_relays, &HashSet::new()).await;
            bail!("no announcement of {addr} was found");
        };

        let mut latest_announcement = match Announcement::from_event(&latest_event) {
            Ok(announcement) => announcement,
            Err(error) => {
                Self::cleanup_ephemeral_relays(client, &ephemeral_relays, &HashSet::new()).await;
                return Err(error.into());
            }
        };

        if !effective_private {
            match Self::announcement_is_effectively_private(
                client,
                &latest_announcement,
                &deletions,
            )
            .await
            {
                Ok(true) => effective_private = true,
                Ok(false) => {}
                Err(error) => {
                    Self::cleanup_ephemeral_relays(client, &ephemeral_relays, &HashSet::new())
                        .await;
                    return Err(error);
                }
            }
        }

        if effective_private {
            latest_announcement.private = true;
        }

        let target_relays = Self::dedup_relays(
            &latest_announcement.relays,
            (!latest_announcement.private).then_some(excluded_private),
        );

        Ok(DiscoveredAnnouncement {
            event: latest_event,
            announcement: latest_announcement,
            target_relays,
            observed,
            ephemeral_relays,
        })
    }

    async fn resolve_announcement_discovery_relays(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        addr: &RepoAddr,
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Result<(bool, Vec<RelayUrl>), Error> {
        let deletions =
            Deletions::from_events(client.database().query(Filters::deletions()).await?);
        let local_private = Self::stored_announcement_event_with_privacy(client, addr, &deletions)
            .await?
            .is_some_and(|(_, announcement)| announcement.private);
        let effective_private = known_private || local_private;

        if effective_private {
            return Ok((true, Vec::new()));
        }

        if let Err(error) = ensure_bootstrap_relays(client, bootstrap, lookup).await {
            log::warn!("failed to ensure bootstrap relays for announcement discovery: {error}");
        }

        let mut seen = HashSet::new();
        let mut discovery_relays: Vec<RelayUrl> = bootstrap
            .iter()
            .filter(|relay| !excluded_private.contains(*relay) && seen.insert((*relay).clone()))
            .cloned()
            .collect();

        for relay in Self::owner_outbox_relays(
            client,
            subscriptions,
            addr.public_key(),
            excluded_private,
            bootstrap,
            lookup,
        )
        .await
        {
            if seen.insert(relay.clone()) {
                discovery_relays.push(relay);
            }
        }

        Ok((false, discovery_relays))
    }

    pub async fn inspect_announcement_freshness_with_sources(
        client: &Client,
        addr: &RepoAddr,
        hint_relays: &[RelayUrl],
        discovery_relays: &[RelayUrl],
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<AnnouncementFreshness, Error> {
        let subscriptions = SubscriptionTracker::default();
        Self::run_with_client_notifications(
            client,
            &subscriptions,
            Self::inspect_announcement_freshness_with_tracker(
                client,
                &subscriptions,
                addr,
                hint_relays,
                discovery_relays,
                known_private,
                excluded_private,
            ),
        )
        .await
    }

    async fn inspect_announcement_freshness_with_tracker(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        addr: &RepoAddr,
        hint_relays: &[RelayUrl],
        discovery_relays: &[RelayUrl],
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<AnnouncementFreshness, Error> {
        let discovered = Self::discover_announcement_with_sources(
            client,
            subscriptions,
            addr,
            hint_relays,
            discovery_relays,
            known_private,
            excluded_private,
            true,
        )
        .await?;

        let relays = discovered
            .target_relays
            .iter()
            .map(|relay| {
                let status = match discovered.observed.get(relay) {
                    Some(Ok(Some(event))) if event.id == discovered.event.id => {
                        AnnouncementFreshnessStatus::UpToDate {
                            event_id: event.id,
                            created_at: event.created_at,
                        }
                    }
                    Some(Ok(Some(event))) => AnnouncementFreshnessStatus::Stale {
                        event_id: event.id,
                        created_at: event.created_at,
                    },
                    Some(Ok(None)) => AnnouncementFreshnessStatus::Missing,
                    Some(Err(reason)) => AnnouncementFreshnessStatus::Unreachable(reason.clone()),
                    None => {
                        AnnouncementFreshnessStatus::Unreachable("relay was not queried".to_owned())
                    }
                };
                AnnouncementRelayFreshness {
                    relay: relay.clone(),
                    status,
                }
            })
            .collect();

        Self::cleanup_ephemeral_relays(client, &discovered.ephemeral_relays, &HashSet::new()).await;

        Ok(AnnouncementFreshness {
            announcement: discovered.announcement,
            checked_at: Timestamp::now(),
            relays,
        })
    }

    #[expect(clippy::too_many_arguments, reason = "announcement inspection inputs")]
    async fn inspect_announcement_freshness_on_client(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        addr: &RepoAddr,
        hint_relays: &[RelayUrl],
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Result<AnnouncementFreshness, Error> {
        let (effective_private, discovery_relays) = Self::resolve_announcement_discovery_relays(
            client,
            subscriptions,
            addr,
            known_private,
            excluded_private,
            bootstrap,
            lookup,
        )
        .await?;

        Self::inspect_announcement_freshness_with_tracker(
            client,
            subscriptions,
            addr,
            hint_relays,
            &discovery_relays,
            effective_private,
            excluded_private,
        )
        .await
    }

    /// Inspects per-grasp-server announcement freshness and tracks any newly discovered private relays.
    pub fn inspect_announcement_freshness(
        &mut self,
        addr: RepoAddr,
        hint_relays: Vec<RelayUrl>,
        known_private: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<AnnouncementFreshness, Error>> {
        if known_private {
            self.track_private_relays(&hint_relays);
        }

        let client = self.client.clone();
        let subscriptions = self.subscriptions.clone();
        let excluded_private = self.excluded_private_relays();
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

        cx.spawn(async move |this, cx| {
            let freshness = cx
                .spawn_io(async move {
                    Self::inspect_announcement_freshness_on_client(
                        &client,
                        &subscriptions,
                        &addr,
                        &hint_relays,
                        known_private,
                        &excluded_private,
                        &bootstrap,
                        &lookup,
                    )
                    .await
                })
                .await?;

            if freshness.announcement.private
                && let Err(error) = this.update(cx, |backend, _| {
                    backend.track_private_relays(&freshness.announcement.relays);
                })
            {
                log::debug!("backend dropped before tracking discovered private relays: {error}");
            }

            Ok(freshness)
        })
    }

    /// Reconciles `addr`'s kind `30617` announcement across `hint_relays` and `discovery_relays`,
    /// re-publishing the newest signed event verbatim to lagging relays listed in that announcement.
    pub async fn reconcile_announcement_with_sources(
        client: &Client,
        addr: &RepoAddr,
        hint_relays: &[RelayUrl],
        discovery_relays: &[RelayUrl],
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<AnnouncementSyncOutcome, Error> {
        let subscriptions = SubscriptionTracker::default();
        Self::run_with_client_notifications(
            client,
            &subscriptions,
            Self::reconcile_announcement_with_tracker(
                client,
                &subscriptions,
                addr,
                hint_relays,
                discovery_relays,
                known_private,
                excluded_private,
            ),
        )
        .await
    }

    async fn reconcile_announcement_with_tracker(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        addr: &RepoAddr,
        hint_relays: &[RelayUrl],
        discovery_relays: &[RelayUrl],
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<AnnouncementSyncOutcome, Error> {
        let mut discovered = Self::discover_announcement_with_sources(
            client,
            subscriptions,
            addr,
            hint_relays,
            discovery_relays,
            known_private,
            excluded_private,
            false,
        )
        .await?;

        let target_set: HashSet<RelayUrl> = discovered.target_relays.iter().cloned().collect();

        let stale_relays: Vec<RelayUrl> = discovered
            .target_relays
            .iter()
            .filter(|relay| match discovered.observed.get(*relay) {
                Some(Err(_)) => false,
                Some(Ok(Some(event))) if event.id == discovered.event.id => false,
                _ => true,
            })
            .cloned()
            .collect();

        let send_result = if stale_relays.is_empty() {
            None
        } else {
            for relay in &stale_relays {
                discovered.ephemeral_relays.remove(relay);
                if let Err(error) = client.add_relay(relay).and_connect().await {
                    log::warn!(
                        "failed to prepare relay {relay} for announcement republish: {error}"
                    );
                }
            }
            Some(
                client
                    .send_event(&discovered.event)
                    .to(stale_relays.iter().cloned())
                    .await,
            )
        };

        let relays = discovered
            .target_relays
            .iter()
            .map(|relay| {
                let status =
                    match discovered.observed.get(relay) {
                        Some(Ok(Some(event))) if event.id == discovered.event.id => {
                            AnnouncementRelayStatus::UpToDate
                        }
                        Some(Err(reason)) => AnnouncementRelayStatus::Failed(reason.clone()),
                        _ => match &send_result {
                            Some(Ok(output)) if output.success.contains_key(relay) => {
                                AnnouncementRelayStatus::Republished
                            }
                            Some(Ok(output)) => AnnouncementRelayStatus::Failed(
                                output.failed.get(relay).cloned().unwrap_or_else(|| {
                                    "relay did not confirm the event".to_owned()
                                }),
                            ),
                            Some(Err(error)) => AnnouncementRelayStatus::Failed(error.to_string()),
                            None => AnnouncementRelayStatus::Failed(
                                "relay did not confirm the event".to_owned(),
                            ),
                        },
                    };
                AnnouncementRelayResult {
                    relay: relay.clone(),
                    status,
                }
            })
            .collect();

        Self::cleanup_ephemeral_relays(client, &discovered.ephemeral_relays, &target_set).await;

        Ok(AnnouncementSyncOutcome {
            announcement: discovered.announcement,
            relays,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "announcement reconciliation inputs"
    )]
    async fn reconcile_announcement_on_client(
        client: &Client,
        subscriptions: &SubscriptionTracker,
        addr: &RepoAddr,
        hint_relays: &[RelayUrl],
        known_private: bool,
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Result<AnnouncementSyncOutcome, Error> {
        let (effective_private, discovery_relays) = Self::resolve_announcement_discovery_relays(
            client,
            subscriptions,
            addr,
            known_private,
            excluded_private,
            bootstrap,
            lookup,
        )
        .await?;

        Self::reconcile_announcement_with_tracker(
            client,
            subscriptions,
            addr,
            hint_relays,
            &discovery_relays,
            effective_private,
            excluded_private,
        )
        .await
    }

    /// Reconciles `addr`'s announcement across its relays and tracks any newly discovered private relays.
    pub fn reconcile_announcement(
        &mut self,
        addr: RepoAddr,
        hint_relays: Vec<RelayUrl>,
        known_private: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<AnnouncementSyncOutcome, Error>> {
        if known_private {
            self.track_private_relays(&hint_relays);
        }

        let client = self.client.clone();
        let subscriptions = self.subscriptions.clone();
        let excluded_private = self.excluded_private_relays();
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

        cx.spawn(async move |this, cx| {
            let outcome = cx
                .spawn_io(async move {
                    Self::reconcile_announcement_on_client(
                        &client,
                        &subscriptions,
                        &addr,
                        &hint_relays,
                        known_private,
                        &excluded_private,
                        &bootstrap,
                        &lookup,
                    )
                    .await
                })
                .await?;

            if outcome.announcement.private
                && let Err(error) = this.update(cx, |backend, _| {
                    backend.track_private_relays(&outcome.announcement.relays);
                })
            {
                log::debug!("backend dropped before tracking discovered private relays: {error}");
            }

            Ok(outcome)
        })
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
        self.reload_relay_list(public_key, cx);
        self.reload_grasp_servers(public_key, cx);
        self.reload_private_relays(public_key, cx);

        let client = self.client.clone();
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();
        let excluded_private = self.excluded_private_relays();

        cx.spawn(async move |this, cx| {
            let result: Result<(), anyhow::Error> = cx
                .spawn_io(async move {
                    ensure_bootstrap_relays(&client, &bootstrap, &lookup).await?;

                    for filter in Filters::user_metadata(public_key) {
                        client.sync(filter).await?;
                    }

                    let mut sources = bootstrap;
                    sources.extend(lookup);
                    let sources = Self::dedup_relays(&sources, Some(&excluded_private));
                    let user_list_filters = vec![
                        Filters::relay_list(public_key).limit(1),
                        Filters::grasp_list(public_key).limit(1),
                        Filters::private_git_relay_list(public_key).limit(1),
                    ];
                    if let Err(error) =
                        subscribe_relays_eose(&client, &sources, user_list_filters).await
                    {
                        log::warn!("failed to subscribe user relay lists: {error}");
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
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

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
                ensure_bootstrap_relays(&client, &bootstrap, &lookup).await?;
                Backend::publish_public_with_fallback(
                    &client,
                    &event,
                    &excluded_private,
                    &bootstrap,
                    &lookup,
                )
                .await?;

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

        let protected = self.protected_relays();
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

        let protected = self.protected_relays();
        let client = self.client.clone();
        cx.spawn_io(async move {
            if let Err(error) =
                Self::purge_private_data(client, tracked, previous_user, &protected).await
            {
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
        protected: &HashSet<RelayUrl>,
    ) -> Result<(), Error> {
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

    fn protected_relays(&self) -> HashSet<RelayUrl> {
        self.bootstrap_relays
            .iter()
            .chain(self.lookup_relays.iter())
            .cloned()
            .collect()
    }

    /// Computes the union of pool capabilities a relay should hold across all active lists.
    pub fn desired_relay_capabilities(
        relay: &RelayUrl,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
        relay_list: &[(RelayUrl, Option<RelayMetadata>)],
        grasp: &[RelayUrl],
        private: &[RelayUrl],
    ) -> RelayCapabilities {
        let mut capabilities = RelayCapabilities::NONE;
        if bootstrap.contains(relay) {
            capabilities |= RelayCapabilities::READ | RelayCapabilities::WRITE;
        }
        if lookup.contains(relay) {
            capabilities |= RelayCapabilities::DISCOVERY;
        }
        for (entry_url, metadata) in relay_list {
            if entry_url == relay {
                match metadata {
                    None => capabilities |= RelayCapabilities::READ | RelayCapabilities::WRITE,
                    Some(RelayMetadata::Read) => capabilities |= RelayCapabilities::READ,
                    Some(RelayMetadata::Write) => capabilities |= RelayCapabilities::WRITE,
                }
            }
        }
        if grasp.contains(relay) {
            capabilities |= RelayCapabilities::READ | RelayCapabilities::WRITE;
        }
        if private.contains(relay) {
            capabilities |= RelayCapabilities::READ | RelayCapabilities::WRITE;
        }
        capabilities
    }

    /// Reconciles live pool capabilities for each planned relay without clobbering `GOSSIP`.
    pub async fn reconcile_pool_capabilities(
        client: &Client,
        plan: &[(RelayUrl, RelayCapabilities)],
    ) {
        for (relay, desired) in plan {
            if *desired == RelayCapabilities::NONE {
                if let Err(error) = client.remove_relay(relay).await {
                    log::debug!("failed to remove unreferenced relay {relay}: {error}");
                }
                continue;
            }

            match client.relay(relay).await {
                Ok(Some(existing)) => {
                    let gossip = if existing.capabilities().has_gossip() {
                        RelayCapabilities::GOSSIP
                    } else {
                        RelayCapabilities::NONE
                    };
                    existing.capabilities().store(*desired | gossip);
                    if let Err(error) = client.connect_relay(relay).await {
                        log::warn!("failed to connect relay {relay}: {error}");
                    }
                }
                Ok(None) => {
                    if let Err(error) = client
                        .add_relay(relay)
                        .capabilities(*desired)
                        .and_connect()
                        .await
                    {
                        log::warn!("failed to add relay {relay}: {error}");
                    }
                }
                Err(error) => {
                    log::warn!("failed to inspect relay {relay}: {error}");
                }
            }
        }
    }

    fn reconcile_pool_relays(
        &self,
        affected: impl IntoIterator<Item = RelayUrl>,
        cx: &mut Context<Self>,
    ) {
        let mut seen = HashSet::new();
        let mut plan = Vec::new();
        for relay in affected {
            if seen.insert(relay.clone()) {
                let desired = Self::desired_relay_capabilities(
                    &relay,
                    &self.bootstrap_relays,
                    &self.lookup_relays,
                    &self.relay_list,
                    &self.grasp_servers,
                    &self.private_relays,
                );
                plan.push((relay, desired));
            }
        }
        if plan.is_empty() {
            return;
        }

        let client = self.client.clone();
        cx.spawn_io(async move {
            Self::reconcile_pool_capabilities(&client, &plan).await;
        })
        .detach();
    }

    fn apply_relay_settings(&mut self, settings: &RelaysSettings, cx: &mut Context<Self>) {
        let next_bootstrap = parse_relay_urls(&settings.bootstrap(), &DEFAULT_BOOTSTRAP_RELAYS);
        let next_lookup = parse_relay_urls(&settings.lookup(), &DEFAULT_LOOKUP_RELAYS);

        if next_bootstrap == self.bootstrap_relays && next_lookup == self.lookup_relays {
            return;
        }

        let mut affected = Vec::new();
        affected.extend(self.bootstrap_relays.iter().cloned());
        affected.extend(self.lookup_relays.iter().cloned());
        affected.extend(next_bootstrap.iter().cloned());
        affected.extend(next_lookup.iter().cloned());

        self.bootstrap_relays = next_bootstrap;
        self.lookup_relays = next_lookup;
        self.reconcile_pool_relays(affected, cx);
        cx.emit(BackendEvent::RelaysChanged);
        cx.notify();
    }

    fn clear_user_relay_lists(&mut self, cx: &mut Context<Self>) {
        let mut affected: Vec<RelayUrl> = self
            .relay_list
            .drain(..)
            .map(|(url, _)| url)
            .chain(self.grasp_servers.drain(..))
            .collect();
        let changed =
            !affected.is_empty() || self.has_published_relay_list || self.has_published_grasp_list;
        self.has_published_relay_list = false;
        self.has_published_grasp_list = false;

        if !affected.is_empty() {
            self.reconcile_pool_relays(affected.drain(..), cx);
        }
        if changed {
            cx.emit(BackendEvent::RelaysChanged);
        }
    }

    fn reload_relay_list(&mut self, public_key: PublicKey, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let session = self.session;

        let load = cx.spawn_io(async move { user_relay_list(&client, public_key).await });

        cx.spawn(async move |this, cx| {
            let loaded = load.await;
            this.update(cx, |this, cx| {
                if this.session != session || this.current_user != Some(public_key) {
                    return;
                }

                match loaded {
                    Ok(Some((_, list))) => {
                        let affected: Vec<RelayUrl> = this
                            .relay_list
                            .iter()
                            .map(|(url, _)| url.clone())
                            .chain(list.iter().map(|(url, _)| url.clone()))
                            .collect();
                        this.relay_list = list;
                        this.has_published_relay_list = true;
                        this.reconcile_pool_relays(affected, cx);
                        cx.emit(BackendEvent::RelaysChanged);
                        cx.notify();
                    }
                    Ok(None) => {
                        if this.has_published_relay_list || !this.relay_list.is_empty() {
                            let affected: Vec<RelayUrl> =
                                this.relay_list.drain(..).map(|(url, _)| url).collect();
                            this.has_published_relay_list = false;
                            this.reconcile_pool_relays(affected, cx);
                            cx.emit(BackendEvent::RelaysChanged);
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        log::warn!("failed to load kind 10002 relay list: {error}");
                    }
                }
            })?;

            Ok::<(), Error>(())
        })
        .detach();
    }

    fn reload_grasp_servers(&mut self, public_key: PublicKey, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let session = self.session;

        let load = cx.spawn_io(async move { user_grasp_list_event(&client, public_key).await });

        cx.spawn(async move |this, cx| {
            let loaded = load.await;
            this.update(cx, |this, cx| {
                if this.session != session || this.current_user != Some(public_key) {
                    return;
                }

                match loaded {
                    Ok(Some((_, servers))) => {
                        let affected: Vec<RelayUrl> = this
                            .grasp_servers
                            .iter()
                            .chain(servers.iter())
                            .cloned()
                            .collect();
                        this.grasp_servers = servers;
                        this.has_published_grasp_list = true;
                        this.reconcile_pool_relays(affected, cx);
                        this.sync_inbox(cx);
                        cx.emit(BackendEvent::RelaysChanged);
                        cx.notify();
                    }
                    Ok(None) => {
                        if this.has_published_grasp_list || !this.grasp_servers.is_empty() {
                            let affected = std::mem::take(&mut this.grasp_servers);
                            this.has_published_grasp_list = false;
                            this.reconcile_pool_relays(affected, cx);
                            cx.emit(BackendEvent::RelaysChanged);
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        cx.emit(BackendEvent::error(error.to_string()));
                    }
                }
            })?;

            Ok::<(), Error>(())
        })
        .detach();
    }

    pub fn relay_statuses(&self, cx: &App) -> Task<HashMap<RelayUrl, RelayStatus>> {
        let client = self.client.clone();
        cx.spawn_io(async move {
            client
                .relays()
                .all()
                .await
                .into_iter()
                .map(|(url, relay)| (url, relay.status()))
                .collect()
        })
    }

    /// Connects configured bootstrap/lookup relays and fetches the signed-in user's relay lists.
    pub fn sync_user_relays(&mut self, cx: &mut Context<Self>) -> Task<Result<(), Error>> {
        let client = self.client.clone();
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();
        let current_user = self.current_user;
        let session = self.session;
        let excluded_private = self.excluded_private_relays();

        cx.spawn(async move |this, cx| {
            cx.spawn_io(async move {
                ensure_bootstrap_relays(&client, &bootstrap, &lookup).await?;

                if let Some(public_key) = current_user {
                    let mut sources = bootstrap;
                    sources.extend(lookup);
                    let sources = Self::dedup_relays(&sources, Some(&excluded_private));
                    let filters = vec![
                        Filters::relay_list(public_key).limit(1),
                        Filters::grasp_list(public_key).limit(1),
                        Filters::private_git_relay_list(public_key).limit(1),
                    ];
                    subscribe_relays_eose(&client, &sources, filters).await?;
                }

                Ok::<(), Error>(())
            })
            .await?;

            if let Some(public_key) = current_user {
                this.update(cx, |this, cx| {
                    if this.session != session || this.current_user != Some(public_key) {
                        return;
                    }
                    this.reload_relay_list(public_key, cx);
                    this.reload_grasp_servers(public_key, cx);
                    this.reload_private_relays(public_key, cx);
                })?;
            }

            Ok(())
        })
    }

    /// Signs and publishes a NIP-65 kind 10002 relay list while preserving private-relay isolation.
    pub async fn publish_relay_list<S>(
        client: &Client,
        signer: &S,
        user: PublicKey,
        relays: &[(RelayUrl, Option<RelayMetadata>)],
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        let previous = client
            .database()
            .query(Filters::relay_list(user))
            .await?
            .into_iter()
            .map(|event| event.created_at)
            .max();

        let created_at = next_replaceable_timestamp(previous);
        let event = RelayList::new(relays.to_vec())
            .into_event_builder()
            .custom_created_at(created_at)
            .finalize_async(signer)
            .await?;

        ensure_bootstrap_relays(client, bootstrap, lookup).await?;

        let mut targets: Vec<RelayUrl> = Vec::new();
        let mut seen: HashSet<RelayUrl> = HashSet::new();

        for (relay, metadata) in relays {
            if excluded_private.contains(relay) {
                continue;
            }
            let capabilities = match metadata {
                None => Some(RelayCapabilities::READ | RelayCapabilities::WRITE),
                Some(RelayMetadata::Write) => Some(RelayCapabilities::WRITE),
                Some(RelayMetadata::Read) => None,
            };
            if let Some(capabilities) = capabilities {
                if let Err(error) = client
                    .add_relay(relay)
                    .capabilities(capabilities)
                    .and_connect()
                    .await
                {
                    log::warn!("failed to connect relay list target {relay}: {error}");
                }
                if seen.insert(relay.clone()) {
                    targets.push(relay.clone());
                }
            }
        }

        for relay in client
            .relays()
            .with_capabilities(RelayCapabilities::WRITE)
            .await
            .into_keys()
            .chain(bootstrap.iter().cloned())
        {
            if excluded_private.contains(&relay) {
                continue;
            }
            if seen.insert(relay.clone()) {
                targets.push(relay);
            }
        }

        if targets.is_empty() {
            bail!("no public write relays available to publish relay list");
        }

        let output = client.send_event(&event).to(targets).await?;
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

        Ok(event)
    }

    /// Saves and publishes the signed-in user's NIP-65 kind 10002 relay list.
    #[expect(clippy::type_complexity, reason = "NIP-65 relay list entry tuple")]
    pub fn save_relay_list(
        &mut self,
        relays: Vec<(RelayUrl, Option<RelayMetadata>)>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<(RelayUrl, Option<RelayMetadata>)>, Error>> {
        let Some(public_key) = self.current_user else {
            return Task::ready(Err(anyhow!("Sign in to update your relay list")));
        };

        let normalized = normalize_relay_list(relays);
        let client = self.client.clone();
        let signer = self.signer.clone();
        let session = self.session;
        let excluded_private = self.excluded_private_relays();
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

        cx.spawn(async move |this, cx| {
            let published = normalized.clone();
            cx.spawn_io(async move {
                Self::publish_relay_list(
                    &client,
                    &signer,
                    public_key,
                    &normalized,
                    &excluded_private,
                    &bootstrap,
                    &lookup,
                )
                .await
            })
            .await?;

            this.update(cx, |this, cx| {
                if this.session != session || this.current_user != Some(public_key) {
                    return;
                }

                let affected: Vec<RelayUrl> = this
                    .relay_list
                    .iter()
                    .map(|(url, _)| url.clone())
                    .chain(published.iter().map(|(url, _)| url.clone()))
                    .collect();
                this.relay_list = published.clone();
                this.has_published_relay_list = true;
                this.reconcile_pool_relays(affected, cx);
                cx.emit(BackendEvent::RelaysChanged);
                cx.notify();
            })?;

            Ok(published)
        })
    }

    /// Signs and publishes a NIP-34 kind 10317 grasp server list while preserving private-relay isolation.
    pub async fn publish_grasp_servers<S>(
        client: &Client,
        signer: &S,
        user: PublicKey,
        servers: &[RelayUrl],
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        let previous = client
            .database()
            .query(Filters::grasp_list(user))
            .await?
            .into_iter()
            .map(|event| event.created_at)
            .max();

        let created_at = next_replaceable_timestamp(previous);
        let event = GitUserGraspList {
            grasp_servers: servers.to_vec(),
        }
        .into_event_builder()
        .custom_created_at(created_at)
        .finalize_async(signer)
        .await?;

        ensure_bootstrap_relays(client, bootstrap, lookup).await?;
        Self::publish_public_with_fallback(client, &event, excluded_private, bootstrap, lookup)
            .await?;

        if let Err(error) = client.send_event(&event).to_nip65().await {
            log::debug!("best-effort NIP-65 publish for kind 10317 failed: {error}");
        }

        Ok(event)
    }

    /// Saves and publishes the signed-in user's kind 10317 grasp server list.
    pub fn save_grasp_servers(
        &mut self,
        servers: Vec<RelayUrl>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<RelayUrl>, Error>> {
        let Some(public_key) = self.current_user else {
            return Task::ready(Err(anyhow!("Sign in to update grasp servers")));
        };

        let deduplicated = Self::dedup_relays(&servers, None);
        let client = self.client.clone();
        let signer = self.signer.clone();
        let session = self.session;
        let excluded_private = self.excluded_private_relays();
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

        cx.spawn(async move |this, cx| {
            let published = deduplicated.clone();
            cx.spawn_io(async move {
                Self::publish_grasp_servers(
                    &client,
                    &signer,
                    public_key,
                    &deduplicated,
                    &excluded_private,
                    &bootstrap,
                    &lookup,
                )
                .await
            })
            .await?;

            this.update(cx, |this, cx| {
                if this.session != session || this.current_user != Some(public_key) {
                    return;
                }

                let affected: Vec<RelayUrl> = this
                    .grasp_servers
                    .iter()
                    .chain(published.iter())
                    .cloned()
                    .collect();
                this.grasp_servers = published.clone();
                this.has_published_grasp_list = true;
                this.reconcile_pool_relays(affected, cx);
                this.sync_inbox(cx);
                cx.emit(BackendEvent::RelaysChanged);
                cx.notify();
            })?;

            Ok(published)
        })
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

    pub fn bootstrap_relays(&self) -> &[RelayUrl] {
        &self.bootstrap_relays
    }

    pub fn lookup_relays(&self) -> &[RelayUrl] {
        &self.lookup_relays
    }

    pub fn relay_list(&self) -> &[(RelayUrl, Option<RelayMetadata>)] {
        &self.relay_list
    }

    pub fn has_published_relay_list(&self) -> bool {
        self.has_published_relay_list
    }

    pub fn grasp_servers(&self) -> &[RelayUrl] {
        &self.grasp_servers
    }

    pub fn has_published_grasp_list(&self) -> bool {
        self.has_published_grasp_list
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
        self.clear_user_relay_lists(cx);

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
                            this.clear_user_relay_lists(cx);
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
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

        let fetch = cx.spawn_io(async move {
            subscribe_bootstrap_only(&client, &bootstrap, &lookup, filters).await
        });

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
        let bootstrap = self.bootstrap_relays.clone();
        let lookup = self.lookup_relays.clone();

        let sync = cx.spawn_io(async move {
            let mut first_error = None;

            for filter in filters {
                if let Err(error) = sync_bootstrap_only(
                    &client,
                    &bootstrap,
                    &lookup,
                    filter,
                    SyncOptions::default(),
                )
                .await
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
        let bootstrap = default_bootstrap_relays();
        let lookup = default_lookup_relays();
        Self::publish_public_with_fallback(client, event, excluded_private, &bootstrap, &lookup)
            .await
    }

    pub(crate) async fn publish_public_with_fallback(
        client: &Client,
        event: &Event,
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Result<(), Error> {
        let mut targets: Vec<RelayUrl> = client
            .relays()
            .with_capabilities(RelayCapabilities::WRITE)
            .await
            .into_keys()
            .filter(|relay| !excluded_private.contains(relay))
            .collect();

        if targets.is_empty() {
            ensure_bootstrap_relays(client, bootstrap, lookup).await?;
            targets = bootstrap
                .iter()
                .filter(|relay| !excluded_private.contains(*relay))
                .cloned()
                .collect();
        }

        if targets.is_empty() {
            bail!("no public write relays available");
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

    pub(crate) async fn publish_builder_public_with_fallback<S>(
        client: &Client,
        signer: &S,
        builder: EventBuilder,
        excluded_private: &HashSet<RelayUrl>,
        bootstrap: &[RelayUrl],
        lookup: &[RelayUrl],
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        let event = builder.finalize_async(signer).await?;
        Self::publish_public_with_fallback(client, &event, excluded_private, bootstrap, lookup)
            .await?;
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
