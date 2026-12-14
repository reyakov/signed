#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Error;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyView, App, AppContext as _, Context, ElementId, Entity, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    StyleRefinement, Styled as _, Subscription, Task, WeakEntity, Window, div, px,
};
#[cfg(not(target_arch = "wasm32"))]
use gpui::{PathPromptOptions, SystemNotification};
use metadata::ProfileDirectory;
use nostr::prelude::PublicKey;
#[cfg(not(target_arch = "wasm32"))]
use nostr::prelude::Url;
#[cfg(not(target_arch = "wasm32"))]
use settings::SettingsStore;
use signed_core::{Announcement, RepoAddr};
#[cfg(not(target_arch = "wasm32"))]
use signed_git::Repo;
use signed_git::{FileCommit, GitCache};
#[cfg(not(target_arch = "wasm32"))]
use signed_state::BackendEvent;
use signed_state::{Backend, RefreshGate, RefreshRequest, RepoListStore, RepoStore};
#[cfg(not(target_arch = "wasm32"))]
use signed_state::{
    CheckoutsStore, LocalReposStore, Nip34Binding, Nip34Kind, PushStepStatus, RepoStoreEvent,
};
use ui::alert::{Alert, AlertSeverity};
use ui::avatar::Avatar;
use ui::badge::Badge;
use ui::button::{Button, ButtonVariant};
use ui::clipboard::CopyRow;
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::dropdown_menu::DropdownMenu;
use ui::icons::{Icon, IconRole};
#[cfg(not(target_arch = "wasm32"))]
use ui::layout::panel::PanelSlot;
use ui::layout::panel::{Panel, SplitSide};
use ui::layout::root::RootContext as _;
use ui::menu::MenuItem;
use ui::popover::Popover;
use ui::sidebar::{Sidebar, SidebarEntry};
use ui::spinner::Spinner;
use ui::theme::ActiveTheme as _;
use ui::toast::Toast;
use ui::tooltip::Tooltip;

mod about;
pub mod dialogs;
pub mod files;
pub mod helpers;
pub mod history;
pub mod refs;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod terminal;

use about::RepoAboutView;
use files::{OpenCommitHandler, RepoFilesView};
use helpers::{CommitTree, RepoData, clone_group};
use history::RepoHistoryView;
use refs::RefSwitcher;
#[cfg(not(target_arch = "wasm32"))]
use terminal::{CraftingTarget, RepoTerminalPanel, resolve_crafting_target};
use utils::relative_time_secs;

use crate::app::AppRoot;
use crate::issues::IssuesView;
use crate::pull_requests::PullRequestsView;
use crate::repo::dialogs::DeleteRepositoryDialog;
#[cfg(not(target_arch = "wasm32"))]
use crate::repo::dialogs::init::InitRepoDialog;
use crate::shared::labels::{
    AnnouncementExt, AnnouncementsExt as _, RepoStoreExt as _, ShortIdExt as _,
};
use crate::shared::log_dropped;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RepoSection {
    Files,
    Commits,
    Issues,
    PullRequests,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// HEAD stays attached.
    Branch,
    /// HEAD becomes detached.
    Tag,
}

/// The announcement and clone commands the repository header renders.
struct AboutModel {
    announcement: Arc<Announcement>,
    /// The owner's nip05 at the time the clone URL was built.
    nip05: Option<SharedString>,
    ngit_command: SharedString,
    nak_command: SharedString,
    description: SharedString,
    clone_commands: Arc<Vec<String>>,
    avatar_seed: SharedString,
}

impl AboutModel {
    /// Rebuilds the model only when the announcement or the owner's nip05 changed.
    fn sync(header: &mut Option<Self>, store: &Entity<RepoStore>, nip05: Option<&str>, cx: &App) {
        let announcement = store.read(cx).announcement.as_ref();
        let unchanged = match (header.as_ref(), announcement) {
            (None, None) => true,
            (Some(header), Some(announcement)) => {
                header.announcement.as_ref() == announcement && header.nip05.as_deref() == nip05
            }
            _ => false,
        };

        if unchanged {
            return;
        }

        *header = announcement.map(|announcement| {
            let clone_url = announcement.clone_url(nip05);
            let ngit_command = SharedString::from(format!("git clone {clone_url}"));
            let nak_command = SharedString::from(format!("nak git clone {clone_url}"));
            let avatar_seed =
                SharedString::from(format!("{}:{}", announcement.owner, announcement.id));

            Self {
                announcement: Arc::new(announcement.clone()),
                nip05: nip05.map(SharedString::from),
                ngit_command,
                nak_command,
                description: SharedString::from(announcement.description()),
                clone_commands: Arc::new(announcement.clone_urls()),
                avatar_seed,
            }
        });
    }
}

/// The issue and pull-request tab views a repository panel embeds.
pub struct RepoTabs {
    pub issues: AnyView,
    pub pulls: AnyView,
    /// Keep the tab totals flowing into the repository panel.
    pub(crate) _subscriptions: Vec<Subscription>,
}

pub struct RepoDetailView {
    pub(super) workspace: WeakEntity<AppRoot>,
    pub(super) store: Entity<RepoStore>,
    /// The announcement data the header renders, synced from the store.
    header: Option<AboutModel>,
    /// A repository opened by address alone starts without an announcement.
    repo_started: bool,
    /// The file explorer and preview.
    files: Entity<RepoFilesView>,
    /// The commit history section.
    pub(super) history: Entity<RepoHistoryView>,
    /// The issue and pull-request tab views shown in the repository panel.
    tabs: RepoTabs,
    /// The tab totals shown in the repository sidebar.
    pub(crate) issue_count: usize,
    pub(crate) pull_count: usize,
    /// The section selected in the repository sidebar.
    active_section: RepoSection,
    /// The checked-out worktree path.
    worktree: Option<PathBuf>,
    loading: bool,
    error: Option<SharedString>,
    head_commit: Option<FileCommit>,
    /// The commit whose files are shown in place of the worktree.
    browsed_commit: Option<FileCommit>,
    refs: RefSwitcher,
    tasks: Vec<Task<Result<(), Error>>>,
    sync_announcement_task: Option<Task<()>>,
    /// Profiles rendered by the header and maintainers.
    pub(super) directory: Entity<ProfileDirectory>,
    #[cfg(not(target_arch = "wasm32"))]
    /// Only a commit sync reports push steps; republish stays silent.
    sync_progress: bool,
    /// Folds mirror refreshes requested while one is running.
    mirror_refresh: RefreshGate,
    pub(super) repo_menu_open: bool,
    pub(super) clone_open: bool,
    #[cfg(not(target_arch = "wasm32"))]
    terminal_panel: Option<WeakEntity<RepoTerminalPanel>>,
    _subscriptions: Vec<Subscription>,
}

