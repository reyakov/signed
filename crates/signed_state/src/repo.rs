use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Duration;

use anyhow::Error;
#[cfg(not(target_arch = "wasm32"))]
use anyhow::{Context as _, bail};
#[cfg(not(target_arch = "wasm32"))]
use gpui::AppContext;
use gpui::{App, Context, EventEmitter, Subscription, Task};
use nostr::event::IntoEventBuilder;
use nostr_sdk::prelude::*;
use settings::{EventFetchingStrategy, SettingsStore};
use signed_core::{
    Announcement, Deletions, Filters, GitEvent, PullRequest, RepoAddr, RepoStatus, filters,
};
use signed_git::Nip34Binding;
#[cfg(not(target_arch = "wasm32"))]
use signed_git::{GitCache, GitHttpAuth, PatchParser, Repo, RepoSyncStatus};

use crate::IoSpawn as _;
use crate::backend::{AnnouncementFreshness, AnnouncementSyncOutcome, Backend, BackendEvent};
use crate::bootstrap::user_grasp_list_servers;
#[cfg(not(target_arch = "wasm32"))]
use crate::checkouts::CheckoutsStore;
use crate::patch_series::{MAX_PATCH_EVENT_BYTES, PatchSeries};
#[cfg(not(target_arch = "wasm32"))]
use crate::push::PushOutcome;
use crate::push::{grasp_base_url, grasp06_prs_url, pr_clone_urls};
use crate::repos::RepoListStore;
#[cfg(not(target_arch = "wasm32"))]
use crate::state::GitRef;
use crate::state::SyncState;

#[cfg(not(target_arch = "wasm32"))]
const SYNC_POLL: Duration = Duration::from_secs(180);
#[cfg(not(target_arch = "wasm32"))]
const MAX_SYNC_CHECKOUTS: usize = 8;
const MAX_STATUS_CLOCK_BUMP_SECS: u64 = 60;

/// Events emitted by [`RepoStore`] when local checkout state changes.
#[derive(Debug, Clone)]
pub enum RepoStoreEvent {
    SyncStatusesChanged,
    #[cfg(not(target_arch = "wasm32"))]
    PatchApplied {
        checkout: PathBuf,
    },
    #[cfg(not(target_arch = "wasm32"))]
    PrWorktreeChanged {
        pr_id: EventId,
    },
}

impl EventEmitter<RepoStoreEvent> for RepoStore {}

#[cfg(not(target_arch = "wasm32"))]
/// Source of an mbox patch series to apply to a local checkout.
#[derive(Debug, Clone)]
pub enum PatchSource {
    /// Mbox patch text resolved from NIP-34 `Kind::GitPatch` events.
    Mbox(String),
    /// Commit range in a repository (such as the cached mirror), formatted via `git format-patch`.
    Range {
        repo_path: PathBuf,
        base: String,
        tip: String,
    },
}

#[cfg(not(target_arch = "wasm32"))]
/// Outcome of applying a patch series to a local checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedPatch {
    pub checkout: PathBuf,
    pub branch: Option<String>,
    pub commits: Vec<String>,
}