impl RepoDetailView {
    pub fn new(
        workspace: WeakEntity<AppRoot>,
        addr: RepoAddr,
        hint: Option<Announcement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = cx.new(|cx| RepoStore::new(addr, hint, cx));
        Self::new_common(workspace, store, window, cx)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn new_local(
        workspace: WeakEntity<AppRoot>,
        local_path: PathBuf,
        nip34: Option<Nip34Binding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = cx.new(move |_cx| RepoStore::new_local(local_path, nip34));
        Self::new_common(workspace, store, window, cx)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// A local repository whose detected binding matches an announcement.
    pub fn new_local_announced(
        workspace: WeakEntity<AppRoot>,
        announcement: Announcement,
        local_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let addr = announcement.addr();
        let store = cx.new(move |cx| RepoStore::from_worktree(addr, announcement, local_path, cx));
        Self::new_common(workspace, store, window, cx)
    }

    /// Builds the tab views for the repository served by `store`, observing their totals into `this`.
    fn repo_tabs(
        store: &Entity<RepoStore>,
        workspace: &WeakEntity<AppRoot>,
        cx: &mut Context<Self>,
    ) -> RepoTabs {
        let issues = cx.new(|cx| IssuesView::new(workspace.clone(), store.clone(), cx));
        let pulls = cx.new(|cx| PullRequestsView::new(workspace.clone(), store.clone(), cx));

        let subscriptions = vec![
            cx.observe(&issues, |this, view, cx| {
                this.issue_count = view.read(cx).total_count()
            }),
            cx.observe(&pulls, |this, view, cx| {
                this.pull_count = view.read(cx).total_count()
            }),
        ];

        RepoTabs {
            issues: issues.into(),
            pulls: pulls.into(),
            _subscriptions: subscriptions,
        }
    }

    fn new_common(
        workspace: WeakEntity<AppRoot>,
        store: Entity<RepoStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        let backend = Backend::global(cx);
        let weak = cx.weak_entity();

        let files = cx.new(RepoFilesView::new);

        let tabs = Self::repo_tabs(&store, &workspace, cx);
        let refs = RefSwitcher::new(weak.clone(), window, cx);

        let history =
            cx.new(|_| RepoHistoryView::new(store.clone(), workspace.clone(), weak.clone()));

        let mut subscriptions = vec![];

        #[cfg(not(target_arch = "wasm32"))]
        subscriptions.push(cx.subscribe(&backend, |this, _, event, cx| {
            let BackendEvent::PushProgress { addr, status } = event else {
                return;
            };

            if !this.sync_progress {
                return;
            }

            let current = this.store.read(cx).addr().cloned();

            if current.as_ref() != Some(addr) {
                return;
            }

            let label = status.step().label();

            let (title, body) = match status {
                PushStepStatus::Running(_) => ("Syncing commit", format!("{label}...")),
                PushStepStatus::Done(_) => ("Syncing commit", format!("{label} done")),
                PushStepStatus::Failed(_, reason) => ("Sync warning", format!("{label}: {reason}")),
            };

            cx.show_system_notification(SystemNotification {
                tag: SharedString::from(format!("signed-sync-commit:{addr}")),
                title: title.into(),
                body: body.into(),
                actions: Vec::new(),
            });
        }));

        subscriptions.push(cx.subscribe(&files, |this, _, _, cx| {
            if this.active_section != RepoSection::Files {
                this.active_section = RepoSection::Files;
                cx.notify();
            }
        }));

        let store_for_attach = store.clone();
        let mut header = None;
        AboutModel::sync(&mut header, &store, None, cx);

        cx.defer_in(window, move |this, window, cx| {
            this.attach_store(&store_for_attach, window, cx);
            this.load_repo(window, cx);
        });

        Self {
            workspace,
            store: store.clone(),
            header,
            repo_started: false,
            files,
            history,
            tabs,
            issue_count: 0,
            pull_count: 0,
            active_section: RepoSection::Files,
            worktree: None,
            loading: true,
            error: None,
            head_commit: None,
            browsed_commit: None,
            refs,
            tasks: Vec::new(),
            sync_announcement_task: None,
            directory: ProfileDirectory::new(cx),
            #[cfg(not(target_arch = "wasm32"))]
            sync_progress: false,
            mirror_refresh: RefreshGate::default(),
            repo_menu_open: false,
            clone_open: false,
            #[cfg(not(target_arch = "wasm32"))]
            terminal_panel: None,
            _subscriptions: subscriptions,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn apply_announcement(
        &mut self,
        announcement: Announcement,
        cx: &mut Context<Self>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(path) = self.store.read(cx).path.clone() {
            let store = LocalReposStore::global(cx);
            store.update(cx, |store, cx| {
                store.remove(&path, cx);
            });
        }

        self.store.update(cx, |store, cx| {
            store.announce(announcement, cx);
        });

        cx.notify();
    }

    fn attach_store(
        &mut self,
        store: &Entity<RepoStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._subscriptions
            .push(cx.observe_in(store, window, |this, store, window, cx| {
                let owner = this
                    .store
                    .read(cx)
                    .announcement
                    .as_ref()
                    .map(|announcement| announcement.owner);

                let nip05 = owner
                    .map(|owner| this.directory.read(cx).profile(&owner, cx))
                    .and_then(|profile| profile.metadata().nip05.clone())
                    .filter(|nip05| !nip05.trim().is_empty());

                AboutModel::sync(&mut this.header, &this.store, nip05.as_deref(), cx);
                this.track_profiles(cx);
                if !this.repo_started && store.read(cx).announcement.is_some() {
                    this.load_repo(window, cx);
                } else if this.loading
                    && store.read(cx).loaded
                    && store.read(cx).announcement.is_none()
                    && store.read(cx).path.is_none()
                {
                    // The store finished loading with nothing to clone from.
                    this.loading = false;
                    this.error = Some("Repository announcement not found".into());
                }

                cx.notify();
            }));
        #[cfg(not(target_arch = "wasm32"))]
        self._subscriptions.push(cx.subscribe_in(
            store,
            window,
            |this, _store, event: &RepoStoreEvent, window, cx| match event {
                RepoStoreEvent::SyncStatusesChanged => this.sync_history_source(window, cx),
                RepoStoreEvent::PatchApplied { checkout } => {
                    if this.worktree.as_deref() == Some(checkout.as_path()) {
                        this.reload_worktree(window, cx);
                    } else if this.history.read(cx).worktree() == Some(checkout.as_path()) {
                        this.history.update(cx, |history, cx| history.reload(cx));
                    }
                }
                RepoStoreEvent::PrWorktreeChanged { .. } => {}
            },
        ));
    }

    fn track_profiles(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);

        let mut keys: Vec<PublicKey> = store
            .announcement
            .as_ref()
            .map(|announcement| {
                let mut keys = vec![announcement.owner];
                keys.extend(
                    announcement
                        .maintainers
                        .iter()
                        .copied()
                        .filter(|key| *key != announcement.owner),
                );
                keys
            })
            .unwrap_or_default();

        if let Some(owner) = store.nip34.as_ref().and_then(|binding| binding.owner) {
            keys.push(owner);
        }

        self.directory.update(cx, |directory, cx| {
            directory.track(keys, cx);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Commits list a local checkout with unpushed commits, so they can be synced one by one.
    fn history_source(&self, displayed: &Path, cx: &App) -> PathBuf {
        let store = self.store.read(cx);

        if store.path.is_some() {
            return displayed.to_path_buf();
        }

        if store.addr().is_none() {
            return displayed.to_path_buf();
        }

        let can_push = Backend::global(cx)
            .read(cx)
            .current_user()
            .is_some_and(|user| store.can_push(&user));

        if !can_push {
            return displayed.to_path_buf();
        }

        let statuses = &store.sync_statuses;
        statuses
            .iter()
            .find(|checkout| {
                checkout.status.head.is_some()
                    && (!checkout.status.ahead_commits.is_empty()
                        || checkout.status.diverged_head.is_some())
            })
            .map(|checkout| checkout.path.clone())
            .unwrap_or_else(|| displayed.to_path_buf())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn sync_history_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(displayed) = self.worktree.clone() else {
            return;
        };

        let is_local_repo = self.store.read(cx).path.is_some();
        let reads_mirror = self.history.read(cx).worktree() == Some(displayed.as_path());
        let lists_mirror = self.history_source(&displayed, cx) == displayed;

        // A checkout that just caught up hands the list to a mirror lagging behind the sync.
        if !is_local_repo && lists_mirror && !reads_mirror {
            self.refresh_mirror(window, cx);
        } else {
            self.reload_history_source(!lists_mirror || is_local_repo, cx);
        }

        let backend = Backend::global(cx);
        let checkout = self.history.read(cx).worktree().map(Path::to_path_buf);

        let can_push = backend
            .read(cx)
            .current_user()
            .is_some_and(|user| self.store.read(cx).can_push(&user));
        let (ahead, diverged) = if can_push {
            let store = self.store.read(cx);
            (
                store.ahead_commits(checkout.as_deref()),
                store.diverged_heads(checkout.as_deref()),
            )
        } else {
            (HashMap::new(), HashMap::new())
        };

        self.history.update(cx, |history, cx| {
            history.set_sync_targets(ahead, diverged, cx);
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Points the commit list at its source again, reloading when the worktree changed or forced.
    fn reload_history_source(&mut self, force_reload: bool, cx: &mut Context<Self>) {
        let Some(displayed) = self.worktree.clone() else {
            return;
        };

        let source = self.history_source(&displayed, cx);
        self.history.update(cx, |history, cx| {
            if history.worktree() != Some(source.as_path()) {
                history.set_worktree(Some(source));
                history.reload(cx);
            } else if force_reload {
                history.reload(cx);
            }
        });
    }

    fn announcement<'a>(&'a self, cx: &'a App) -> Option<&'a Announcement> {
        self.store.read(cx).announcement.as_ref()
    }

    /// Load the repository and populate the file explorer.
    fn load_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        self.track_profiles(cx);
        cx.notify();

        let announcement = self.store.read(cx).announcement.clone();
        #[cfg(not(target_arch = "wasm32"))]
        let local_path = self.store.read(cx).path.clone();

        #[cfg(not(target_arch = "wasm32"))]
        if let Some(local_path) = local_path {
            self.repo_started = true;
            self.load_local_repo(local_path, window, cx);
            return;
        }

        let Some(announcement) = announcement else {
            return;
        };

        self.repo_started = true;
        self.load_mirror(announcement, window, cx);
    }

    /// Shows the local repository at `local_path`.
    #[cfg(not(target_arch = "wasm32"))]
    fn load_local_repo(
        &mut self,
        local_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let data = cx
                .background_spawn(async move {
                    let repo = Repo::open(&local_path)?;
                    Ok::<_, Error>(RepoData::from_snapshot(
                        repo.snapshot()?,
                        repo.workdir().map(Path::to_path_buf),
                    ))
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                match data {
                    Ok(data) => this.apply_repo_data(data, window, cx),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                this.loading = false;
                cx.notify();
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    /// Shows the announced repository from its cached mirror, cloning it on first use.
    #[cfg(not(target_arch = "wasm32"))]
    fn load_mirror(
        &mut self,
        announcement: Announcement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let addr = announcement.addr();
        let clone_urls: Vec<Url> = announcement.clone.clone();
        let is_private = announcement.private;

        let disk = {
            let addr = addr.clone();
            cx.background_spawn(async move {
                let cache = GitCache::global();
                match cache.open(&addr)? {
                    Some(repo) => Ok::<_, Error>(Some(RepoData::from_snapshot(
                        repo.snapshot()?,
                        repo.workdir().map(Path::to_path_buf),
                    ))),
                    None => Ok(None),
                }
            })
        };

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let disk = disk.await;
            let had_clone = matches!(&disk, Ok(Some(_)));

            let data = match disk {
                Ok(Some(data)) => Ok(data),
                Ok(None) => {
                    let auth = if is_private {
                        let url_strings: Vec<String> =
                            clone_urls.iter().map(ToString::to_string).collect();

                        let auth_task = cx.update(|_window, cx| {
                            let backend = Backend::global(cx);
                            backend.read(cx).git_http_auth(url_strings, cx)
                        })?;

                        match auth_task.await {
                            Ok(auth) => Ok(Some(auth)),
                            Err(error) => Err(error),
                        }
                    } else {
                        Ok(None)
                    };

                    match auth {
                        Ok(auth) => {
                            let addr = addr.clone();
                            let clone_urls = clone_urls.clone();
                            cx.background_spawn(async move {
                                let cache = GitCache::global();
                                let repo = cache.ensure_clone(&addr, &clone_urls, auth.as_ref())?;
                                Ok::<_, Error>(RepoData::from_snapshot(
                                    repo.snapshot()?,
                                    repo.workdir().map(Path::to_path_buf),
                                ))
                            })
                            .await
                        }
                        Err(error) => Err(error),
                    }
                }
                Err(error) => Err(error),
            };

            this.update_in(cx, |this, window, cx| {
                match data {
                    Ok(data) => this.apply_repo_data(data, window, cx),
                    Err(error) => this.error = Some(error.to_string().into()),
                }

                this.loading = false;
                cx.notify();

                // A cached mirror may lag behind the grasp servers since the last visit.
                if had_clone && !this.store.read(cx).pushing {
                    this.refresh_mirror(window, cx);
                }
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    /// Shows the announced repository from its in-memory mirror, contacting it on first use.
    #[cfg(target_arch = "wasm32")]
    fn load_mirror(
        &mut self,
        announcement: Announcement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let addr = announcement.addr();
        let urls = announcement.clone.clone();
        let is_private = announcement.private;
        let auth_task = is_private.then(|| {
            let backend = Backend::global(cx);
            let url_strings: Vec<String> = urls.iter().map(ToString::to_string).collect();
            backend.read(cx).git_http_auth(url_strings, cx)
        });

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let cache = GitCache::global();
            let had_mirror = cache.open(&addr).is_ok_and(|mirror| mirror.is_some());
            let data = async {
                let auth = match auth_task {
                    Some(task) => Some(task.await?),
                    None => None,
                };
                let key = cache.ensure_mirror(&addr, &urls, auth.as_ref()).await?;
                let snapshot = cache.snapshot(&key).await?;
                Ok::<_, Error>(RepoData::from_snapshot(snapshot, Some(key)))
            }
            .await;

            this.update_in(cx, |this, window, cx| {
                match data {
                    Ok(data) => this.apply_repo_data(data, window, cx),
                    Err(error) => this.error = Some(error.to_string().into()),
                }

                this.loading = false;
                cx.notify();

                // The mirror's refs may have moved since this page opened it.
                if had_mirror && !this.store.read(cx).pushing {
                    this.refresh_mirror(window, cx);
                }
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Fetches the mirror and fast-forwards its branches, showing the caught-up state.
    fn refresh_mirror(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mirror_refresh.request() != RefreshRequest::Schedule {
            return;
        }

        let (addr, is_private, clone_urls) = {
            let store = self.store.read(cx);
            let Some(addr) = store.addr().cloned() else {
                return;
            };
            let urls: Vec<String> = store
                .announcement
                .as_ref()
                .map(|announcement| announcement.clone.iter().map(ToString::to_string).collect())
                .unwrap_or_default();
            (addr, store.is_private(), urls)
        };

        let auth_task = is_private.then(|| {
            let backend = Backend::global(cx);
            backend.read(cx).git_http_auth(clone_urls, cx)
        });

        self.mirror_refresh.begin();

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let auth = match auth_task {
                Some(task) => match task.await {
                    Ok(auth) => Some(auth),
                    Err(error) => {
                        log::debug!("best-effort private fetch auth failed: {error}");
                        None
                    }
                },
                None => None,
            };

            let refresh = cx
                .background_spawn(async move {
                    let Some(repo) = GitCache::global().open(&addr)? else {
                        return Ok::<_, Error>(None);
                    };

                    if (!is_private || auth.is_some())
                        && let Err(error) = repo.fetch(auth.as_ref())
                    {
                        log::debug!("best-effort fetch failed: {error}");
                    }
                    let moved = match repo.fast_forward_branches() {
                        Ok(moved) => moved,
                        Err(error) => {
                            log::warn!("failed to fast-forward branches: {error}");
                            false
                        }
                    };
                    Ok::<_, Error>(Some((moved, repo.snapshot()?)))
                })
                .await;

            this.update_in(cx, |this, window, cx| {
                let again = this.mirror_refresh.finish();
                let mut head_changed = false;

                if let Ok(Some((moved, snapshot))) = refresh {
                    let branches: Vec<SharedString> =
                        snapshot.branches.iter().map(Into::into).collect();

                    let tags: Vec<SharedString> = snapshot.tags.iter().map(Into::into).collect();
                    let current_branch = snapshot.current_branch.clone();
                    let head_commit = snapshot.head_commit.clone();

                    let branches_changed = this.refs.set_branches(
                        branches,
                        current_branch.map(Into::into),
                        window,
                        cx,
                    );

                    let tags_changed = this.refs.set_tags(tags, window, cx);
                    let new_head_commit = head_commit.as_ref().map(|c| &c.id);
                    let current_head_commit = this.head_commit.as_ref().map(|c| &c.id);

                    head_changed = new_head_commit != current_head_commit;
                    this.head_commit = head_commit;

                    if moved {
                        this.catch_up_worktree(cx);
                    }

                    if branches_changed || tags_changed || head_changed {
                        cx.notify();
                    }
                }

                let reload_mirror = head_changed
                    && this
                        .worktree
                        .as_deref()
                        .is_some_and(|displayed| this.history_source(displayed, cx) == displayed);
                this.reload_history_source(reload_mirror, cx);

                if again {
                    this.refresh_mirror(window, cx);
                }
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    /// Re-lists the mirror's refs and shows the new HEAD when it moved.
    #[cfg(target_arch = "wasm32")]
    fn refresh_mirror(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.mirror_refresh.request() != RefreshRequest::Schedule {
            return;
        }

        let Some(key) = self.worktree.clone() else {
            return;
        };

        self.mirror_refresh.begin();

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let cache = GitCache::global();
            let moved = match cache.refresh(&key).await {
                Ok(moved) => moved,
                Err(error) => {
                    log::warn!("failed to refresh the mirror: {error:#}");
                    false
                }
            };
            let snapshot = if moved {
                cache.snapshot(&key).await.ok()
            } else {
                None
            };

            this.update_in(cx, |this, window, cx| {
                let again = this.mirror_refresh.finish();

                if let Some(snapshot) = snapshot {
                    this.apply_repo_data(
                        RepoData::from_snapshot(snapshot, Some(key.clone())),
                        window,
                        cx,
                    );
                }

                if again {
                    this.refresh_mirror(window, cx);
                }
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    fn apply_repo_data(&mut self, data: RepoData, window: &mut Window, cx: &mut Context<Self>) {
        let RepoData {
            tree,
            entries,
            readme_path,
            readme,
            worktree,
            branches,
            tags,
            current_branch,
            head_commit,
        } = data;

        let Some(worktree) = worktree else {
            self.error = Some("Repository has no worktree".into());
            return;
        };

        #[cfg(not(target_arch = "wasm32"))]
        let pinned: Option<FileCommit> = None;
        #[cfg(target_arch = "wasm32")]
        let pinned = head_commit.clone();
        self.worktree = Some(worktree.clone());
        self.head_commit = head_commit;
        self.browsed_commit = None;
        self.refs.commit_label = None;

        self.files.update(cx, |files, cx| {
            files.set_worktree(worktree.clone());
            files.pin_commit(pinned);
            files.apply_entries(tree, CommitTree::sorted_paths(&entries), cx);
            files.set_readme(readme_path.as_deref(), readme.as_deref(), cx);
        });

        #[cfg(not(target_arch = "wasm32"))]
        let history_source = self.history_source(&worktree, cx);
        #[cfg(target_arch = "wasm32")]
        let history_source = worktree.clone();

        self.history.update(cx, |history, cx| {
            history.set_worktree(Some(history_source));
            history.reload(cx);
        });

        let branches: Vec<SharedString> = branches.into_iter().map(Into::into).collect();
        let tags: Vec<SharedString> = tags.into_iter().map(Into::into).collect();

        self.refs
            .set_branches(branches, current_branch.map(Into::into), window, cx);
        self.refs.set_tags(tags, window, cx);
    }

    /// Shows the files of `commit`, read from the repository at `source`, in place of the worktree.
    fn browse_commit(
        &mut self,
        commit: FileCommit,
        source: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_section = RepoSection::Files;
        self.browsed_commit = Some(commit.clone());
        self.refs.show_commit(commit.id.short_id(), window, cx);
        cx.notify();

        self.show_commit_tree(commit, source, window, cx);
    }

    /// Lists the tree of `commit` in the repository at `source` and shows it.
    fn show_commit_tree(
        &mut self,
        commit: FileCommit,
        source: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let loaded_id = commit.id.clone();
        let shown = source.clone();

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { CommitTree::load(&source, &loaded_id).await })
                .await;

            this.update_in(cx, |this, window, cx| {
                // A later pick replaced this one while it loaded.
                let current = this
                    .browsed_commit
                    .as_ref()
                    .is_some_and(|current| current.id == commit.id);

                if !current {
                    return;
                }

                match result {
                    Ok(tree) => this.files.update(cx, |files, cx| {
                        files.set_worktree(shown);
                        files.clear_previews();
                        files.apply_entries(tree.tree, tree.paths, cx);
                        files.pin_commit(Some(commit));
                        files.set_readme(tree.readme_path.as_deref(), tree.readme.as_deref(), cx);
                    }),
                    Err(error) => {
                        let message: SharedString = error.to_string().into();
                        #[cfg(not(target_arch = "wasm32"))]
                        {
                            this.error = Some(message);
                            this.reload_worktree(window, cx);
                        }
                        #[cfg(target_arch = "wasm32")]
                        {
                            this.load_repo(window, cx);
                            this.error = Some(message);
                        }
                    }
                }

                cx.notify();
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn start_crafting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clone_open = false;
        cx.notify();

        if self.store.read(cx).cloning {
            return;
        }

        let Some(announcement) = self.announcement(cx) else {
            return;
        };

        let addr = announcement.addr();
        let display_name = self.store.read(cx).display_name();
        let local_worktree = self.store.read(cx).path.clone();

        let raw_name = announcement
            .name
            .as_ref()
            .map(|name| name.to_string())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| addr.identifier().to_owned());

        let checkout_name = GitCache::checkout_name(&raw_name);
        let checkouts = CheckoutsStore::global(cx);
        let settings = SettingsStore::global(cx);

        let associated_checkouts = checkouts.read(cx).associations_of(&addr);
        let settings_snapshot = settings.read(cx).settings();

        let target = resolve_crafting_target(
            &addr,
            local_worktree.as_deref(),
            &associated_checkouts,
            &settings_snapshot.checkouts.records,
            settings_snapshot.crafting.clone_folder.as_deref(),
            &checkout_name,
        );

        match target {
            CraftingTarget::Existing(path) => {
                self.open_terminal_split(&addr, display_name, path, window, cx);
            }
            CraftingTarget::CloneTo(destination) => {
                self.clone_and_open_terminal(addr, display_name, destination, window, cx);
            }
            CraftingTarget::PromptForParent => {
                let prompt = cx.prompt_for_paths(PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some("Choose folder".into()),
                });

                let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
                    let picked = match prompt.await {
                        Ok(Ok(Some(mut paths))) => paths.pop(),
                        _ => None,
                    };

                    let Some(folder) = picked else {
                        return Ok(());
                    };

                    let destination = folder.join(&checkout_name);
                    this.update_in(cx, |this, window, cx| {
                        let settings = SettingsStore::global(cx);
                        settings.update(cx, |store, cx| {
                            store.edit(
                                |settings| settings.crafting.clone_folder = Some(folder.clone()),
                                cx,
                            );
                        });
                        this.clone_and_open_terminal(addr, display_name, destination, window, cx);
                    })?;

                    Ok(())
                });

                self.tasks.push(task);
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn clone_and_open_terminal(
        &mut self,
        addr: RepoAddr,
        title: SharedString,
        destination: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clone = self.store.update(cx, |store, cx| {
            store.clone_to_folder(destination.clone(), cx)
        });

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            if clone.await.is_ok() {
                this.update_in(cx, |this, window, cx| {
                    let active_panel = this
                        .workspace
                        .read_with(cx, |this, cx| {
                            this.panels().read(cx).active_view_id(PanelSlot::Main)
                        })
                        .ok()
                        .flatten();

                    if active_panel == Some(cx.entity_id()) {
                        this.open_terminal_split(&addr, title, destination, window, cx);
                    }
                })?;
            }

            Ok(())
        });

        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_terminal_split(
        &mut self,
        addr: &RepoAddr,
        title: SharedString,
        working_directory: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_id = SharedString::from(format!("terminal:{addr}"));
        let mut created: Option<WeakEntity<RepoTerminalPanel>> = None;

        let opened = self.workspace.update(cx, |workspace, cx| {
            let panels = workspace.panels().clone();
            panels.update(cx, |stack, cx| {
                let panels_for_view = panels.clone();
                let id_for_view = panel_id.clone();
                stack.open_split_at(
                    panel_id,
                    RepoTerminalPanel::WIDTH,
                    SplitSide::Trailing,
                    |window, cx| {
                        let panel = cx.new(|cx| {
                            RepoTerminalPanel::new(
                                id_for_view,
                                title,
                                working_directory,
                                &panels_for_view,
                                window,
                                cx,
                            )
                        });
                        created = Some(panel.downgrade());
                        panel
                    },
                    window,
                    cx,
                )
            })
        });

        match opened {
            Ok(true) => {
                self.terminal_panel = created;
            }
            Ok(false) => {
                if let Some(panel) = &self.terminal_panel {
                    log_dropped(panel.update(cx, |panel, cx| panel.focus(window, cx)));
                }
            }
            Err(error) => {
                log::warn!("failed to open terminal split: {error}");
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn switch_ref<T>(&mut self, kind: RefKind, name: T, window: &mut Window, cx: &mut Context<Self>)
    where
        T: Into<SharedString>,
    {
        if self.refs.switching_ref {
            return;
        }

        let Some(worktree) = self.worktree.clone() else {
            return;
        };

        let name = name.into();
        let browsing = self.browsed_commit.is_some();
        self.refs.commit_label = None;

        // Restored if the checkout fails while HEAD stays detached.
        let previous_tag = match kind {
            RefKind::Branch => self.refs.tag_select.read(cx).selected().cloned(),
            RefKind::Tag => None,
        };

        match kind {
            RefKind::Branch => {
                self.refs
                    .tag_select
                    .update(cx, |state, cx| state.set_selected_silent(None, window, cx));
            }
            RefKind::Tag => {
                self.refs
                    .branch_select
                    .update(cx, |state, cx| state.set_selected_silent(None, window, cx));
            }
        }

        self.refs.switching_ref = true;

        let checkout_name = name.clone();
        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let repo = Repo::open(&worktree);
                    // A failed checkout leaves HEAD alone; report the branch it is still on.
                    let current = repo.as_ref().ok().and_then(|repo| repo.current_branch());
                    let checkout = match kind {
                        RefKind::Branch
                            if browsing && current.as_deref() == Some(checkout_name.as_ref()) =>
                        {
                            Ok(())
                        }
                        RefKind::Branch => {
                            repo.and_then(|repo| repo.checkout_branch(&checkout_name))
                        }
                        RefKind::Tag => repo.and_then(|repo| repo.checkout_tag(&checkout_name)),
                    };
                    match checkout {
                        Ok(()) => Ok(current),
                        Err(error) => Err((error, current)),
                    }
                })
                .await;

            this.update_in(cx, |this, window, cx| match outcome {
                Ok(_) => this.reload_worktree(window, cx),
                Err((error, current)) => {
                    this.error = Some(format!("Failed to check out {name}: {error}").into());
                    this.refs.switching_ref = false;

                    let detached = current.is_none();
                    this.refs.restore_selection(
                        &this.refs.branch_select,
                        &current.map(Into::into),
                        window,
                        cx,
                    );

                    let tag = if detached { previous_tag } else { None };
                    this.refs
                        .restore_selection(&this.refs.tag_select, &tag, window, cx);

                    if browsing {
                        this.reload_worktree(window, cx);
                    }
                    cx.notify();
                }
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    /// Shows the tree `r#ref` points at; nothing is checked out in the browser.
    #[cfg(target_arch = "wasm32")]
    fn switch_ref<T>(&mut self, kind: RefKind, name: T, window: &mut Window, cx: &mut Context<Self>)
    where
        T: Into<SharedString>,
    {
        if self.refs.switching_ref {
            return;
        }

        let Some(key) = self.worktree.clone() else {
            return;
        };

        let name: SharedString = name.into();
        let previous_branch = self.refs.branch_select.read(cx).selected().cloned();
        let previous_tag = self.refs.tag_select.read(cx).selected().cloned();
        self.refs.commit_label = None;

        match kind {
            RefKind::Branch => {
                self.refs
                    .tag_select
                    .update(cx, |state, cx| state.set_selected_silent(None, window, cx));
            }
            RefKind::Tag => {
                self.refs
                    .branch_select
                    .update(cx, |state, cx| state.set_selected_silent(None, window, cx));
            }
        }

        self.refs.switching_ref = true;
        cx.notify();

        let r#ref = match kind {
            RefKind::Branch => format!("refs/heads/{name}"),
            RefKind::Tag => format!("refs/tags/{name}"),
        };

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let resolved = GitCache::global().resolve_ref(&key, &r#ref).await;

            this.update_in(cx, |this, window, cx| {
                this.refs.switching_ref = false;

                match resolved {
                    Ok(Some(commit)) => {
                        this.active_section = RepoSection::Files;
                        this.browsed_commit = Some(commit.clone());
                        this.show_commit_tree(commit, key, window, cx);
                    }
                    Ok(None) => {
                        this.error = Some(format!("{name} is not on the mirror").into());
                        this.restore_ref_selection(&previous_branch, &previous_tag, window, cx);
                    }
                    Err(error) => {
                        this.error = Some(format!("Failed to open {name}: {error:#}").into());
                        this.restore_ref_selection(&previous_branch, &previous_tag, window, cx);
                    }
                }

                cx.notify();
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    /// Puts both ref selectors back to what they showed.
    #[cfg(target_arch = "wasm32")]
    fn restore_ref_selection(
        &self,
        branch: &Option<SharedString>,
        tag: &Option<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.refs
            .restore_selection(&self.refs.branch_select, branch, window, cx);
        self.refs
            .restore_selection(&self.refs.tag_select, tag, window, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Reloads the worktree, ending a browsed commit.
    fn reload_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(worktree) = self.worktree.clone() else {
            return;
        };

        let displayed = worktree.clone();

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { RepoData::snapshot(worktree) })
                .await;

            this.update_in(cx, |this, window, cx| {
                this.refs.switching_ref = false;
                this.browsed_commit = None;
                this.refs.commit_label = None;
                this.files.update(cx, |files, _| files.pin_commit(None));

                match result {
                    Ok((snapshot, tree, paths)) => {
                        this.head_commit = snapshot.head_commit.clone();
                        let current_branch = snapshot.current_branch.map(Into::into);
                        let readme_path = snapshot.readme_path;
                        let readme = snapshot.readme;
                        this.files.update(cx, |files, cx| {
                            files.set_worktree(displayed);
                            files.clear_previews();
                            files.apply_entries(tree, paths, cx);
                            files.set_readme(readme_path.as_deref(), readme.as_deref(), cx);
                        });
                        this.refs.restore_selection(
                            &this.refs.branch_select,
                            &current_branch,
                            window,
                            cx,
                        );
                        this.history.update(cx, |history, cx| history.reload(cx));
                    }
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                        this.head_commit = None;
                        this.files.update(cx, |files, cx| {
                            files.apply_entries(Vec::new(), Vec::new(), cx);
                        });
                        cx.notify();
                    }
                }
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Refresh the file explorer and previews after the mirror caught up with the remote.
    fn catch_up_worktree(&mut self, cx: &mut Context<Self>) {
        let Some(worktree) = self.worktree.clone() else {
            return;
        };

        let task: Task<Result<(), Error>> = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { RepoData::snapshot(worktree) })
                .await;

            this.update(cx, |this, cx| match result {
                Ok((snapshot, tree, paths)) => {
                    this.head_commit = snapshot.head_commit.clone();
                    // A browsed commit's tree does not follow the worktree.
                    if this.browsed_commit.is_none() {
                        this.files.update(cx, |files, cx| {
                            files.catch_up(&snapshot, tree, paths, cx);
                        });
                    }
                    cx.notify();
                }
                Err(error) => {
                    this.error = Some(error.to_string().into());
                    cx.notify();
                }
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    fn sync_announcement(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.store.read(cx).syncing_announcement {
            return;
        }

        self.error = None;
        cx.notify();

        let sync = self
            .store
            .update(cx, |store, cx| store.sync_announcement(cx));

        self.sync_announcement_task =
            Some(cx.spawn_in(window, async move |this, cx| match sync.await {
                Ok(outcome) => {
                    let icon = if outcome.failed_count() > 0 || outcome.relays.is_empty() {
                        IconRole::Warning
                    } else {
                        IconRole::Check
                    };
                    log_dropped(this.update_in(cx, |_this, _window, cx| {
                        cx.toast(Toast::new(outcome.summary()).icon(icon));
                    }));
                }
                Err(_) => {
                    log_dropped(this.update(cx, |_, cx| cx.notify()));
                }
            }));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn push_repository(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();

        let task = self.store.update(cx, |store, cx| store.push_repository(cx));
        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn confirm_force_sync(
        &mut self,
        path: PathBuf,
        branch: SharedString,
        commit: String,
        cx: &mut Context<Self>,
    ) {
        if self.store.read(cx).pushing {
            return;
        }

        let dialog = dialogs::ForceSyncDialog::new(cx.weak_entity(), path, branch, commit, cx);
        cx.open_dialog(dialog);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn sync_checkout_commit(
        &mut self,
        path: PathBuf,
        commit: String,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();

        if store.read(cx).pushing {
            return;
        }

        self.error = None;
        self.sync_progress = true;

        let tag = store
            .read(cx)
            .addr()
            .cloned()
            .map(|addr| SharedString::from(format!("signed-sync-commit:{addr}")));

        // The first backend step may lag behind event signing; post feedback immediately.
        if let Some(tag) = &tag {
            cx.show_system_notification(SystemNotification {
                tag: tag.clone(),
                title: "Syncing commit".into(),
                body: "Preparing the push...".into(),
                actions: Vec::new(),
            });
        }
        cx.notify();

        let push = store.update(cx, |store, cx| {
            store.push_checkout_commit(path.clone(), commit.clone(), force, cx)
        });

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let result = push.await;

            this.update_in(cx, |this, _window, cx| {
                this.sync_progress = false;

                match result {
                    Ok(()) => {
                        if let Some(tag) = &tag {
                            let short = commit.short_id();
                            let (title, body) = match store.read(cx).last_push_warning.clone() {
                                Some(warning) => ("Sync partially failed", warning),
                                None => ("Sync complete", format!("Synced up to {short}")),
                            };

                            cx.show_system_notification(SystemNotification {
                                tag: tag.clone(),
                                title: title.into(),
                                body: body.into(),
                                actions: Vec::new(),
                            });
                        }
                    }
                    Err(error) => {
                        if let Some(tag) = &tag {
                            cx.dismiss_system_notification(tag.as_ref()).detach();
                        }

                        store.update(cx, |store, _| {
                            store.last_error = None;
                        });

                        let force_retry = (!force
                            && error
                                .downcast_ref::<signed_state::NonFastForwardError>()
                                .is_some())
                        .then(|| (cx.weak_entity(), path.clone(), commit.clone()));
                        let dialog = dialogs::SyncErrorDialog::new(
                            format!("{error:#}").into(),
                            force_retry,
                            cx,
                        );
                        cx.open_dialog(dialog);
                    }
                }

                cx.notify();
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn reset_remote(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(announcement) = self.announcement(cx).cloned() else {
            return;
        };

        let store = self.store.clone();
        let mirror = GitCache::global().repo_path(&announcement.addr());

        let urls: Vec<String> = announcement
            .clone
            .iter()
            .map(|url| url.to_string())
            .collect();
        let auth_task = announcement.private.then(|| {
            let backend = Backend::global(cx);
            backend.read(cx).git_http_auth(urls.clone(), cx)
        });

        let task = cx.spawn_in(window, async move |this, cx| {
            let probe = async {
                let auth = match auth_task {
                    Some(task) => Some(task.await?),
                    None => None,
                };
                cx.background_spawn(async move {
                    let mut deleted: Vec<String> = Vec::new();
                    // A server that cannot be listed may still hold refs the reset deletes.
                    let mut unreachable: Vec<String> = Vec::new();
                    let repo = Repo::open(&mirror)?;

                    let local: HashSet<String> = repo
                        .ref_state()?
                        .refs
                        .into_iter()
                        .map(|(name, _)| name)
                        .collect();

                    for url in &urls {
                        match repo.ls_remote(url, auth.as_ref()) {
                            Ok(remote_refs) => {
                                for (name, _) in remote_refs {
                                    if !local.contains(&name) && !deleted.contains(&name) {
                                        deleted.push(name);
                                    }
                                }
                            }
                            Err(_) => unreachable.push(url.clone()),
                        }
                    }

                    deleted.sort();
                    Ok::<_, Error>((deleted, unreachable))
                })
                .await
            }
            .await;

            this.update_in(cx, |this, _window, cx| match probe {
                Ok((deleted, unreachable)) => {
                    let dialog =
                        dialogs::reset::ResetRemoteDialog::new(store, deleted, unreachable, cx);
                    cx.open_dialog(dialog);
                }
                Err(error) => {
                    this.error = Some(error.to_string().into());
                    cx.notify();
                }
            })?;

            Ok::<(), Error>(())
        });

        self.tasks.push(task);
    }

    /// Delete the repository from nostr, announcement, state and activity.
    fn delete_repository(&mut self, cx: &mut Context<Self>) {
        let task = self
            .store
            .update(cx, |store, cx| store.delete_repository(cx));
        self.tasks.push(task);
    }

    fn render_files_tab(&self, cx: &App) -> AnyElement {
        if self.loading {
            let label = if self.store.read(cx).path.is_some() {
                "Loading repository..."
            } else {
                "Cloning repository..."
            };

            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Spinner::new("repo-loading"))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(label),
                )
                .into_any_element();
        }

        let history = self.history.clone();
        let open_commit: OpenCommitHandler = Rc::new(
            move |commit_id: String, window: &mut Window, cx: &mut App| {
                history.update(cx, |history, cx| {
                    history.open_commit_diff(&commit_id, window, cx);
                });
            },
        );

        self.files.read(cx).render_content(cx, &open_commit)
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let files = self.files.clone();
        let commit_count = self.history.read(cx).commit_count();
        let include_issues = self.store.read(cx).addr().is_some();
        let issue_count = include_issues.then_some(self.issue_count);
        let pull_count = include_issues.then_some(self.pull_count);

        let selected = match self.active_section {
            RepoSection::Commits => Some(0),
            RepoSection::Issues if include_issues => Some(1),
            RepoSection::PullRequests if include_issues => Some(2),
            _ => None,
        };

        Sidebar::new("repo-sidebar")
            .selected(selected)
            .border_right(true)
            .transparent(false)
            .on_change(cx.processor(move |this, index: Option<usize>, _, cx| {
                let section = match (index, include_issues) {
                    (Some(0), _) => RepoSection::Commits,
                    (Some(1), true) => RepoSection::Issues,
                    (Some(2), true) => RepoSection::PullRequests,
                    _ => return,
                };
                this.active_section = section;
                cx.notify();
            }))
            .entries(move |_, _| {
                let mut entries = vec![
                    SidebarEntry::row("repo-nav-commits", "Commits")
                        .prefix(Icon::named(IconRole::GitCommit))
                        .when_some(commit_count, |entry, count| {
                            entry.suffix(Badge::new(count, count.to_string()).xsmall())
                        }),
                ];

                if include_issues {
                    entries.push(
                        SidebarEntry::row("repo-nav-issues", "Issues")
                            .prefix(Icon::named(IconRole::GitIssueDone))
                            .when_some(issue_count, |entry, count| {
                                entry.suffix(Badge::new(count, count.to_string()).xsmall())
                            }),
                    );
                    entries.push(
                        SidebarEntry::row("repo-nav-pulls", "Pull requests")
                            .prefix(Icon::named(IconRole::GitPullRequest))
                            .when_some(pull_count, |entry, count| {
                                entry.suffix(Badge::new(count, count.to_string()).xsmall())
                            }),
                    );
                }

                {
                    entries.push(SidebarEntry::header("Files"));

                    entries.push(SidebarEntry::custom(
                        files
                            .clone()
                            .cached(StyleRefinement::default().flex_1().min_h_0().w_full()),
                    ));
                }

                entries
            })
    }

    /// The "forked from" row of the announcement, clickable when its upstream is announced here.
    fn fork_row(
        &self,
        announcement: &Announcement,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let upstream = announcement.upstream.as_ref()?;

        let (label, clickable) = match &upstream.addr {
            Some(addr) => {
                let name = RepoListStore::global(cx)
                    .read(cx)
                    .announcements
                    .as_slice()
                    .upstream_display_name(addr);
                (SharedString::from(format!("Forked from {name}")), true)
            }
            None => (SharedString::from(upstream.display().as_str()), false),
        };

        Some(
            h_flex()
                .gap_1()
                .min_w_0()
                .text_sm()
                .text_color(cx.theme().colors.muted_foreground)
                .child(Icon::named(IconRole::GitBranch).small())
                .child(
                    div()
                        .min_w_0()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(label),
                )
                .id("fork-upstream")
                .when(clickable, |row| {
                    row.cursor_pointer()
                        .on_click(cx.listener(|this, _, window, cx| this.open_upstream(window, cx)))
                }),
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The owner and identifier a local repository is already bound to.
    fn bound_repo_label(&self, binding: &Nip34Binding, cx: &App) -> impl IntoElement {
        let profile = binding
            .owner
            .map(|pk| self.directory.read(cx).profile(&pk, cx));

        h_flex()
            .flex_shrink_0()
            .gap_2()
            .text_sm()
            .child("Initialized by")
            .text_color(cx.theme().colors.muted_foreground)
            .when_some(profile, |this, profile| {
                let name = profile.name();
                this.child(
                    h_flex()
                        .gap_2()
                        .text_color(cx.theme().colors.foreground)
                        .child(
                            Avatar::new(profile.public_key())
                                .name(name.clone())
                                .picture(profile.picture())
                                .small(),
                        )
                        .child(name),
                )
            })
            .when_some(binding.identifier.as_deref(), |this, ident| {
                this.child(
                    div()
                        .text_xs()
                        .font_medium()
                        .child(SharedString::from(format!("/{ident}"))),
                )
            })
    }

    pub(super) fn open_upstream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(addr) = self
            .announcement(cx)
            .and_then(|announcement| announcement.upstream.as_ref())
            .and_then(|upstream| upstream.addr.clone())
        else {
            return;
        };

        log_dropped(self.workspace.update(cx, |root, cx| {
            root.open_repo_panel(&addr, None, window, cx);
        }));
    }

    /// Opens the repository's announcement in the split pane.
    fn open_about(&mut self, force_check: bool, cx: &mut Context<Self>) {
        let Some(announcement) = self.store.read(cx).announcement.as_ref() else {
            return;
        };
        let id = SharedString::from(format!("about:{}", announcement.panel_key()));

        let store = self.store.clone();
        let directory = self.directory.clone();

        log_dropped(self.workspace.update(cx, |workspace, cx| {
            workspace.panels().clone().update(cx, |panels, cx| {
                let view = cx.new(|cx| RepoAboutView::new(store, directory, force_check, cx));
                panels.insert_split_at(
                    id,
                    RepoAboutView::WIDTH,
                    SplitSide::Trailing,
                    Arc::new(view),
                    cx,
                );
            });
        }));
    }

    pub(super) fn render_about(&mut self, cx: &mut Context<Self>) -> AnyElement {
        #[cfg(not(target_arch = "wasm32"))]
        if self.store.read(cx).addr().is_none() {
            return self.render_init_banner(cx).into_any_element();
        }

        {
            let owner = self
                .store
                .read(cx)
                .announcement
                .as_ref()
                .map(|announcement| announcement.owner);

            let nip05 = owner
                .map(|owner| self.directory.read(cx).profile(&owner, cx))
                .and_then(|profile| profile.metadata().nip05.clone())
                .filter(|nip05| !nip05.trim().is_empty());

            AboutModel::sync(&mut self.header, &self.store, nip05.as_deref(), cx);
        }

        let backend = Backend::global(cx);
        let store = self.store.read(cx);
        let pushing = store.pushing;
        let cloning = store.cloning;

        let Some(header) = &self.header else {
            return div().into_any_element();
        };

        let announcement = Arc::clone(&header.announcement);
        let ngit_command = header.ngit_command.clone();
        let nak_command = header.nak_command.clone();

        let name = self.store.read(cx).display_name();
        let description = header.description.clone();

        let announcement_for_menu = Arc::clone(&header.announcement);
        let store_for_menu = self.store.clone();
        let weak_menu_items = cx.weak_entity();
        let weak_craft = cx.weak_entity();
        let ngit_for_popover = ngit_command.clone();
        let nak_for_popover = nak_command.clone();
        let git_for_popover = Arc::clone(&header.clone_commands);

        h_flex()
            .p_6()
            .w_full()
            .gap_6()
            .items_start()
            .justify_between()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .text_sm()
                            .font_semibold()
                            .child(Avatar::new(header.avatar_seed.clone()))
                            .child(
                                div()
                                    .min_w_0()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(name),
                            )
                            .when(announcement.private, |row| {
                                row.child(
                                    Badge::new("repo-private-badge", "Private")
                                        .icon(Icon::named(IconRole::Lock))
                                        .xsmall(),
                                )
                            }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .text_sm()
                            .text_color(cx.theme().colors.muted_foreground)
                            .line_clamp(3)
                            .child(description),
                    )
                    .when_some(self.fork_row(&announcement, cx), |this, row| {
                        this.child(row)
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .justify_end()
                    .child(
                        Popover::new("code-popover")
                            .open(self.clone_open)
                            .on_change(cx.processor(|this, open: bool, _, cx| {
                                this.clone_open = open;
                                cx.notify();
                            }))
                            .trigger(move |_, _| {
                                Button::new("code")
                                    .label("Code")
                                    .icon(Icon::named(IconRole::GitClone))
                                    .tooltip(Tooltip::text("Clone repository"))
                                    .loading(cloning)
                                    .disabled(cloning)
                            })
                            .content(move |_, cx| {
                                let content = v_flex()
                                    .w(px(440.))
                                    .p_3()
                                    .gap_4()
                                    .child(clone_group(
                                        "Clone with ngit",
                                        "copy-ngit".into(),
                                        &ngit_for_popover,
                                    ))
                                    .child(clone_group(
                                        "Clone with nak",
                                        "copy-nak".into(),
                                        &nak_for_popover,
                                    ))
                                    .child(
                                        v_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_semibold()
                                                    .child("Grasp Servers"),
                                            )
                                            .when(git_for_popover.is_empty(), |this| {
                                                this.child(
                                                    div()
                                                        .text_xs()
                                                        .text_center()
                                                        .text_color(
                                                            cx.theme().colors.muted_foreground,
                                                        )
                                                        .child("No git clone urls."),
                                                )
                                            })
                                            .children(git_for_popover.iter().map(|command| {
                                                CopyRow::new(
                                                    (ElementId::from("copy-git"), command.as_str()),
                                                    command.clone(),
                                                )
                                            })),
                                    );

                                content.when_some(
                                    Self::render_craft_action(&weak_craft),
                                    |content, action| content.child(action),
                                )
                            }),
                    )
                    .child(
                        DropdownMenu::new("repo-menu")
                            .icon(IconRole::EllipsisVertical)
                            .variant(ButtonVariant::Ghost)
                            .disabled(pushing)
                            .open(self.repo_menu_open)
                            .on_open_change(cx.processor(|this, open: bool, _, cx| {
                                this.repo_menu_open = open;
                                cx.notify();
                            }))
                            .items(move |_, cx| {
                                let current_user = backend.read(cx).current_user();
                                let owner = current_user == Some(announcement_for_menu.owner);

                                #[cfg(not(target_arch = "wasm32"))]
                                let can_push = current_user
                                    .is_some_and(|user| announcement_for_menu.can_push(&user));

                                let mut items = vec![MenuItem::new("About").handler({
                                    let weak = weak_menu_items.clone();

                                    move |_, cx| {
                                        if let Err(error) = weak.update(cx, |this, cx| {
                                            this.open_about(false, cx);
                                        }) {
                                            log::warn!("failed to open about: {error}");
                                        }
                                    }
                                })];

                                if !announcement_for_menu.private || current_user.is_some() {
                                    let syncing_announcement =
                                        store_for_menu.read(cx).syncing_announcement;

                                    items.push(MenuItem::new("Announcement status").handler({
                                        let weak = weak_menu_items.clone();
                                        move |_, cx| {
                                            if let Err(error) = weak.update(cx, |this, cx| {
                                                this.open_about(true, cx);
                                            }) {
                                                log::warn!(
                                                    "failed to open announcement status: {error}"
                                                );
                                            }
                                        }
                                    }));

                                    items.push(
                                        MenuItem::new("Sync announcement")
                                            .disabled(syncing_announcement)
                                            .handler({
                                                let weak = weak_menu_items.clone();
                                                move |window, cx| {
                                                    if let Err(error) =
                                                        weak.update(cx, |this, cx| {
                                                            this.sync_announcement(window, cx);
                                                        })
                                                    {
                                                        log::warn!(
                                                            "failed to sync announcement: {error}"
                                                        );
                                                    }
                                                }
                                            }),
                                    );
                                }

                                #[cfg(not(target_arch = "wasm32"))]
                                if can_push {
                                    items.push(MenuItem::new("Republish").handler({
                                        let weak = weak_menu_items.clone();
                                        move |window, cx| {
                                            if let Err(error) = weak.update(cx, |this, cx| {
                                                this.push_repository(window, cx);
                                            }) {
                                                log::warn!("failed to republish: {error}");
                                            }
                                        }
                                    }));

                                    items.push(MenuItem::new("Reset remote to local").handler({
                                        let weak = weak_menu_items.clone();
                                        move |window, cx| {
                                            if let Err(error) = weak.update(cx, |this, cx| {
                                                this.reset_remote(window, cx);
                                            }) {
                                                log::warn!("failed to reset remote: {error}");
                                            }
                                        }
                                    }));
                                }

                                if owner {
                                    items.push(MenuItem::separator());
                                    items.push(MenuItem::new("Delete").destructive(true).handler(
                                        {
                                            let weak = weak_menu_items.clone();
                                            move |_window, cx| {
                                                if let Err(error) = weak.update(cx, |_, cx| {
                                                    let view = cx.weak_entity();
                                                    let dialog =
                                                        DeleteRepositoryDialog::new(view, cx);
                                                    cx.open_dialog(dialog);
                                                }) {
                                                    log::warn!("failed to ask to delete: {error}");
                                                }
                                            }
                                        },
                                    ));
                                }

                                items
                            }),
                    ),
            )
            .into_any_element()
    }

    /// The button that starts crafting, which needs a local clone.
    #[cfg(not(target_arch = "wasm32"))]
    fn render_craft_action(weak: &WeakEntity<Self>) -> Option<AnyElement> {
        Some(
            h_flex()
                .justify_end()
                .child(
                    Button::new("start-crafting")
                        .icon(Icon::named(IconRole::Terminal))
                        .label("Start Crafting")
                        .on_click({
                            let weak = weak.clone();
                            move |_, window, cx| {
                                if let Err(error) = weak.update(cx, |this, cx| {
                                    this.start_crafting(window, cx);
                                }) {
                                    log::warn!("failed to start crafting: {error}");
                                }
                            }
                        }),
                )
                .into_any_element(),
        )
    }

    /// The browser cannot clone a repository to craft in.
    #[cfg(target_arch = "wasm32")]
    fn render_craft_action(_weak: &WeakEntity<Self>) -> Option<AnyElement> {
        None
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn render_init_banner(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let binding = self
            .store
            .read(cx)
            .nip34
            .as_ref()
            .filter(|binding| binding.kind == Nip34Kind::Initialized);

        let path = self
            .store
            .read(cx)
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();

        v_flex()
            .flex_none()
            .p_6()
            .h_32()
            .w_full()
            .items_center()
            .justify_center()
            .gap_2()
            .map(|this| match binding {
                Some(binding) => this.child(self.bound_repo_label(binding, cx)),
                None => this.child(
                    Button::new("init")
                        .icon(Icon::named(IconRole::ArrowUp))
                        .label("Initialize on Nostr")
                        .tooltip(Tooltip::text("Publish this repository to Nostr"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            let Some(local_path) = this.store.read(cx).path.clone() else {
                                return;
                            };
                            let view = cx.weak_entity();
                            let dialog = InitRepoDialog::new(local_path, view, window, cx);
                            cx.open_dialog(dialog);
                        })),
                ),
            })
            .child(
                div()
                    .min_w_0()
                    .text_xs()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(path),
            )
    }

    pub(super) fn render_metadata(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .px_6()
            .h_12()
            .w_full()
            .gap_4()
            .items_center()
            .justify_between()
            .child(self.render_maintainers(cx))
            .when_some(self.render_checkout_controls(cx), |this, controls| {
                this.child(controls)
            })
    }

    /// The last commit and the ref selects of the local checkout.
    fn render_checkout_controls(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        Some(
            h_flex()
                .justify_end()
                .flex_none()
                .gap_2()
                .when_some(self.render_last_commit(cx), |this, commit| {
                    this.child(commit)
                })
                .child(self.refs.branch_select.clone())
                .child(self.refs.tag_select.clone())
                .into_any_element(),
        )
    }

    fn render_last_commit(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let commit = self.browsed_commit.as_ref().or(self.head_commit.as_ref())?;
        let short = commit.id.get(..8).unwrap_or(&commit.id).to_owned();
        let history = self.history.clone();
        let commit_id = commit.id.clone();
        let tooltip = match self.browsed_commit {
            Some(_) => "View commit",
            None => "View latest commit",
        };

        Some(
            Button::new("last-commit")
                .variant(ButtonVariant::Ghost)
                .fully_rounded(true)
                .tooltip(Tooltip::text(tooltip))
                .on_click(move |_, window, cx| {
                    history.update(cx, |history, cx| {
                        history.open_commit_diff(&commit_id, window, cx);
                    });
                })
                .child(
                    h_flex()
                        .px_2()
                        .w_full()
                        .gap_2()
                        .child(
                            Icon::named(IconRole::GitCommit)
                                .color(cx.theme().colors.muted_foreground),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().colors.muted_foreground)
                                .child(SharedString::from(&short)),
                        )
                        .child(
                            div()
                                .max_w(px(220.))
                                .text_sm()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(SharedString::from(&commit.summary)),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().colors.muted_foreground)
                                .child(SharedString::from(relative_time_secs(commit.time))),
                        ),
                )
                .flex_1(),
        )
    }

    fn render_maintainers(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(announcement) = self.announcement(cx) else {
            return div();
        };

        let mut seen = HashSet::new();

        let rest: Vec<_> = announcement
            .maintainers
            .iter()
            .copied()
            .filter(|key| key != &announcement.owner && seen.insert(*key))
            .collect();

        let owner = self.directory.read(cx).profile(&announcement.owner, cx);
        let owner_name = owner.name();
        let owner_key = announcement.owner;

        h_flex()
            .min_w_0()
            .gap_2()
            .child(
                Button::new(format!("repo-owner:{}", owner_key.to_hex()))
                    .variant(ButtonVariant::Ghost)
                    .small()
                    .fully_rounded(false)
                    .accessibility_label(owner_name.clone())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        log_dropped(this.workspace.update(cx, |root, cx| {
                            root.open_profile(owner_key, window, cx);
                        }));
                    }))
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1p5()
                            .child(
                                Avatar::new(owner_key)
                                    .name(owner_name.clone())
                                    .picture(owner.picture())
                                    .fully_rounded(true)
                                    .small(),
                            )
                            .child(div().min_w_0().text_xs().truncate().child(owner_name)),
                    ),
            )
            .when(!rest.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(SharedString::from(format!("+{}", rest.len()))),
                )
            })
    }
}

impl Panel for RepoDetailView {
    fn title(&self, cx: &App) -> SharedString {
        let store = self.store.read(cx);
        if let Some(name) = store.path.as_ref().and_then(|path| path.file_name()) {
            return SharedString::from(name.to_string_lossy().into_owned());
        }
        if let Some(announcement) = store.announcement.as_ref() {
            return announcement.display_name();
        }
        SharedString::from("Repository")
    }

    fn prefix(&self, cx: &App) -> Option<AnyElement> {
        let store = self.store.read(cx);

        let key = match (store.announcement.as_ref(), store.path.as_ref()) {
            (Some(announcement), _) => announcement.panel_key(),
            (None, Some(path)) => SharedString::from(format!("repo-local:{}", path.display())),
            (None, None) => SharedString::from("repo"),
        };

        let owner = store
            .nip34
            .as_ref()
            .and_then(|binding| binding.owner)
            .or_else(|| {
                store
                    .announcement
                    .as_ref()
                    .map(|announcement| announcement.owner)
            });

        let avatar = Avatar::new(key).when_some(owner, |avatar, owner| {
            let profile = self.directory.read(cx).profile(&owner, cx);
            avatar.name(profile.name()).picture(profile.picture())
        });

        Some(avatar.small().into_any_element())
    }

    fn loading(&self, _cx: &App) -> bool {
        self.loading
    }
}

impl Render for RepoDetailView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let error = self.error.clone().or_else(|| {
            self.store
                .read(cx)
                .last_error
                .clone()
                .map(SharedString::from)
        });

        v_flex()
            .id("repo")
            .size_full()
            .child(self.render_about(cx))
            .child(self.render_metadata(cx))
            .when_some(error, |this, error| {
                let weak = cx.weak_entity();
                this.child(
                    Alert::new("repo-error")
                        .severity(AlertSeverity::Danger)
                        .title("Repository error")
                        .message(error)
                        .style(ui::alert::AlertStyle::Inline)
                        .on_dismiss(move |cx| {
                            if let Err(error) = weak.update(cx, |this, cx| {
                                this.error = None;
                                this.store.update(cx, |store, _| store.last_error = None);
                                cx.notify();
                            }) {
                                log::warn!("failed to dismiss repo error: {error}");
                            }
                        }),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .border_t_1()
                    .border_color(cx.theme().colors.border)
                    .child(self.render_sidebar(cx))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(match self.active_section {
                                RepoSection::Files => self.render_files_tab(cx),
                                RepoSection::Commits => self.history.clone().into_any_element(),
                                RepoSection::Issues => self.tabs.issues.clone().into_any_element(),
                                RepoSection::PullRequests => {
                                    self.tabs.pulls.clone().into_any_element()
                                }
                            }),
                    ),
            )
    }
}