#[cfg(not(target_arch = "wasm32"))]
/// Inputs resolved from Nostr events needed to check out a pull request into a linked worktree.
#[derive(Debug, Clone)]
pub struct PrCheckoutSpec {
    pub pr_id: EventId,
    pub latest_event_id: Option<EventId>,
    pub branch: String,
    pub source_branch: Option<String>,
    pub tip: Option<String>,
    pub merge_base: Option<String>,
    pub clone_urls: Vec<Url>,
    pub patch: Option<String>,
    pub default_branch: Option<String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl PrCheckoutSpec {
    /// Builds a checkout specification from a pull request root, related events, and announcement.
    pub fn from_events(
        root: &Event,
        pull_requests: &[Event],
        patches: &[Event],
        announcement: Option<&Announcement>,
        default_branch: Option<&str>,
    ) -> Self {
        let latest_update = PullRequest::latest_update(pull_requests.iter(), root);

        let tip = latest_update
            .and_then(GitEvent::current_commit)
            .or_else(|| root.current_commit());

        let merge_base = latest_update
            .and_then(GitEvent::merge_base)
            .or_else(|| root.merge_base());

        let source_branch = root.branch_name();
        let branch = Repo::pr_branch_name(
            &root.id.to_hex(),
            source_branch.as_deref(),
            &root.activity_subject(),
        );

        let mut clone_urls: Vec<Url> = Vec::new();
        for urls in [
            latest_update.and_then(GitEvent::clone_urls),
            root.clone_urls(),
            announcement.map(|announcement| announcement.clone.clone()),
        ]
        .into_iter()
        .flatten()
        {
            for url in urls {
                if !clone_urls.contains(&url) {
                    clone_urls.push(url);
                }
            }
        }

        let linked = PullRequest::new(root).patches_for_tip(tip.as_deref(), patches.iter());
        let patch = if !linked.is_empty() {
            Some(
                linked
                    .iter()
                    .map(|event| event.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        } else if !root.content.trim().is_empty()
            && PatchParser::patch_diffs(&root.content).is_ok_and(|diff| !diff.files.is_empty())
        {
            Some(root.content.clone())
        } else {
            None
        };

        Self {
            pr_id: root.id,
            latest_event_id: latest_update.map(|event| event.id),
            branch,
            source_branch,
            tip,
            merge_base,
            clone_urls,
            patch,
            default_branch: default_branch.map(str::to_owned),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// State of a checked-out pull request worktree on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrWorktree {
    pub path: PathBuf,
    pub base_repo: PathBuf,
    pub branch: String,
    pub head: Option<String>,
    pub mirror_backed: bool,
    pub is_main: bool,
    pub dirty: bool,
}

#[cfg(not(target_arch = "wasm32"))]
/// A checkout compared against the repository state published on Nostr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutSyncStatus {
    pub path: PathBuf,
    pub status: RepoSyncStatus,
}

/// A root's status and the commits its status event names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedStatus {
    status: RepoStatus,
    applied_commits: Vec<String>,
    created_at: Option<Timestamp>,
}

#[derive(Default)]
pub struct RepoStore {
    addr: Option<RepoAddr>,
    // Seeded from the open-time hint, replaced by the database's latest on the
    // first pass. `None` while local-only.
    pub announcement: Option<Announcement>,
    // The scan path for a local repository, kept when it is later announced so
    // the panel keeps its worktree.
    pub path: Option<PathBuf>,
    pub nip34: Option<Nip34Binding>,
    // Views distinguish "no data yet" from a genuinely empty repository with it.
    pub loaded: bool,
    pub head: Option<String>,
    // Refs of the latest state event, for sync detection.
    #[cfg(not(target_arch = "wasm32"))]
    pub state_refs: Vec<GitRef>,
    pub issues: Vec<Event>,
    pub patches: Vec<Event>,
    pub pull_requests: Vec<Event>,
    comments_by_root: HashMap<EventId, Vec<Event>>,
    status_by_root: HashMap<EventId, ResolvedStatus>,
    pub last_error: Option<String>,
    pub last_warning: Option<String>,
    // The repository is out of sync on the rejected servers until republished.
    pub last_push_warning: Option<String>,
    pub pushing: bool,
    pub cloning: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pub applying_patch: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pub checking_out_pr: bool,
    pub syncing_announcement: bool,
    pub checking_announcement_freshness: bool,
    pub announcement_freshness: Option<AnnouncementFreshness>,
    pub announcement_freshness_error: Option<String>,
    #[cfg(not(target_arch = "wasm32"))]
    pub sync_statuses: Vec<CheckoutSyncStatus>,
    // Avoids re-subscribing and re-fetching on every refresh.
    remote_subscribed: bool,
    repo_relays: HashSet<RelayUrl>,
    state_authors: HashSet<PublicKey>,
    // Covers NIP-22 comments and statuses without an `a` tag.
    root_fetches: HashSet<EventId>,
    synced_maintainers: HashSet<PublicKey>,
    // Fire-and-forget publishes, reaped when the next one is queued.
    tasks: Vec<Task<Result<(), Error>>>,
    // The latest refresh; assigning it cancels the previous one.
    refresh_task: Option<Task<Result<(), Error>>>,
    #[cfg(not(target_arch = "wasm32"))]
    sync_poll: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl RepoStore {
    pub fn new(addr: RepoAddr, hint: Option<Announcement>, cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        let subscription = Self::subscribe_backend(cx);
        #[cfg(not(target_arch = "wasm32"))]
        let global = CheckoutsStore::global(cx);

        #[cfg(not(target_arch = "wasm32"))]
        let checkouts_subscription = cx.observe(&global, |this, _, cx| {
            this.refresh(cx);
        });

        let known_public = hint
            .as_ref()
            .is_some_and(|announcement| !announcement.private);

        let announced_relays = hint
            .as_ref()
            .map(|announcement| announcement.relays.clone())
            .unwrap_or_default();

        let push_authors = hint
            .as_ref()
            .map(Announcement::push_authors)
            .unwrap_or_else(|| vec![addr.public_key()]);

        cx.defer(move |cx| {
            let result = weak.update(cx, |this, cx| {
                this.refresh(cx);
                if known_public {
                    this.subscribe_remote(cx);
                }
                this.connect_announced_relays(&announced_relays, &push_authors, cx);
                #[cfg(not(target_arch = "wasm32"))]
                this.start_sync_poll(cx);
            });

            if let Err(error) = result {
                log::warn!("repo store dropped before bootstrap could run: {error}");
            }
        });

        Self {
            addr: Some(addr),
            announcement: hint,
            #[cfg(not(target_arch = "wasm32"))]
            _subscriptions: vec![subscription, checkouts_subscription],
            #[cfg(target_arch = "wasm32")]
            _subscriptions: vec![subscription],
            ..Self::default()
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_local(path: PathBuf, nip34: Option<Nip34Binding>) -> Self {
        Self {
            path: Some(path),
            nip34,
            loaded: true,
            ..Self::default()
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_worktree(
        addr: RepoAddr,
        announcement: Announcement,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut store = Self::new(addr, Some(announcement), cx);
        store.path = Some(path);
        store
    }

    pub fn announce(&mut self, announcement: Announcement, cx: &mut Context<Self>) {
        self.addr = Some(announcement.addr());
        self.announcement = Some(announcement.clone());
        self.loaded = false;
        self.announcement_freshness = None;
        self.announcement_freshness_error = None;

        if self._subscriptions.is_empty() {
            #[cfg(not(target_arch = "wasm32"))]
            {
                self._subscriptions = vec![
                    Self::subscribe_backend(cx),
                    cx.observe(&CheckoutsStore::global(cx), |this, _, cx| {
                        this.refresh(cx);
                    }),
                ];
                self.start_sync_poll(cx);
            }

            #[cfg(target_arch = "wasm32")]
            {
                self._subscriptions = vec![Self::subscribe_backend(cx)];
            }
        }

        let push_authors = announcement.push_authors();
        self.refresh(cx);
        self.subscribe_remote(cx);
        self.connect_announced_relays(&announcement.relays, &push_authors, cx);
    }

    fn subscribe_backend(cx: &mut Context<Self>) -> Subscription {
        let backend = Backend::global(cx);

        cx.subscribe(&backend, |this, _backend, event, cx| match event {
            BackendEvent::SignerChanged => this.refresh(cx),
            BackendEvent::RepoUpdates(updates) => {
                let Some(addr) = this.addr.as_ref() else {
                    return;
                };

                if updates.iter().any(|update| {
                    let deletion =
                        update.kind == Kind::EventDeletion || update.kind == Kind::RequestToVanish;
                    let coordinate = update.coordinate.as_ref() == Some(addr.coordinate());

                    let authored = (update.kind == Kind::GitRepoAnnouncement
                        && update.author == addr.public_key())
                        || (update.kind == Kind::RepoState
                            && this.can_push(&update.author)
                            && update.identifier.as_deref() == Some(addr.identifier()));

                    let thread = (update.kind == Kind::Comment
                        || RepoStatus::from_kind(update.kind).is_some())
                        && update.references.iter().any(|id| {
                            this.issues
                                .iter()
                                .chain(&this.patches)
                                .chain(&this.pull_requests)
                                .any(|event| event.id == *id)
                                || this.comments_by_root.iter().any(|(root, comments)| {
                                    *root == *id || comments.iter().any(|event| event.id == *id)
                                })
                        });

                    deletion || coordinate || authored || thread
                }) {
                    this.refresh(cx);
                }
            }
            _ => {}
        })
    }

    pub fn addr(&self) -> Option<&RepoAddr> {
        self.addr.as_ref()
    }

    pub fn is_private(&self) -> bool {
        self.announcement
            .as_ref()
            .is_some_and(|announcement| announcement.private)
    }

    fn connect_announced_relays(
        &mut self,
        relays: &[RelayUrl],
        authors: &[PublicKey],
        cx: &mut Context<Self>,
    ) {
        let Some(addr) = self.addr.clone() else {
            return;
        };

        let is_private = self.is_private();
        let backend = Backend::global(cx);

        let new_authors: Vec<PublicKey> = authors
            .iter()
            .filter(|author| !self.state_authors.contains(author))
            .copied()
            .collect();

        if !new_authors.is_empty() {
            self.state_authors.extend(new_authors.iter().copied());
            let state_filter = addr.state_filter_for(new_authors);
            let existing_relays: Vec<RelayUrl> = self.repo_relays.iter().cloned().collect();

            backend.update(cx, |backend, cx| {
                if is_private {
                    if !existing_relays.is_empty() {
                        backend.subscribe_private_relays(existing_relays, vec![state_filter], cx);
                    }
                } else {
                    backend.subscribe_bootstrap(vec![state_filter.clone()], cx);
                    if !existing_relays.is_empty() {
                        backend.connect_repo_relays(existing_relays, vec![state_filter], cx);
                    }
                }
            });
        }

        let new_relays: Vec<RelayUrl> = relays
            .iter()
            .filter(|url| !self.repo_relays.contains(*url))
            .cloned()
            .collect();

        if new_relays.is_empty() {
            return;
        }
        self.repo_relays.extend(new_relays.iter().cloned());

        let filters = {
            let mut filters = vec![
                addr.announcement_filter(),
                addr.state_filter_for(self.state_authors.iter().copied()),
                addr.activity_filter(),
            ];
            // Deletion requests must be known before any event is shown.
            filters.extend(addr.deletion_filters());
            filters
        };

        backend.update(cx, |backend, cx| {
            if is_private {
                backend.subscribe_private_relays(new_relays, filters, cx);
            } else {
                backend.connect_repo_relays(new_relays, filters, cx);
            }
        });
    }

    fn sync_maintainer_relays(&mut self, maintainers: &[PublicKey], cx: &mut Context<Self>) {
        if self.is_private() {
            return;
        }

        let strategy = SettingsStore::try_global(cx)
            .map(|store| store.read(cx).settings().event_fetching)
            .unwrap_or_default();
        if strategy != EventFetchingStrategy::Uncensored {
            return;
        }

        let Some(addr) = self.addr.clone() else {
            return;
        };

        if !maintainers
            .iter()
            .any(|public_key| !self.synced_maintainers.contains(public_key))
        {
            return;
        }
        self.synced_maintainers.extend(maintainers.iter().copied());

        let filters = {
            // NIP-34 events tag the announcement author, which may not be a
            // maintainer for subordinate forks.
            let mut pubkeys = maintainers.to_vec();
            if !pubkeys.contains(&addr.public_key()) {
                pubkeys.push(addr.public_key());
            }

            vec![
                Filter::new()
                    .kinds([Kind::GitRepoAnnouncement, Kind::RepoState])
                    .authors(pubkeys.clone())
                    .identifier(addr.identifier()),
                Filter::new()
                    .kinds(filters::ACTIVITY_KINDS)
                    .coordinate(addr.coordinate())
                    .pubkeys(pubkeys.clone()),
                Filter::new()
                    .kinds(filters::ACTIVITY_KINDS)
                    .coordinate(addr.coordinate())
                    .authors(pubkeys.clone()),
                Filter::new()
                    .kinds([Kind::EventDeletion, Kind::RequestToVanish])
                    .authors(pubkeys),
            ]
        };
        let backend = Backend::global(cx);

        backend.update(cx, |backend, cx| {
            backend.sync_auto(filters, cx);
        });
    }

    fn subscribe_remote(&mut self, cx: &mut Context<Self>) {
        if self.is_private() || self.remote_subscribed {
            return;
        }
        let Some(addr) = self.addr.clone() else {
            return;
        };

        self.remote_subscribed = true;
        self.state_authors.insert(addr.public_key());
        let backend = Backend::global(cx);

        backend.update(cx, |backend, cx| {
            backend.subscribe_bootstrap(
                {
                    let mut filters = vec![
                        Filter::new()
                            .kinds([Kind::GitRepoAnnouncement, Kind::RepoState])
                            .author(addr.public_key())
                            .identifier(addr.identifier()),
                        addr.activity_filter(),
                    ];
                    // Deletion requests must be known before any event is shown.
                    filters.extend(addr.deletion_filters());
                    filters
                },
                cx,
            );
        });
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(addr) = self.addr.clone() else {
            return;
        };

        let backend = Backend::global(cx);
        let client = backend.read(cx).client();

        #[cfg(not(target_arch = "wasm32"))]
        let signed_in = backend.read(cx).current_user().is_some();

        #[cfg(not(target_arch = "wasm32"))]
        let checkout_paths = match CheckoutsStore::try_global(cx) {
            Some(checkouts) => checkouts.read(cx).associations_of(&addr),
            None => Vec::new(),
        };

        let work = cx.spawn_io(async move {
            let (same_id_events, activity, deletion_events) = async {
                let db = client.database();
                let same_id_events = db
                    .query(
                        Filter::new()
                            .kind(Kind::GitRepoAnnouncement)
                            .identifier(addr.identifier()),
                    )
                    .await?;
                let activity = db.query(addr.activity_filter()).await?;
                let deletion_events = db.query(Filters::deletions()).await?;

                Ok::<_, Error>((same_id_events, activity, deletion_events))
            }
            .await?;

            let deletions = Deletions::from_events(deletion_events);

            let mut by_repo: HashMap<RepoAddr, Announcement> = HashMap::new();
            for event in same_id_events {
                if deletions.is_deleted(&event) {
                    continue;
                }
                let Ok(parsed) = Announcement::from_event(&event) else {
                    continue;
                };
                let entry_addr = parsed.addr();
                match by_repo.get(&entry_addr) {
                    Some(existing) if existing.created_at >= parsed.created_at => {}
                    _ => {
                        by_repo.insert(entry_addr, parsed);
                    }
                }
            }

            let mut same_id_announcements: Vec<Announcement> = by_repo.into_values().collect();
            Announcement::apply_recursive_privacy(&mut same_id_announcements);

            let announcement = same_id_announcements
                .into_iter()
                .find(|candidate| candidate.addr() == addr);

            let state_filter = announcement
                .as_ref()
                .map(Announcement::state_filter)
                .unwrap_or_else(|| addr.state_filter());

            let states = client.database().query(state_filter).await?;

            let all_states = states.into_iter().filter(|e| !deletions.is_deleted(e));
            let state = utils::latest(all_states).map(|event| SyncState::parse(&event));

            let (mut issues, mut patches, mut pull_requests, mut statuses, mut comments) =
                (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());

            for event in activity {
                if deletions.is_deleted(&event) {
                    continue;
                }

                match event.kind {
                    Kind::GitIssue => issues.push(event),
                    Kind::GitPatch => patches.push(event),
                    Kind::GitPullRequest | Kind::GitPullRequestUpdate => pull_requests.push(event),
                    Kind::Comment => comments.push(event),
                    kind if RepoStatus::from_kind(kind).is_some() => statuses.push(event),
                    _ => {}
                }
            }

            let mut seen_comments: HashSet<EventId> = comments.iter().map(|e| e.id).collect();
            let mut seen_statuses: HashSet<EventId> = statuses.iter().map(|e| e.id).collect();
            let mut comments_by_root: HashMap<EventId, Vec<Event>> = HashMap::new();
            #[cfg(not(target_arch = "wasm32"))]
            let mut sync_statuses = Vec::new();

            let roots = issues
                .iter()
                .chain(&patches)
                .chain(&pull_requests)
                .map(|e| e.id);

            for filter in Filters::comments_for(roots) {
                for event in client.database().query(filter).await? {
                    if !deletions.is_deleted(&event) && seen_comments.insert(event.id) {
                        comments.push(event);
                    }
                }
            }

            for event in client
                .database()
                .query(Filters::statuses_for(
                    issues
                        .iter()
                        .chain(&patches)
                        .chain(&pull_requests)
                        .map(|e| e.id),
                ))
                .await?
            {
                if !deletions.is_deleted(&event) && seen_statuses.insert(event.id) {
                    statuses.push(event);
                }
            }

            utils::sort_newest_first(&mut issues);
            utils::sort_newest_first(&mut patches);
            utils::sort_newest_first(&mut pull_requests);
            comments.sort_by_key(|comment| comment.created_at);

            let roots: HashSet<EventId> = issues
                .iter()
                .chain(&patches)
                .chain(&pull_requests)
                .map(|event| event.id)
                .collect();

            for comment in comments {
                for tag in comment.tags.iter() {
                    if matches!(tag.kind(), "e" | "E")
                        && let Some(id) = tag.content().and_then(|hex| EventId::from_hex(hex).ok())
                        && roots.contains(&id)
                    {
                        comments_by_root
                            .entry(id)
                            .or_default()
                            .push(comment.clone());
                    }
                }
            }

            let maintainers = announcement
                .as_ref()
                .map(Announcement::effective_maintainers)
                .unwrap_or_default();

            let status_by_root =
                Self::resolve_statuses(&issues, &patches, &pull_requests, &statuses, &maintainers);

            #[cfg(not(target_arch = "wasm32"))]
            if signed_in && let Some(state) = &state {
                let remote_refs: Vec<(String, String)> = state
                    .refs
                    .iter()
                    .map(|git_ref| (git_ref.name.clone(), git_ref.commit.to_string()))
                    .collect();

                for path in checkout_paths.iter().take(MAX_SYNC_CHECKOUTS) {
                    let Ok(repo) = Repo::open(path) else {
                        continue;
                    };

                    sync_statuses.push(CheckoutSyncStatus {
                        path: path.clone(),
                        status: repo.sync_status(&remote_refs),
                    });
                }
            }

            #[cfg(not(target_arch = "wasm32"))]
            {
                Ok::<_, Error>((
                    announcement,
                    state,
                    issues,
                    patches,
                    pull_requests,
                    status_by_root,
                    comments_by_root,
                    sync_statuses,
                ))
            }

            #[cfg(target_arch = "wasm32")]
            {
                Ok::<_, Error>((
                    announcement,
                    state,
                    issues,
                    patches,
                    pull_requests,
                    status_by_root,
                    comments_by_root,
                ))
            }
        });

        let task = cx.spawn(async move |this, cx| {
            let data = match work.await {
                Ok(data) => data,
                Err(e) => {
                    return this.update(cx, |this, cx| {
                        this.last_error = Some(e.to_string());
                        cx.notify();
                    });
                }
            };

            #[cfg(not(target_arch = "wasm32"))]
            let (
                announcement,
                state,
                issues,
                patches,
                pull_requests,
                status_by_root,
                comments_by_root,
                sync_statuses,
            ) = data;

            #[cfg(target_arch = "wasm32")]
            let (
                announcement,
                state,
                issues,
                patches,
                pull_requests,
                status_by_root,
                comments_by_root,
            ) = data;

            this.update(cx, |this, cx| {
                let keep_hint = announcement.is_none() && !this.loaded;
                let first_pass = !this.loaded;

                let state_changed = state
                    .as_ref()
                    .is_some_and(|state| this.head.as_deref() != state.head.as_deref());
                #[cfg(not(target_arch = "wasm32"))]
                let state_changed = state_changed
                    || state
                        .as_ref()
                        .is_some_and(|state| this.state_refs != state.refs);

                #[cfg(not(target_arch = "wasm32"))]
                let sync_changed = this.sync_statuses != sync_statuses;
                #[cfg(not(target_arch = "wasm32"))]
                if sync_changed {
                    this.sync_statuses = sync_statuses;
                    cx.emit(RepoStoreEvent::SyncStatusesChanged);
                }

                let changed = first_pass
                    || (!keep_hint && this.announcement != announcement)
                    || state_changed
                    || this.issues != issues
                    || this.patches != patches
                    || this.pull_requests != pull_requests
                    || this.comments_by_root != comments_by_root
                    || this.status_by_root != status_by_root;

                #[cfg(not(target_arch = "wasm32"))]
                let changed = changed || sync_changed;

                if !keep_hint {
                    this.announcement = announcement;
                }

                if !this.is_private() && !this.remote_subscribed {
                    this.subscribe_remote(cx);
                }

                let relays = this
                    .announcement
                    .as_ref()
                    .map(|a| a.relays.clone())
                    .unwrap_or_default();

                let push_authors = this
                    .announcement
                    .as_ref()
                    .map(Announcement::push_authors)
                    .or_else(|| this.addr.as_ref().map(|addr| vec![addr.public_key()]))
                    .unwrap_or_default();

                this.connect_announced_relays(&relays, &push_authors, cx);

                let maintainers = this
                    .announcement
                    .as_ref()
                    .map(Announcement::effective_maintainers)
                    .unwrap_or_default();

                this.sync_maintainer_relays(&maintainers, cx);

                if let Some(state) = state {
                    this.head = state.head;
                    #[cfg(not(target_arch = "wasm32"))]
                    {
                        this.state_refs = state.refs;
                    }
                }

                this.issues = issues;
                this.patches = patches;
                this.pull_requests = pull_requests;
                this.comments_by_root = comments_by_root;
                this.status_by_root = status_by_root;
                this.loaded = true;

                let roots = this
                    .issues
                    .iter()
                    .chain(&this.patches)
                    .chain(&this.pull_requests)
                    .map(|e| e.id)
                    .collect::<HashSet<EventId>>();

                let new_roots: Vec<EventId> = roots
                    .iter()
                    .filter(|id| !this.root_fetches.contains(id))
                    .copied()
                    .collect();

                if !new_roots.is_empty() {
                    this.root_fetches.extend(new_roots.iter().copied());

                    let mut root_filters = Filters::comments_for(new_roots.clone());
                    root_filters.push(Filters::statuses_for(new_roots.iter().copied()));

                    let announced: Vec<RelayUrl> = this.repo_relays.iter().cloned().collect();
                    let is_private = this.is_private();
                    let backend = Backend::global(cx);

                    backend.update(cx, |backend, cx| {
                        if is_private {
                            backend.subscribe_private_relays(announced, root_filters, cx);
                        } else {
                            backend.subscribe_bootstrap(root_filters.clone(), cx);
                            backend.connect_repo_relays(announced, root_filters, cx);
                        }
                    });
                }

                if changed {
                    cx.notify();
                }
            })?;

            Ok(())
        });

        self.refresh_task = Some(task);
    }

    pub fn status_of(&self, root: &Event) -> RepoStatus {
        self.status_by_root
            .get(&root.id)
            .map(|resolved| resolved.status)
            .unwrap_or(RepoStatus::Open)
    }

    /// The commits the root's status names, merge commit first; empty unless its status event carries them.
    pub fn applied_commits_of(&self, root: &Event) -> &[String] {
        self.status_by_root
            .get(&root.id)
            .map(|resolved| resolved.applied_commits.as_slice())
            .unwrap_or(&[])
    }

    pub fn can_push(&self, user: &PublicKey) -> bool {
        match &self.announcement {
            Some(announcement) => announcement.can_push(user),
            None => self
                .addr
                .as_ref()
                .is_some_and(|addr| addr.public_key() == *user),
        }
    }

    pub fn open_issue(
        &mut self,
        subject: Option<String>,
        content: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        let Some(addr) = self.addr.clone() else {
            return self.action_error("This repository is not published to Nostr yet", cx);
        };

        let builder = GitIssue {
            repository: addr.into(),
            content,
            subject,
            labels: Vec::new(),
        }
        .into_event_builder();

        self.publish(builder, cx)
    }

    pub fn comments_of(&self, root: &EventId) -> impl Iterator<Item = &Event> {
        self.comments_by_root.get(root).into_iter().flatten()
    }

    pub fn comment(&mut self, root: &Event, content: String, cx: &mut Context<Self>) {
        self.reply(root, None, content, cx);
    }

    fn reply(
        &mut self,
        root: &Event,
        parent: Option<&Event>,
        content: String,
        cx: &mut Context<Self>,
    ) {
        let Some(addr) = self.addr.clone() else {
            self.not_announced(cx);
            return;
        };

        let relay_hint = self
            .announcement
            .as_ref()
            .and_then(|a| a.relays.first())
            .cloned();

        let task = self.publish(
            {
                let relay_hint = relay_hint.as_ref();
                let target = |event: &Event| {
                    CommentTarget::event(
                        event.id,
                        event.kind,
                        Some(event.pubkey),
                        relay_hint.cloned().map(Cow::Owned),
                    )
                };

                let root_target = target(root);
                let parent_target = parent.map(target).unwrap_or_else(|| root_target.clone());

                CommentBuilder::new(content, parent_target)
                    .root(root_target)
                    .into_event_builder()
                    .tags([Nip01Tag::coordinate(addr.clone().into())])
            },
            cx,
        );
        self.track_task(task);
    }

    #[expect(clippy::too_many_arguments, reason = "mirrors the PR event")]
    pub fn open_pull_request(
        &mut self,
        subject: Option<String>,
        description: String,
        labels: Vec<String>,
        branch_name: Option<String>,
        patch: String,
        draft: bool,
        merge_base: Option<String>,
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))] push_from: Option<PathBuf>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        self.last_error = None;
        self.last_warning = None;

        let labels = PullRequest::normalize_labels(labels);

        let Some(addr) = self.addr.clone() else {
            self.not_announced(cx);
            return Task::ready(Err(Error::msg(
                "This repository is not published to Nostr yet",
            )));
        };

        let series = PatchSeries::parse(&patch);

        if let Some(oversized) = series.oversized_length() {
            let message = format!(
                "patch too large ({} bytes; NIP-34 suggests keeping each patch under {} bytes)",
                oversized, MAX_PATCH_EVENT_BYTES
            );
            self.last_error = Some(message.clone());
            cx.notify();
            return Task::ready(Err(Error::msg(message)));
        }

        // The tip of the series is its last commit; `git format-patch` orders
        // patches oldest first.
        let Some(current_commit) = series.tip_commit() else {
            let message =
                "Patch must be `git format-patch` output with a `From <commit-id>` header";
            self.last_error = Some(message.into());
            cx.notify();
            return Task::ready(Err(Error::msg(message)));
        };

        let is_private = self.is_private();
        let repo_relays = self
            .announcement
            .as_ref()
            .map(|a| a.relays.clone())
            .unwrap_or_default();

        if is_private && repo_relays.is_empty() {
            return self.action_error("private repository lists no relays", cx);
        }

        let backend = Backend::global(cx);

        #[cfg(not(target_arch = "wasm32"))]
        let (signer, client, user, excluded_private, auth_cache) = {
            let backend = backend.read(cx);
            (
                backend.signer(),
                backend.client(),
                backend.current_user(),
                backend.excluded_private_relays(),
                backend.auth_cache(),
            )
        };

        #[cfg(target_arch = "wasm32")]
        let (signer, client, user, excluded_private) = {
            let backend = backend.read(cx);
            (
                backend.signer(),
                backend.client(),
                backend.current_user(),
                backend.excluded_private_relays(),
            )
        };

        let Some(user) = user else {
            let message = "Sign in to open a pull request";
            self.last_error = Some(message.into());
            cx.notify();
            return Task::ready(Err(Error::msg(message)));
        };

        let author_npub = user.to_bech32().unwrap_or_else(|error| match error {});
        let owner = addr.public_key();
        let euc = self.announcement.as_ref().and_then(|a| a.euc.clone());
        let repo_id = addr.identifier().to_owned();
        #[cfg(not(target_arch = "wasm32"))]
        let base_npub = owner.to_bech32().unwrap_or_else(|error| match error {});

        // GRASP-06 hosting falls back to the settings defaults.
        //
        // That happens when the author has no published grasp list.
        let defaults: Vec<RelayUrl> = if is_private {
            Vec::new()
        } else {
            settings::SettingsStore::global(cx)
                .read(cx)
                .settings()
                .grasp_servers
                .servers()
                .iter()
                .filter_map(|url| RelayUrl::parse(url).ok())
                .collect()
        };

        cx.spawn(async move |this, cx| {
            let root_patch = match Self::publish_patch_series(
                &client,
                &signer,
                &addr,
                owner,
                euc.as_deref(),
                &series,
                "root",
                None,
                is_private.then_some(repo_relays.as_slice()),
                &excluded_private,
            )
            .await
            {
                Ok(event) => event,
                Err(e) => {
                    this.update(cx, |this, cx| {
                        this.last_error = Some(e.to_string());
                        cx.notify();
                    })?;
                    return Err(e);
                }
            };

            // GRASP-08 forbids GRASP-06 hosting on private services and
            // keeps private git data strictly inside the repository's relays.
            let author_targets: Vec<(String, String)> = if is_private {
                Vec::new()
            } else {
                let author_servers = {
                    let query_client = client.clone();
                    let published = cx
                        .spawn_io(async move {
                            user_grasp_list_servers(&query_client, user).await
                        })
                        .await;

                    match published {
                        Ok(published) if !published.is_empty() => published,
                        _ => defaults,
                    }
                };

                let mut targets = Vec::new();
                for server in &author_servers {
                    let Some(base) = grasp_base_url(server) else {
                        continue;
                    };
                    let url = grasp06_prs_url(&base, &author_npub, &repo_id);
                    if !targets.iter().any(|(existing, _)| existing == &url) {
                        targets.push((url, server.to_string()));
                    }
                }
                targets
            };

            #[cfg(not(target_arch = "wasm32"))]
            let base_targets: Vec<(String, String)> = {
                let mut targets = Vec::new();
                for relay in &repo_relays {
                    let Some(base) = grasp_base_url(relay) else {
                        continue;
                    };
                    let url = format!("{base}/{base_npub}/{repo_id}.git");
                    if !targets.iter().any(|(existing, _)| existing == &url) {
                        targets.push((url, relay.to_string()));
                    }
                }
                targets
            };

            let builder = this.update(cx, |this, _cx| {
                let prs_urls: Vec<Url> = author_targets
                    .iter()
                    .filter_map(|(url, _)| Url::parse(url).ok())
                    .collect();

                let base_clone = this
                    .announcement
                    .as_ref()
                    .map(|a| a.clone.clone())
                    .unwrap_or_default();

                let clone = pr_clone_urls(prs_urls, base_clone);

                let builder = GitPullRequest {
                    repository: addr.clone().into(),
                    content: description,
                    subject,
                    labels,
                    branch_name,
                    clone,
                    current_commit,
                    root_patch_event: Some(root_patch.id),
                    merge_base: merge_base
                        .and_then(|hex| hex.parse::<Sha1Hash>().ok()),
                }
                .into_event_builder();

                // The `r` EUC tag lets clients subscribe to all PRs of the repository.
                match this.announcement.as_ref().and_then(|a| a.euc.clone()) {
                    Some(euc) => builder.tag(["r", euc.as_str()]),
                    None => builder,
                }
            })?;

            let event = cx
                .spawn_io({
                    let signer = signer.clone();
                    async move { builder.finalize_async(&signer).await }
                })
                .await?;

            #[cfg(not(target_arch = "wasm32"))]
            if let Some(path) = push_from.as_ref() {
                let tip = current_commit.to_string();
                let reference = format!("refs/nostr/{}", event.id.to_hex());
                let targets: Vec<(String, String)> = author_targets
                    .into_iter()
                    .chain(base_targets)
                    .collect();

                let auth = if is_private {
                    let target_urls: Vec<String> =
                        targets.iter().map(|(url, _)| url.clone()).collect();
                    Some(
                        Backend::build_git_http_auth(&signer, user, &auth_cache, &target_urls)
                            .await?,
                    )
                } else {
                    None
                };

                let (pushed, failures) = cx
                    .background_spawn({
                        let path = path.clone();
                        let tip = tip.clone();
                        let reference = reference.clone();

                        async move {
                            let mut failures = Vec::new();
                            let mut pushed = 0;

                            for (url, label) in &targets {
                                match Repo::open(&path).and_then(|repo| {
                                    repo.push_ref(url, &tip, &reference, auth.as_ref())
                                }) {
                                    Ok(()) => pushed += 1,
                                    Err(e) => failures.push(format!("{label}: {e}")),
                                }
                            }

                            (pushed, failures)
                        }
                    })
                    .await;

                if pushed == 0 {
                    this.update(cx, |this, cx| {
                        this.last_warning = Some(format!(
                            "Pull request published, but the commit could not be pushed to any grasp server ({}); the patch is still the source of truth",
                            failures.join("; ")
                        ));
                        cx.notify();
                    })?;
                }
            }

            let publish_result = if is_private {
                Backend::publish_to_relays(&client, &event, &repo_relays).await
            } else {
                Backend::publish_public(&client, &event, &excluded_private).await
            };

            let pr_event = match publish_result {
                Ok(()) => event,
                Err(e) => {
                    this.update(cx, |this, cx| {
                        this.last_error = Some(e.to_string());
                        cx.notify();
                    })?;
                    return Err(e);
                }
            };

            if draft {
                this.update(cx, |this, cx| {
                    let task = this.set_status(&pr_event, RepoStatus::Draft, &[], cx);
                    this.track_task(task);
                })?;
            }

            Ok(())
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(clippy::too_many_arguments, reason = "mirrors the PR event")]
    pub fn open_pull_request_from_refs(
        &mut self,
        repo_path: PathBuf,
        merge_base: String,
        compare_ref: String,
        subject: Option<String>,
        description: String,
        labels: Vec<String>,
        branch_name: Option<String>,
        draft: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        cx.spawn(async move |this, cx| {
            // Regenerate at submit time so the published patch covers the current tip of the compare branch.
            let patch = cx
                .background_spawn({
                    let repo_path = repo_path.clone();
                    let merge_base = merge_base.clone();
                    let compare_ref = compare_ref.clone();
                    async move {
                        Repo::open(&repo_path)?.format_patch_between(&merge_base, &compare_ref)
                    }
                })
                .await;

            let patch = match patch {
                Ok(patch) if !patch.is_empty() => patch,
                Ok(_) => bail!("No commits between the branches to propose"),
                Err(error) => bail!("Failed to generate the patch: {error}"),
            };

            let (done, finished) = flume::bounded::<Result<(), Error>>(1);
            this.update(cx, |this, cx| {
                let publish = this.open_pull_request(
                    subject,
                    description,
                    labels,
                    branch_name,
                    patch,
                    draft,
                    Some(merge_base),
                    Some(repo_path),
                    cx,
                );

                // The store owns the publish so it outlives the panel that requested it.
                let task = cx.spawn(async move |_this, _cx| {
                    if done.send(publish.await).is_err() {
                        log::debug!("pull request publish finished after its panel closed");
                    }
                    Ok::<(), Error>(())
                });
                this.track_task(task);
            })?;

            finished
                .recv_async()
                .await
                .map_err(|_| anyhow::anyhow!("the pull request publish was dropped"))?
        })
    }

    pub fn update_pull_request(&mut self, root: &Event, patch: String, cx: &mut Context<Self>) {
        self.last_error = None;
        self.last_warning = None;

        let is_private = self.is_private();
        let repo_relays = self
            .announcement
            .as_ref()
            .map(|a| a.relays.clone())
            .unwrap_or_default();

        let backend = Backend::global(cx);
        let (user, client, signer, excluded_private) = {
            let backend = backend.read(cx);
            (
                backend.current_user(),
                backend.client(),
                backend.signer(),
                backend.excluded_private_relays(),
            )
        };

        let Some(user) = user else {
            self.last_error = Some("Sign in to update the pull request".into());
            cx.notify();
            return;
        };

        if user != root.pubkey {
            self.last_error = Some("Only the pull request author can update it".into());
            cx.notify();
            return;
        }

        let series = PatchSeries::parse(&patch);
        if let Some(oversized) = series.oversized_length() {
            self.last_error = Some(format!(
                "patch too large ({} bytes; NIP-34 suggests keeping each patch under {} bytes)",
                oversized, MAX_PATCH_EVENT_BYTES
            ));
            cx.notify();
            return;
        }

        // The tip of the updated PR is the last commit of the series.
        let Some(current_commit) = series.tip_commit() else {
            self.last_error = Some(
                "Patch must be `git format-patch` output with a `From <commit-id>` header".into(),
            );
            cx.notify();
            return;
        };

        // The first revision patch replies to the original root patch, NIP-34:
        // use the PR's `e` tag, or the oldest patch of the linked set.
        let root_patch_id = root.tags.event_ids().next().or_else(|| {
            PullRequest::new(root)
                .patches(self.patches.iter())
                .first()
                .map(|p| p.id)
        });

        let Some(addr) = self.addr.clone() else {
            self.not_announced(cx);
            return;
        };

        let owner = addr.public_key();
        let euc = self.announcement.as_ref().and_then(|a| a.euc.clone());
        let root = root.clone();

        let clone: Vec<Url> = self
            .announcement
            .as_ref()
            .map(|a| a.clone.clone())
            .unwrap_or_default();

        let task: Task<Result<(), Error>> = cx.spawn(async move |this, cx| {
            if let Err(e) = Self::publish_patch_series(
                &client,
                &signer,
                &addr,
                owner,
                euc.as_deref(),
                &series,
                "root-revision",
                root_patch_id,
                is_private.then_some(repo_relays.as_slice()),
                &excluded_private,
            )
            .await
            {
                return this.update(cx, |this, cx| {
                    this.last_error = Some(e.to_string());
                    cx.notify();
                });
            }

            let builder = {
                let builder = GitPullRequestUpdate {
                    repository: addr.clone().into(),
                    pull_request_event: root.id,
                    pull_request_author: root.pubkey,
                    current_commit,
                    clone: clone.clone(),
                    merge_base: None,
                }
                .into_event_builder();

                // The `r` EUC tag lets clients subscribe to all PR updates
                match euc.as_deref() {
                    Some(euc) => builder.tag(["r", euc]),
                    None => builder,
                }
            };

            let publish_result = if is_private {
                Backend::publish_builder_to_relays(&client, &signer, builder, &repo_relays).await
            } else {
                Backend::publish_builder_public(&client, &signer, builder, &excluded_private).await
            };

            if let Err(e) = publish_result {
                return this.update(cx, |this, cx| {
                    this.last_error = Some(e.to_string());
                    cx.notify();
                });
            }

            Ok(())
        });

        self.track_task(task);
    }

    /// Publishes `status` for `root`; an Applied status names the commits the patch was applied as, oldest first.
    pub fn set_status(
        &mut self,
        root: &Event,
        status: RepoStatus,
        applied_commits: &[String],
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        self.last_error = None;

        let Some(addr) = self.addr.clone() else {
            return self.action_error("This repository is not published to Nostr yet", cx);
        };

        let backend = Backend::global(cx);
        let Some(user) = backend.read(cx).current_user() else {
            return self.action_error("Sign in to change the status", cx);
        };

        if !self.may_set_status(&user, root) {
            return self.action_error("Only the author or a maintainer can change the status", cx);
        }

        // NIP-34 commit ids are SHA-1.
        let applied_commits: Vec<Sha1Hash> = applied_commits
            .iter()
            .filter_map(|commit| match commit.parse::<Sha1Hash>() {
                Ok(commit) => Some(commit),
                Err(_) => {
                    log::warn!("status event cannot name commit id {commit}");
                    None
                }
            })
            .collect();

        let mut builder = status.event_builder(root, &addr, &applied_commits);
        if let Some(previous_at) = self
            .status_by_root
            .get(&root.id)
            .and_then(|resolved| resolved.created_at)
        {
            let now = Timestamp::now();
            if now <= previous_at
                && previous_at.as_secs() - now.as_secs() < MAX_STATUS_CLOCK_BUMP_SECS
            {
                builder = builder.custom_created_at(Timestamp::from(previous_at.as_secs() + 1));
            }
        }

        self.publish(builder, cx)
    }

    /// Whether `user` is the root author or a repository maintainer, who may change a root's status.
    fn may_set_status(&self, user: &PublicKey, root: &Event) -> bool {
        let maintainers = self
            .announcement
            .as_ref()
            .map(Announcement::effective_maintainers)
            .unwrap_or_default();
        *user == root.pubkey || maintainers.contains(user)
    }

    /// Whether the signed-in user may publish a status for `root`.
    pub fn can_set_status(&self, root: &Event, cx: &App) -> bool {
        self.addr.is_some()
            && Backend::global(cx)
                .read(cx)
                .current_user()
                .is_some_and(|user| self.may_set_status(&user, root))
    }

    fn action_announcement(&self, cx: &App) -> Option<Announcement> {
        let addr = self.addr.as_ref()?;
        self.announcement.clone().or_else(|| {
            let repo_list = RepoListStore::global(cx);
            repo_list
                .read(cx)
                .announcements
                .iter()
                .find(|announcement| announcement.addr() == *addr)
                .cloned()
        })
    }

    /// Inspects per-grasp-server announcement freshness without re-publishing.
    pub fn check_announcement_freshness(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<AnnouncementFreshness, Error>> {
        if self.checking_announcement_freshness {
            return Task::ready(Err(anyhow::anyhow!(
                "An announcement freshness check is already in progress"
            )));
        }

        let Some(addr) = self.addr.clone() else {
            return Task::ready(Err(anyhow::anyhow!(
                "This repository is not published to Nostr yet"
            )));
        };

        let announcement = self.action_announcement(cx);
        let hint_relays = announcement
            .as_ref()
            .map(|item| item.relays.clone())
            .unwrap_or_default();
        let is_private = announcement.as_ref().is_some_and(|item| item.private);

        self.checking_announcement_freshness = true;
        self.announcement_freshness_error = None;
        cx.notify();

        let backend = Backend::global(cx);
        let inspect = backend.update(cx, |backend, cx| {
            backend.inspect_announcement_freshness(addr, hint_relays, is_private, cx)
        });

        cx.spawn(async move |this, cx| {
            let guard = cx.on_drop(&this, |this, cx| {
                this.checking_announcement_freshness = false;
                cx.notify();
            });
            let result = inspect.await;

            this.update(cx, |this, cx| {
                this.checking_announcement_freshness = false;

                match &result {
                    Ok(freshness) => {
                        let changed = this.announcement.as_ref().map(|item| item.event_id)
                            != Some(freshness.announcement.event_id);
                        this.announcement_freshness = Some(freshness.clone());
                        this.announcement_freshness_error = None;
                        if changed {
                            this.refresh(cx);
                        }
                    }
                    Err(error) => {
                        this.announcement_freshness_error = Some(error.to_string());
                    }
                }

                cx.notify();
            })?;

            guard.abort();
            result
        })
    }

    /// Reconciles this repository's announcement across its relays and refreshes local state.
    pub fn sync_announcement(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<AnnouncementSyncOutcome, Error>> {
        if self.syncing_announcement {
            return Task::ready(Err(anyhow::anyhow!(
                "An announcement sync is already in progress"
            )));
        }

        let Some(addr) = self.addr.clone() else {
            return self.action_error("This repository is not published to Nostr yet", cx);
        };

        let announcement = self.action_announcement(cx);
        let hint_relays = announcement
            .as_ref()
            .map(|item| item.relays.clone())
            .unwrap_or_default();
        let is_private = announcement.as_ref().is_some_and(|item| item.private);

        self.syncing_announcement = true;
        self.last_error = None;
        cx.notify();

        let backend = Backend::global(cx);
        let sync = backend.update(cx, |backend, cx| {
            backend.reconcile_announcement(addr, hint_relays, is_private, cx)
        });

        cx.spawn(async move |this, cx| {
            let guard = cx.on_drop(&this, |this, cx| {
                this.syncing_announcement = false;
                cx.notify();
            });
            let result = sync.await;

            this.update(cx, |this, cx| {
                this.syncing_announcement = false;

                match &result {
                    Ok(outcome) => {
                        this.last_error = None;
                        this.announcement_freshness = Some(outcome.freshness());
                        this.announcement_freshness_error = None;
                        this.refresh(cx);
                    }
                    Err(error) => {
                        this.last_error = Some(format!("Announcement sync failed: {error}"));
                    }
                }

                cx.notify();
            })?;

            guard.abort();
            result
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn push_repository(&mut self, cx: &mut Context<Self>) -> Task<Result<(), Error>> {
        if self.pushing {
            return Task::ready(Err(anyhow::anyhow!(
                "A push to this repository is already in progress"
            )));
        }
        let Some(announcement) = self.action_announcement(cx) else {
            return self.action_error("Repository announcement is not loaded yet", cx);
        };

        let backend = Backend::global(cx);
        let push = backend.update(cx, |backend, cx| backend.push_repository(announcement, cx));

        self.run_push(push, cx)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Republishes the mirror and deletes grasp refs the mirror does not have.
    pub fn reset_repository(&mut self, cx: &mut Context<Self>) -> Task<Result<(), Error>> {
        if self.pushing {
            return Task::ready(Err(anyhow::anyhow!(
                "A push to this repository is already in progress"
            )));
        }

        let Some(announcement) = self.action_announcement(cx) else {
            return self.action_error("Repository announcement is not loaded yet", cx);
        };

        let backend = Backend::global(cx);
        let push = backend.update(cx, |backend, cx| backend.reset_repository(announcement, cx));

        self.run_push(push, cx)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn push_checkout_commit(
        &mut self,
        path: PathBuf,
        commit: String,
        force: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        if self.pushing {
            return Task::ready(Err(anyhow::anyhow!(
                "A push to this repository is already in progress"
            )));
        }

        if self.addr.is_none() {
            return self.action_error("This repository is not published to Nostr yet", cx);
        }

        let Some(announcement) = self.action_announcement(cx) else {
            return self.action_error("Repository announcement is not loaded yet", cx);
        };

        // The state event's `HEAD` stays the announced default branch.
        let head = self.head.clone();
        let backend = Backend::global(cx);

        let push = backend.update(cx, |backend, cx| {
            backend.push_checkout_commit(announcement, path.clone(), head, commit, force, cx)
        });

        self.run_push(push, cx)
    }

    fn track_task(&mut self, task: Task<Result<(), Error>>) {
        self.tasks.retain(|task| !task.is_ready());
        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn run_push(
        &mut self,
        push: Task<Result<PushOutcome, Error>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        self.pushing = true;
        self.last_error = None;
        self.last_push_warning = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            // Cancellation releases the busy flag too, not only completion.
            let guard = cx.on_drop(&this, |this, cx| {
                this.pushing = false;
                cx.notify();
            });
            let result = push.await;

            this.update(cx, |this, cx| {
                this.pushing = false;

                match &result {
                    Ok(outcome) => {
                        this.last_error = None;
                        this.last_push_warning = outcome.partial_warning();
                        if let Some(sync) = &outcome.announcement_sync {
                            this.announcement_freshness = Some(sync.freshness());
                            this.announcement_freshness_error = None;
                        }
                        this.refresh(cx);
                    }
                    Err(e) => {
                        this.last_error = Some(format!("Push failed: {e}"));
                        this.last_push_warning = None;
                    }
                }

                cx.notify();
            })?;

            guard.abort();
            result.map(|_| ())
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Commit ids missing on Nostr, mapped to their checkout; restricted to `checkout` if known.
    pub fn ahead_commits(&self, checkout: Option<&Path>) -> HashMap<String, PathBuf> {
        let selected: Vec<&CheckoutSyncStatus> = match checkout.and_then(|path| {
            self.sync_statuses
                .iter()
                .find(|status| status.path.as_path() == path)
        }) {
            Some(status) => vec![status],
            None => self.sync_statuses.iter().collect(),
        };

        let mut commits = HashMap::new();

        for status in selected {
            if status.status.head.is_none() {
                continue;
            }
            for id in &status.status.ahead_commits {
                commits
                    .entry(id.clone())
                    .or_insert_with(|| status.path.clone());
            }
        }

        commits
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Diverged HEAD commits requiring a force push, mapped to `(checkout path, branch name)`.
    pub fn diverged_heads(&self, checkout: Option<&Path>) -> HashMap<String, (PathBuf, String)> {
        let selected: Vec<&CheckoutSyncStatus> = match checkout.and_then(|path| {
            self.sync_statuses
                .iter()
                .find(|status| status.path.as_path() == path)
        }) {
            Some(status) => vec![status],
            None => self.sync_statuses.iter().collect(),
        };

        let mut commits = HashMap::new();

        for status in selected {
            let (Some(branch), Some(head)) = (
                status.status.head.as_ref(),
                status.status.diverged_head.as_ref(),
            ) else {
                continue;
            };
            commits
                .entry(head.clone())
                .or_insert_with(|| (status.path.clone(), branch.clone()));
        }

        commits
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Re-reads the checkouts every three minutes; commits can land on disk without an event.
    fn start_sync_poll(&mut self, cx: &mut Context<Self>) {
        if self.sync_poll.is_some() {
            return;
        }

        self.sync_poll = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(SYNC_POLL).await;
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        }));
    }

    pub fn delete_repository(&mut self, cx: &mut Context<Self>) -> Task<Result<(), Error>> {
        let Some(addr) = self.addr.clone() else {
            return self.action_error("This repository is not published to Nostr yet", cx);
        };
        self.last_error = None;

        let backend = Backend::global(cx);
        let delete = backend.update(cx, |backend, cx| backend.delete_repository(addr, cx));

        cx.spawn(async move |this, cx| {
            let result = delete.await;
            this.update(cx, |this, cx| {
                if let Err(e) = &result {
                    this.last_error = Some(format!("Delete failed: {e}"));
                }
                cx.notify();
            })?;
            result
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    // A user-chosen folder outside the cache; remembered as a checkout.
    pub fn clone_to_folder(
        &mut self,
        destination: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        if self.cloning {
            return Task::ready(Err(anyhow::anyhow!(
                "A clone of this repository is already in progress"
            )));
        }

        let Some(addr) = self.addr.clone() else {
            return self.action_error("This repository is not published to Nostr yet", cx);
        };

        let Some(announcement) = self.action_announcement(cx) else {
            return self.action_error("Repository announcement is not loaded yet", cx);
        };

        let clone_urls = announcement.clone.clone();
        let is_private = announcement.private;

        let auth_task = is_private.then(|| {
            let backend = Backend::global(cx);
            let url_strings: Vec<String> = clone_urls.iter().map(ToString::to_string).collect();
            backend.read(cx).git_http_auth(url_strings, cx)
        });

        self.cloning = true;
        self.last_error = None;
        cx.notify();

        cx.spawn(async move |this, cx| {
            // Cancellation releases the busy flag too, not only completion.
            let guard = cx.on_drop(&this, |this, cx| {
                this.cloning = false;
                cx.notify();
            });

            let result = async {
                let auth = match auth_task {
                    Some(task) => Some(task.await?),
                    None => None,
                };
                let destination = destination.clone();
                // gix handles are not `Send` and must not cross the spawn boundary.
                cx.background_spawn(async move {
                    let repo = Repo::clone(&clone_urls, &destination, auth.as_ref())?;
                    if is_private {
                        repo.set_nostr_private(true)?;
                    }
                    Ok::<_, Error>(())
                })
                .await
            }
            .await;

            this.update(cx, |this, cx| {
                this.cloning = false;

                match &result {
                    Ok(()) => {
                        let checkouts = CheckoutsStore::global(cx);
                        checkouts.update(cx, |store, cx| {
                            store.record(destination.clone(), addr.clone(), cx);
                        });
                    }
                    Err(e) => {
                        this.last_error = Some(format!("Failed to clone: {e}"));
                    }
                }

                cx.notify();
            })?;

            guard.abort();
            result
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Applies `source` to `checkout` on `branch` (if given), restoring the prior branch on failure.
    pub fn apply_patch_to_checkout(
        checkout: &Path,
        branch: Option<&str>,
        source: &PatchSource,
    ) -> Result<AppliedPatch, Error> {
        let patch = match source {
            PatchSource::Mbox(patch) => Cow::Borrowed(patch.as_str()),
            PatchSource::Range {
                repo_path,
                base,
                tip,
            } => Cow::Owned(
                Repo::open(repo_path)
                    .context("failed to open repository for patch formatting")?
                    .format_patch_between(base, tip)?,
            ),
        };

        let repo = Repo::open(checkout)
            .with_context(|| format!("failed to open checkout at {}", checkout.display()))?;
        repo.check_clean_worktree()?;

        let original_branch = repo.current_branch();
        let switched_branch = match branch {
            Some(target) if original_branch.as_deref() != Some(target) => {
                repo.checkout_branch(target)?;
                true
            }
            _ => false,
        };

        match repo.apply_patch(&patch) {
            Ok(commits) => Ok(AppliedPatch {
                checkout: checkout.to_path_buf(),
                branch: repo.current_branch(),
                commits,
            }),
            Err(error) => {
                if switched_branch
                    && let Some(previous) = original_branch.as_deref()
                    && let Err(restore_error) = repo.checkout_branch(previous)
                {
                    return Err(anyhow::anyhow!(
                        "{error} (also failed to restore branch {previous}: {restore_error})"
                    ));
                }
                Err(error)
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Applies `source` to a local checkout on a background thread and refreshes checkout status.
    pub fn apply_patch(
        &mut self,
        checkout: PathBuf,
        branch: Option<String>,
        source: PatchSource,
        cx: &mut Context<Self>,
    ) -> Task<Result<AppliedPatch, Error>> {
        if self.applying_patch {
            return Task::ready(Err(anyhow::anyhow!(
                "A patch is already being applied to this repository"
            )));
        }

        self.applying_patch = true;
        cx.notify();

        let addr = self.addr.clone();

        cx.spawn(async move |this, cx| {
            // Cancellation releases the busy flag too, not only completion.
            let guard = cx.on_drop(&this, |this, cx| {
                this.applying_patch = false;
                cx.notify();
            });

            let result = cx
                .background_spawn(async move {
                    Self::apply_patch_to_checkout(&checkout, branch.as_deref(), &source)
                })
                .await;

            this.update(cx, |this, cx| {
                this.applying_patch = false;

                if let Ok(applied) = &result {
                    if let Some(addr) = addr {
                        let checkouts = CheckoutsStore::global(cx);
                        checkouts.update(cx, |store, cx| {
                            store.record(applied.checkout.clone(), addr, cx);
                        });
                    }
                    cx.emit(RepoStoreEvent::PatchApplied {
                        checkout: applied.checkout.clone(),
                    });
                    this.refresh(cx);
                }

                cx.notify();
            })?;

            guard.abort();
            result
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Resolves the checkout spec for pull request root `pr_id` from loaded store state.
    pub fn pr_checkout_spec(&self, pr_id: EventId) -> Option<PrCheckoutSpec> {
        let root = self
            .pull_requests
            .iter()
            .find(|event| event.kind == Kind::GitPullRequest && event.id == pr_id)?;

        Some(PrCheckoutSpec::from_events(
            root,
            &self.pull_requests,
            &self.patches,
            self.announcement.as_ref(),
            self.head.as_deref(),
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Inspects local checkouts and any existing cached mirror for a worktree on `branch`.
    pub fn inspect_pr_worktree_blocking(
        addr: &RepoAddr,
        branch: &str,
        local_candidates: &[PathBuf],
    ) -> Option<PrWorktree> {
        let cache = GitCache::try_global();
        let cache_root_canon = cache.map(|cache| {
            cache
                .root()
                .canonicalize()
                .unwrap_or_else(|_| cache.root().to_path_buf())
        });
        let mut seen_bases: HashSet<PathBuf> = HashSet::new();

        for candidate in local_candidates {
            if !candidate.is_dir() {
                continue;
            }

            let Ok(repo) = Repo::open(candidate) else {
                continue;
            };

            let base_path = repo
                .main_worktree_path()
                .ok()
                .flatten()
                .unwrap_or_else(|| candidate.clone());

            let base_canon = base_path
                .canonicalize()
                .unwrap_or_else(|_| base_path.clone());

            if !seen_bases.insert(base_canon.clone()) {
                continue;
            }

            let mirror_backed = cache_root_canon
                .as_ref()
                .is_some_and(|root| base_canon.starts_with(root));

            if let Ok(Some(worktree)) = repo.worktree_for_branch(branch)
                && !worktree.prunable
                && worktree.path.is_dir()
                && let Ok(wt_repo) = Repo::open(&worktree.path)
            {
                return Some(PrWorktree {
                    path: worktree.path,
                    base_repo: base_path,
                    branch: branch.to_owned(),
                    head: wt_repo.head().or(worktree.head),
                    mirror_backed,
                    is_main: worktree.is_main,
                    dirty: wt_repo.is_dirty(),
                });
            }
        }

        if let Some(cache) = cache
            && let Ok(Some(mirror)) = cache.open(addr)
        {
            let base_path = cache.repo_path(addr);
            let base_canon = base_path
                .canonicalize()
                .unwrap_or_else(|_| base_path.clone());

            if seen_bases.insert(base_canon)
                && let Ok(Some(worktree)) = mirror.worktree_for_branch(branch)
                && !worktree.prunable
                && worktree.path.is_dir()
                && let Ok(wt_repo) = Repo::open(&worktree.path)
            {
                return Some(PrWorktree {
                    path: worktree.path,
                    base_repo: base_path,
                    branch: branch.to_owned(),
                    head: wt_repo.head().or(worktree.head),
                    mirror_backed: true,
                    is_main: worktree.is_main,
                    dirty: wt_repo.is_dirty(),
                });
            }
        }

        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Checks out or updates a pull request into a linked worktree, preferring `base_repo_override` over the cached mirror.
    pub fn checkout_pr_worktree_blocking(
        addr: &RepoAddr,
        spec: &PrCheckoutSpec,
        base_repo_override: Option<&Path>,
        worktree_path_override: Option<&Path>,
        update: bool,
        auth: Option<&GitHttpAuth>,
    ) -> Result<PrWorktree, Error> {
        let (base_repo, base_repo_path, mirror_backed) = match base_repo_override {
            Some(path) => {
                let opened = Repo::open(path)
                    .with_context(|| format!("failed to open repository at {}", path.display()))?;

                let main_path = opened
                    .main_worktree_path()?
                    .unwrap_or_else(|| path.to_path_buf());

                let repo = if main_path != path {
                    Repo::open(&main_path)?
                } else {
                    opened
                };

                (repo, main_path, false)
            }
            None => {
                let cache = GitCache::global();
                let repo = cache.ensure_clone(addr, &spec.clone_urls, auth)?;
                (repo, cache.repo_path(addr), true)
            }
        };

        if let Err(error) = base_repo.prune_worktrees() {
            log::warn!("failed to prune stale worktrees: {error:#}");
        }

        let existing = base_repo
            .worktree_for_branch(&spec.branch)?
            .filter(|worktree| !worktree.prunable && worktree.path.is_dir());

        if let Some(worktree) = existing.as_ref()
            && !update
        {
            let wt_repo = Repo::open(&worktree.path)?;
            return Ok(PrWorktree {
                path: worktree.path.clone(),
                base_repo: base_repo_path,
                branch: spec.branch.clone(),
                head: wt_repo.head().or_else(|| worktree.head.clone()),
                mirror_backed,
                is_main: worktree.is_main,
                dirty: wt_repo.is_dirty(),
            });
        }

        let target_path = worktree_path_override
            .map(Path::to_path_buf)
            .unwrap_or_else(|| GitCache::global().pr_worktree_path(addr, &spec.branch));

        let event_id_hexes: Vec<String> = [spec.latest_event_id, Some(spec.pr_id)]
            .into_iter()
            .flatten()
            .map(|id| id.to_hex())
            .collect();
        let event_ids: Vec<&str> = event_id_hexes.iter().map(String::as_str).collect();

        let mut checked_out_path: Option<PathBuf> = None;

        if let Some(tip) = spec.tip.as_deref() {
            match base_repo.fetch_pr_commit(
                tip,
                &event_ids,
                &spec.clone_urls,
                spec.source_branch.as_deref(),
                auth,
            ) {
                Ok(resolved_tip) => {
                    if let Some(worktree) = existing.as_ref() {
                        Repo::update_worktree_branch(&worktree.path, &spec.branch, &resolved_tip)?;
                        checked_out_path = Some(worktree.path.clone());
                    } else {
                        base_repo.add_worktree(&spec.branch, &target_path, &resolved_tip)?;
                        checked_out_path = Some(target_path.clone());
                    }
                }
                Err(fetch_error) => {
                    if spec.patch.is_some() {
                        log::warn!(
                            "failed to fetch commit {tip} for {}, falling back to patch series: {fetch_error:#}",
                            spec.branch
                        );
                    } else {
                        return Err(fetch_error);
                    }
                }
            }
        }

        if checked_out_path.is_none() {
            let Some(patch) = spec.patch.as_deref() else {
                bail!("pull request has neither a commit nor patches to check out");
            };

            let base_commit = spec
                .merge_base
                .as_deref()
                .and_then(|commit| base_repo.resolve(commit).ok())
                .or_else(|| {
                    spec.default_branch.as_deref().and_then(|branch| {
                        let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
                        base_repo
                            .resolve(&format!("refs/heads/{branch}"))
                            .ok()
                            .or_else(|| {
                                base_repo
                                    .resolve(&format!("refs/remotes/origin/{branch}"))
                                    .ok()
                            })
                    })
                })
                .or_else(|| base_repo.head())
                .context("cannot determine a base commit to apply pull request patches")?;

            if let Some(worktree) = existing.as_ref() {
                let wt_repo = Repo::open(&worktree.path)?;
                wt_repo.check_clean_worktree()?;
                let prior_head = wt_repo.head();

                Repo::update_worktree_branch(&worktree.path, &spec.branch, &base_commit)?;
                let apply_result =
                    Repo::open(&worktree.path).and_then(|wt_repo| wt_repo.apply_patch(patch));

                match apply_result {
                    Ok(_) => checked_out_path = Some(worktree.path.clone()),
                    Err(error) => {
                        if let Some(prior_head) = prior_head.as_deref()
                            && let Err(restore_error) = Repo::update_worktree_branch(
                                &worktree.path,
                                &spec.branch,
                                prior_head,
                            )
                        {
                            return Err(anyhow::anyhow!(
                                "{error} (also failed to restore {}: {restore_error})",
                                spec.branch
                            ));
                        }
                        return Err(error);
                    }
                }
            } else {
                let prior_branch_oid = base_repo
                    .resolve(&format!("refs/heads/{}", spec.branch))
                    .ok();
                base_repo.add_worktree(&spec.branch, &target_path, &base_commit)?;
                let apply_result =
                    Repo::open(&target_path).and_then(|wt_repo| wt_repo.apply_patch(patch));

                match apply_result {
                    Ok(_) => checked_out_path = Some(target_path.clone()),
                    Err(error) => {
                        if let Some(prior_oid) = prior_branch_oid.as_deref() {
                            if let Err(cleanup_error) =
                                base_repo.remove_worktree(&target_path, None, true)
                            {
                                log::warn!(
                                    "failed to clean up worktree {} after patch failure: {cleanup_error:#}",
                                    target_path.display()
                                );
                            } else if let Err(restore_error) =
                                base_repo.force_branch_ref(&spec.branch, prior_oid)
                            {
                                log::warn!(
                                    "failed to restore branch {} after patch failure: {restore_error:#}",
                                    spec.branch
                                );
                            }
                        } else if let Err(cleanup_error) =
                            base_repo.remove_worktree(&target_path, Some(&spec.branch), true)
                        {
                            log::warn!(
                                "failed to clean up worktree {} after patch failure: {cleanup_error:#}",
                                target_path.display()
                            );
                        }
                        return Err(error);
                    }
                }
            }
        }

        let final_path =
            checked_out_path.context("pull request checkout did not produce a worktree")?;
        let wt_repo = Repo::open(&final_path)?;

        Ok(PrWorktree {
            path: final_path,
            base_repo: base_repo_path,
            branch: spec.branch.clone(),
            head: wt_repo.head(),
            mirror_backed,
            is_main: existing.as_ref().is_some_and(|worktree| worktree.is_main),
            dirty: wt_repo.is_dirty(),
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Inspects disk asynchronously for an existing worktree for pull request `pr_id`.
    pub fn inspect_pr_worktree(&self, pr_id: EventId, cx: &App) -> Task<Option<PrWorktree>> {
        let Some(addr) = self.addr.clone() else {
            return Task::ready(None);
        };
        let Some(spec) = self.pr_checkout_spec(pr_id) else {
            return Task::ready(None);
        };

        let mut local_candidates = Vec::new();
        if let Some(path) = &self.path {
            local_candidates.push(path.clone());
        }
        if let Some(checkouts) = CheckoutsStore::try_global(cx) {
            local_candidates.extend(checkouts.read(cx).associations_of(&addr));
        }

        cx.background_executor().spawn(async move {
            Self::inspect_pr_worktree_blocking(&addr, &spec.branch, &local_candidates)
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Checks out or updates pull request `pr_id` into a linked worktree on a background thread.
    pub fn checkout_pr_worktree(
        &mut self,
        pr_id: EventId,
        update: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<PrWorktree, Error>> {
        if self.checking_out_pr {
            return Task::ready(Err(anyhow::anyhow!(
                "A pull request worktree operation is already in progress"
            )));
        }

        let Some(addr) = self.addr.clone() else {
            return Task::ready(Err(anyhow::anyhow!(
                "This repository is not published to Nostr yet"
            )));
        };

        let Some(spec) = self.pr_checkout_spec(pr_id) else {
            return Task::ready(Err(anyhow::anyhow!("Pull request not found")));
        };

        let mut local_candidates = Vec::new();
        if let Some(path) = &self.path {
            local_candidates.push(path.clone());
        }

        if let Some(checkouts) = CheckoutsStore::try_global(cx) {
            local_candidates.extend(checkouts.read(cx).associations_of(&addr));
        }
        let base_repo = local_candidates.into_iter().find(|path| path.is_dir());

        let auth_task = self.is_private().then(|| {
            let backend = Backend::global(cx);
            let url_strings: Vec<String> =
                spec.clone_urls.iter().map(ToString::to_string).collect();
            backend.read(cx).git_http_auth(url_strings, cx)
        });

        self.checking_out_pr = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let guard = cx.on_drop(&this, |this, cx| {
                this.checking_out_pr = false;
                cx.notify();
            });

            let result = async {
                let auth = match auth_task {
                    Some(task) => Some(task.await?),
                    None => None,
                };
                cx.background_spawn(async move {
                    Self::checkout_pr_worktree_blocking(
                        &addr,
                        &spec,
                        base_repo.as_deref(),
                        None,
                        update,
                        auth.as_ref(),
                    )
                })
                .await
            }
            .await;

            this.update(cx, |this, cx| {
                this.checking_out_pr = false;

                if result.is_ok() {
                    cx.emit(RepoStoreEvent::PrWorktreeChanged { pr_id });
                }

                cx.notify();
            })?;

            guard.abort();
            result
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Removes a linked pull request worktree on a background thread and deletes its `pr/` branch.
    pub fn remove_pr_worktree(
        &mut self,
        pr_id: EventId,
        worktree: PrWorktree,
        force: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        if self.checking_out_pr {
            return Task::ready(Err(anyhow::anyhow!(
                "A pull request worktree operation is already in progress"
            )));
        }

        self.checking_out_pr = true;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let guard = cx.on_drop(&this, |this, cx| {
                this.checking_out_pr = false;
                cx.notify();
            });

            let result = cx
                .background_spawn(async move {
                    Repo::open(&worktree.base_repo)?.remove_worktree(
                        &worktree.path,
                        Some(&worktree.branch),
                        force,
                    )
                })
                .await;

            this.update(cx, |this, cx| {
                this.checking_out_pr = false;

                if result.is_ok() {
                    cx.emit(RepoStoreEvent::PrWorktreeChanged { pr_id });
                }

                cx.notify();
            })?;

            guard.abort();
            result
        })
    }

    fn not_announced(&mut self, cx: &mut Context<Self>) {
        self.last_error = Some("This repository is not published to Nostr yet".into());
        cx.notify();
    }

    fn action_error<T: 'static>(
        &mut self,
        message: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<T, Error>> {
        let message = message.into();
        self.last_error = Some(message.clone());
        cx.notify();

        Task::ready(Err(anyhow::anyhow!("{message}")))
    }

    /// Publish an event to the repository's relays; the task fails when it is not accepted and the store records the error.
    fn publish(
        &mut self,
        builder: EventBuilder,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), Error>> {
        self.last_error = None;

        let is_private = self.is_private();
        let repo_relays = self
            .announcement
            .as_ref()
            .map(|announcement| announcement.relays.clone())
            .unwrap_or_default();

        let backend = Backend::global(cx);
        let (client, signer, excluded_private) = {
            let backend = backend.read(cx);
            (
                backend.client(),
                backend.signer(),
                backend.excluded_private_relays(),
            )
        };

        cx.spawn(async move |this, cx| {
            let result = if is_private {
                Backend::publish_builder_to_relays(&client, &signer, builder, &repo_relays).await
            } else {
                Backend::publish_builder_public(&client, &signer, builder, &excluded_private).await
            };

            match result {
                Ok(event) => {
                    if let Err(error) = client.database().save_event(&event).await {
                        log::warn!("failed to cache published event {}: {error}", event.id);
                    }
                    this.update(cx, |this, cx| {
                        this.refresh(cx);
                    })?;
                    Ok(())
                }
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.last_error = Some(error.to_string());
                        cx.notify();
                    })?;
                    Err(error)
                }
            }
        })
    }

    fn resolve_statuses(
        issues: &[Event],
        patches: &[Event],
        pull_requests: &[Event],
        statuses: &[Event],
        maintainers: &[PublicKey],
    ) -> HashMap<EventId, ResolvedStatus> {
        let mut by_root: HashMap<EventId, Vec<&Event>> = HashMap::new();
        for event in statuses {
            for tag in event.tags.iter() {
                if matches!(tag.kind(), "e" | "E")
                    && let Some(id) = tag.content().and_then(|hex| EventId::from_hex(hex).ok())
                {
                    by_root.entry(id).or_default().push(event);
                }
            }
        }

        issues
            .iter()
            .chain(patches)
            .chain(pull_requests)
            .map(|root| {
                let events = by_root.get(&root.id).map(Vec::as_slice).unwrap_or(&[]);
                let latest = RepoStatus::latest(events.iter().copied(), &root.pubkey, maintainers);
                (
                    root.id,
                    ResolvedStatus {
                        status: latest
                            .and_then(|event| RepoStatus::from_kind(event.kind))
                            .unwrap_or(RepoStatus::Open),
                        applied_commits: latest
                            .map(|event| event.applied_commits())
                            .unwrap_or_default(),
                        created_at: latest.map(|event| event.created_at),
                    },
                )
            })
            .collect()
    }

    /// Publish a patch series as a sequence of `git/patch` events.
    #[expect(clippy::too_many_arguments, reason = "independent inputs")]
    async fn publish_patch_series<S>(
        client: &Client,
        signer: &S,
        addr: &RepoAddr,
        owner: PublicKey,
        euc: Option<&str>,
        series: &PatchSeries,
        first_marker: &str,
        reply_to: Option<EventId>,
        target_relays: Option<&[RelayUrl]>,
        excluded_private: &HashSet<RelayUrl>,
    ) -> Result<Event, Error>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + ?Sized,
    {
        let mut root: Option<Event> = None;
        let mut previous = reply_to;

        for (ix, part) in series.parts.iter().enumerate() {
            let Some(commit) = series.commit_of(ix) else {
                return Err(anyhow::anyhow!(
                    "patch {} of the series has no `From <commit-id>` header",
                    ix + 1
                ));
            };

            let mut tags = TagsMut::new();
            tags.push(Nip01Tag::coordinate(addr.clone().into()));
            tags.push(Nip01Tag::public_key(owner));

            if ix == 0 {
                tags.push(["t", first_marker]);
                if let Some(root_id) = reply_to {
                    tags.push(["e", &root_id.to_hex(), "", "reply"]);
                }
            } else if let Some(previous) = previous {
                tags.push(["e", &previous.to_hex(), "", "reply"]);
            }

            if let Some(euc) = euc {
                tags.push(["r", euc]);
            }

            tags.push(["commit", commit]);
            tags.push(["r", commit]);

            let builder = EventBuilder::new(Kind::GitPatch)
                .content(part.clone())
                .tags(tags.freeze());

            let event = match target_relays {
                Some(relays) => {
                    Backend::publish_builder_to_relays(client, signer, builder, relays).await?
                }
                None => {
                    Backend::publish_builder_public(client, signer, builder, excluded_private)
                        .await?
                }
            };

            if root.is_none() {
                root = Some(event.clone());
            }

            previous = Some(event.id);
        }

        root.ok_or_else(|| anyhow::anyhow!("patch series is empty"))
    }
}
