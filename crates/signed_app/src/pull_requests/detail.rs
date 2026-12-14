use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use gpui::ClipboardItem;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, InteractiveElement as _,
    IntoElement, ListAlignment, ListSizingBehavior, ListState, ParentElement as _, Pixels, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    WeakEntity, Window, div, list, px, rems, uniform_list,
};
use metadata::ProfileDirectory;
use nostr::prelude::{EventId, Kind, Url};
use signed_core::{GitEvent, PullRequest, RepoAddr, RepoStatus};
#[cfg(not(target_arch = "wasm32"))]
use signed_git::Repo;
use signed_git::{FileCommit, GitCache, PatchParser};
use signed_state::{Backend, RepoStore};
#[cfg(not(target_arch = "wasm32"))]
use signed_state::{PatchSource, PrWorktree, RepoStoreEvent};
use ui::avatar::Avatar;
use ui::badge::{Badge, BadgeVariant, GroupedBadge};
use ui::button::{Button, ButtonVariant};
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::dropdown_menu::DropdownMenu;
use ui::empty_state::EmptyState;
use ui::icons::{Icon, IconRole};
use ui::input::{Input, InputState};
use ui::layout::panel::{Panel, PanelSlot, PanelStack, SplitSide};
use ui::layout::root::RootContext as _;
use ui::menu::MenuItem;
use ui::scroll_area::ScrollArea;
use ui::spinner::Spinner;
use ui::theme::ActiveTheme as _;
use ui::toast::Toast;
use ui::tooltip::Tooltip;
use utils::relative_time;

use crate::app::AppRoot;
#[cfg(not(target_arch = "wasm32"))]
use crate::pull_requests::dialogs::apply::ApplyPatchDialog;
use crate::pull_requests::dialogs::update::UpdatePrDialog;
#[cfg(not(target_arch = "wasm32"))]
use crate::repo::terminal::{RepoTerminalPanel, format_display_path};
use crate::shared::commit_diff::{CommitDiffView, DiffPane};
use crate::shared::labels::{ProfileDirectoryExt as _, ShortIdExt as _};
use crate::shared::log_dropped;
use crate::shared::widgets::StatusTarget;

const NOT_FOUND: &str = "Pull request not found";
const SIDEBAR_ID: &str = "Discussion";
const SIDEBAR_WIDTH: Pixels = px(320.);

#[derive(Clone, PartialEq, Eq)]
struct PrBinding {
    description: String,
    patch: Arc<str>,
    tip: Option<String>,
    base: Option<String>,
    latest_event_id: Option<EventId>,
    source_branch: Option<String>,
    clone_urls: Vec<Url>,
    addr: RepoAddr,
    has_patch_link: bool,
}

struct CommitRow {
    commit: FileCommit,
    /// The row's element id.
    id: SharedString,
    /// The abbreviated commit id shown in the row.
    short: SharedString,
    /// The stats badge's element id.
    stats_id: SharedString,
    insertions: usize,
    deletions: usize,
}

impl CommitRow {
    fn new(commit: FileCommit, insertions: usize, deletions: usize) -> Self {
        let id = SharedString::from(commit.id.clone());
        let short = commit.id.short_id();
        let stats_id = SharedString::from(format!("pr-commit-stats:{}", commit.id));

        Self {
            commit,
            id,
            short,
            stats_id,
            insertions,
            deletions,
        }
    }
}

pub struct PullRequestDetailView {
    workspace: WeakEntity<AppRoot>,
    store: Entity<RepoStore>,
    pr_id: EventId,
    directory: Entity<ProfileDirectory>,
    worktree: Option<PathBuf>,
    description: SharedString,
    current_commit: Option<SharedString>,
    commits: Arc<Vec<CommitRow>>,
    #[cfg(not(target_arch = "wasm32"))]
    apply_source: Option<PatchSource>,
    #[cfg(not(target_arch = "wasm32"))]
    pr_worktree: Option<PrWorktree>,
    #[cfg(not(target_arch = "wasm32"))]
    worktree_menu_open: bool,
    #[cfg(not(target_arch = "wasm32"))]
    worktree_remove_needs_force: bool,
    #[cfg(not(target_arch = "wasm32"))]
    worktree_inspect_task: Option<Task<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    worktree_task: Option<Task<()>>,
    #[cfg(not(target_arch = "wasm32"))]
    terminal_panel: Option<WeakEntity<RepoTerminalPanel>>,
    loading: bool,
    error: Option<SharedString>,
    bound: Option<PrBinding>,
    load_generation: u64,
    _store_subscription: Subscription,
    #[cfg(not(target_arch = "wasm32"))]
    _store_events_subscription: Subscription,
    pane: Entity<DiffPane>,
    scroll_handle: ScrollHandle,
    load_task: Option<gpui::Task<Result<(), anyhow::Error>>>,
    status_menu_open: bool,
    updating_status: bool,
    status_task: Option<Task<()>>,
}

impl PullRequestDetailView {
    fn new(
        workspace: WeakEntity<AppRoot>,
        store: Entity<RepoStore>,
        pr_id: EventId,
        directory: Entity<ProfileDirectory>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pane = cx.new(|cx| DiffPane::new(false, cx));

        // A new revision or a rebind must reach the panel without reopening it.
        let store_subscription = cx.observe(&store, |this, _store, cx| {
            this.sync(cx);
        });

        #[cfg(not(target_arch = "wasm32"))]
        let store_events_subscription = cx.subscribe(&store, |this, _store, event, cx| {
            if matches!(event, RepoStoreEvent::PrWorktreeChanged { pr_id } if *pr_id == this.pr_id)
            {
                this.inspect_pr_worktree(cx);
            }
        });

        cx.defer_in(window, move |this, _window, cx| {
            this.sync(cx);
        });

        Self {
            workspace,
            store,
            pr_id,
            directory,
            worktree: None,
            description: SharedString::default(),
            current_commit: None,
            commits: Arc::new(Vec::new()),
            #[cfg(not(target_arch = "wasm32"))]
            apply_source: None,
            #[cfg(not(target_arch = "wasm32"))]
            pr_worktree: None,
            #[cfg(not(target_arch = "wasm32"))]
            worktree_menu_open: false,
            #[cfg(not(target_arch = "wasm32"))]
            worktree_remove_needs_force: false,
            #[cfg(not(target_arch = "wasm32"))]
            worktree_inspect_task: None,
            #[cfg(not(target_arch = "wasm32"))]
            worktree_task: None,
            #[cfg(not(target_arch = "wasm32"))]
            terminal_panel: None,
            loading: true,
            error: None,
            bound: None,
            load_generation: 0,
            _store_subscription: store_subscription,
            #[cfg(not(target_arch = "wasm32"))]
            _store_events_subscription: store_events_subscription,
            pane,
            scroll_handle: ScrollHandle::new(),
            load_task: None,
            status_menu_open: false,
            updating_status: false,
            status_task: None,
        }
    }

    /// Opens the pull request in the main panel and its discussion in the split pane.
    pub fn open(
        panels: &Entity<PanelStack>,
        workspace: &WeakEntity<AppRoot>,
        store: Entity<RepoStore>,
        pr_id: EventId,
        window: &mut Window,
        cx: &mut App,
    ) {
        let id = SharedString::from(format!("pr:{pr_id}"));
        let workspace_for_build = workspace.clone();
        let detail_store = store.clone();
        let directory = ProfileDirectory::new(cx);

        panels.update(cx, |panels, cx| {
            panels.open(
                PanelSlot::Main,
                id,
                {
                    let directory = directory.clone();
                    move |window, cx| {
                        cx.new(|cx| {
                            Self::new(
                                workspace_for_build.clone(),
                                detail_store.clone(),
                                pr_id,
                                directory.clone(),
                                window,
                                cx,
                            )
                        })
                    }
                },
                window,
                cx,
            );

            let sidebar = cx
                .new(|cx| PullRequestSidebarView::new(store.clone(), pr_id, directory.clone(), cx));

            panels.insert_split_at(
                SIDEBAR_ID,
                SIDEBAR_WIDTH,
                SplitSide::Trailing,
                Arc::new(sidebar),
                cx,
            );
        });
    }

    fn sync(&mut self, cx: &mut Context<Self>) {
        let loaded = self.store.read(cx).loaded;

        let binding = {
            let store = self.store.read(cx);
            store.addr().and_then(|addr| {
                store
                    .pull_requests
                    .iter()
                    .find(|pr| pr.id == self.pr_id && pr.kind == Kind::GitPullRequest)
                    .map(|root| {
                        let update = PullRequest::latest_update(store.pull_requests.iter(), root);
                        let tip = update
                            .and_then(GitEvent::current_commit)
                            .or_else(|| root.current_commit());

                        let base = update
                            .and_then(GitEvent::merge_base)
                            .or_else(|| root.merge_base());

                        let mut clone_urls: Vec<Url> = Vec::new();
                        for urls in [
                            update.and_then(GitEvent::clone_urls),
                            root.clone_urls(),
                            store.announcement.as_ref().map(|a| a.clone.clone()),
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

                        PrBinding {
                            description: root.content.clone(),
                            patch: PullRequest::new(root)
                                .patch_for_tip(tip.as_deref(), store.patches.iter())
                                .into(),
                            tip,
                            base,
                            latest_event_id: update.map(|event| event.id),
                            source_branch: root.branch_name(),
                            clone_urls,
                            addr: addr.clone(),
                            has_patch_link: root.tags.event_ids().next().is_some(),
                        }
                    })
            })
        };

        let Some(binding) = binding else {
            self.bound = None;
            #[cfg(not(target_arch = "wasm32"))]
            {
                self.apply_source = None;
                self.pr_worktree = None;
                self.worktree_remove_needs_force = false;
            }
            if !loaded {
                self.loading = true;
                self.error = None;
            } else if self.error.as_deref() != Some(NOT_FOUND) {
                self.loading = false;
                self.error = Some(NOT_FOUND.into());
            }
            cx.notify();
            return;
        };

        if self.bound.as_ref() == Some(&binding) {
            return;
        }

        self.bound = Some(binding.clone());
        #[cfg(not(target_arch = "wasm32"))]
        self.inspect_pr_worktree(cx);
        self.load_diff(binding, cx);
    }

    fn load_diff(&mut self, binding: PrBinding, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.apply_source = None;
        }
        self.description = binding.description.clone().into();
        self.current_commit = binding.tip.clone().map(SharedString::from);
        cx.notify();

        self.load_generation = self.load_generation.wrapping_add(1);
        let generation = self.load_generation;

        let is_private = self.store.read(cx).is_private();
        #[cfg(not(target_arch = "wasm32"))]
        let pr_id = self.pr_id;

        let PrBinding {
            patch,
            has_patch_link,
            tip,
            base,
            #[cfg(not(target_arch = "wasm32"))]
            latest_event_id,
            #[cfg(not(target_arch = "wasm32"))]
            source_branch,
            clone_urls,
            addr,
            ..
        } = binding;

        let task: Task<Result<(), anyhow::Error>> = cx.spawn(async move |this, cx| {
            let nostr_diff = cx
                .background_spawn({
                    let patch = Arc::clone(&patch);
                    async move { PatchParser::patch_diffs(&patch) }
                })
                .await;

            let nostr_commits = cx
                .background_spawn({
                    let patch = Arc::clone(&patch);
                    async move {
                        PatchParser::patch_commits_with_stats(&patch)
                            .into_iter()
                            .map(|(commit, insertions, deletions)| {
                                CommitRow::new(commit, insertions, deletions)
                            })
                            .collect::<Vec<_>>()
                    }
                })
                .await;

            let use_nostr = match &nostr_diff {
                Ok(diff) => has_patch_link || !diff.files.is_empty(),
                Err(_) => true,
            };

            let git = if use_nostr {
                None
            } else {
                let auth = if is_private {
                    let url_strings: Vec<String> =
                        clone_urls.iter().map(ToString::to_string).collect();

                    let auth_task = cx.update(|cx| {
                        let backend = Backend::global(cx);
                        backend.read(cx).git_http_auth(url_strings, cx)
                    });

                    match auth_task.await {
                        Ok(auth) => Ok(Some(auth)),
                        Err(error) => Err(error),
                    }
                } else {
                    Ok(None)
                };

                Some(match auth {
                    Ok(auth) => {
                        cx.background_spawn(async move {
                            let cache = GitCache::global();
                            let key = cache
                                .ensure_mirror(&addr, &clone_urls, auth.as_ref())
                                .await?;

                            #[cfg(not(target_arch = "wasm32"))]
                            if let Some(tip) = tip.as_deref() {
                                let repo = Repo::open(&key)?;
                                if repo.commit(tip)?.is_none() {
                                    let event_id_hexes: Vec<String> =
                                        [latest_event_id, Some(pr_id)]
                                            .into_iter()
                                            .flatten()
                                            .map(|id| id.to_hex())
                                            .collect();

                                    let event_ids: Vec<&str> =
                                        event_id_hexes.iter().map(String::as_str).collect();

                                    repo.fetch_pr_commit(
                                        tip,
                                        &event_ids,
                                        &clone_urls,
                                        source_branch.as_deref(),
                                        auth.as_ref(),
                                    )?;
                                }
                            }

                            let head = cache
                                .head(&key)
                                .await?
                                .ok_or_else(|| anyhow::anyhow!("the repository has no commits"))?;

                            let tip = tip
                                .ok_or_else(|| anyhow::anyhow!("pull request has no tip commit"))?;

                            let base =
                                match base {
                                    Some(base) => base,
                                    None => cache.merge_base(&key, &tip, &head).await?.ok_or_else(
                                        || anyhow::anyhow!("Tip and HEAD share no merge base"),
                                    )?,
                                };

                            let diff = cache.range_diff(&key, &base, &tip).await?;
                            let mut rows = Vec::new();

                            for commit in cache.commit_range(&key, &base, &tip).await? {
                                let (insertions, deletions) =
                                    match cache.commit_diff(&key, &commit.id).await {
                                        Ok(diff) => (
                                            diff.files.iter().map(|file| file.insertions).sum(),
                                            diff.files.iter().map(|file| file.deletions).sum(),
                                        ),
                                        Err(error) => {
                                            log::warn!(
                                                "failed to read stats for commit {}: {error}",
                                                commit.id
                                            );
                                            (0, 0)
                                        }
                                    };
                                rows.push(CommitRow::new(commit, insertions, deletions));
                            }

                            Ok::<_, anyhow::Error>((diff, rows, key, base, tip))
                        })
                        .await
                    }
                    Err(error) => Err(error),
                })
            };

            #[cfg(not(target_arch = "wasm32"))]
            let (diff, commits, worktree, apply_source) = match git {
                Some(Ok((diff, commits, worktree, base, tip))) => {
                    let source = (!diff.files.is_empty()).then(|| PatchSource::Range {
                        repo_path: worktree.clone(),
                        base,
                        tip,
                    });
                    (Ok(diff), commits, Some(worktree), source)
                }
                Some(Err(error)) => (Err(error), Vec::new(), None, None),
                None => {
                    let source = nostr_diff
                        .as_ref()
                        .ok()
                        .filter(|diff| !diff.files.is_empty() && !patch.trim().is_empty())
                        .map(|_| PatchSource::Mbox(patch.to_string()));
                    (nostr_diff, nostr_commits, None, source)
                }
            };

            #[cfg(target_arch = "wasm32")]
            let (diff, commits, worktree) = match git {
                Some(Ok((diff, commits, worktree, _, _))) => (Ok(diff), commits, Some(worktree)),
                Some(Err(error)) => (Err(error), Vec::new(), None),
                None => (nostr_diff, nostr_commits, None),
            };

            this.update(cx, |this, cx| {
                if this.load_generation != generation {
                    return;
                }
                this.loading = false;
                this.worktree = worktree;
                this.commits = Arc::new(commits);
                #[cfg(not(target_arch = "wasm32"))]
                {
                    this.apply_source = apply_source;
                }

                match diff {
                    Ok(diff) => this.pane.update(cx, |pane, cx| pane.set_diff(diff, cx)),
                    Err(error) => this.error = Some(error.to_string().into()),
                }

                cx.notify();
            })?;

            Ok(())
        });

        // Assigning drops the previous load task, cancelling superseded work.
        self.load_task = Some(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn inspect_pr_worktree(&mut self, cx: &mut Context<Self>) {
        let task = self.store.read(cx).inspect_pr_worktree(self.pr_id, cx);
        self.worktree_inspect_task = Some(cx.spawn(async move |this, cx| {
            let worktree = task.await;
            log_dropped(this.update(cx, |this, cx| {
                if worktree.as_ref().is_none_or(|wt| !wt.dirty) {
                    this.worktree_remove_needs_force = false;
                }
                this.pr_worktree = worktree;
                cx.notify();
            }));
        }));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_worktree_terminal(
        &mut self,
        worktree: &PrWorktree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel_id = SharedString::from(format!("pr-terminal:{}", self.pr_id));
        let title = SharedString::from(worktree.branch.clone());
        let working_directory = worktree.path.clone();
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
                    log_dropped(panel.update(cx, |panel, cx| {
                        panel.focus(window, cx);
                    }));
                }
            }
            Err(error) => {
                log::warn!("failed to open pull request terminal split: {error}");
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn close_worktree_terminal(&mut self, cx: &mut Context<Self>) {
        let panel_id = SharedString::from(format!("pr-terminal:{}", self.pr_id));
        log_dropped(self.workspace.update(cx, |workspace, cx| {
            let panels = workspace.panels().clone();
            panels.update(cx, |stack, cx| {
                stack.close(PanelSlot::Split, &panel_id, cx);
            });
        }));
        self.terminal_panel = None;
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn checkout_pr_worktree(&mut self, update: bool, window: &mut Window, cx: &mut Context<Self>) {
        let task = self.store.update(cx, |store, cx| {
            store.checkout_pr_worktree(self.pr_id, update, cx)
        });

        self.worktree_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            log_dropped(this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(worktree) => {
                        this.pr_worktree = Some(worktree.clone());
                        this.worktree_remove_needs_force = false;
                        let message = if update {
                            format!("Updated {}", worktree.branch)
                        } else {
                            format!("Checked out {}", worktree.branch)
                        };
                        cx.toast(Toast::new(message).icon(IconRole::Check));
                        this.open_worktree_terminal(&worktree, window, cx);
                    }
                    Err(error) => {
                        cx.toast(
                            Toast::new(format!("Could not check out pull request: {error:#}"))
                                .icon(IconRole::Warning),
                        );
                    }
                }
                cx.notify();
            }));
        }));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn remove_pr_worktree(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(worktree) = self.pr_worktree.clone() else {
            return;
        };

        let branch = worktree.branch.clone();
        self.close_worktree_terminal(cx);

        let task = self.store.update(cx, |store, cx| {
            store.remove_pr_worktree(self.pr_id, worktree, force, cx)
        });

        self.worktree_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            log_dropped(this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.pr_worktree = None;
                        this.worktree_remove_needs_force = false;
                        cx.toast(
                            Toast::new(format!("Removed worktree {branch}")).icon(IconRole::Check),
                        );
                    }
                    Err(error) => {
                        if !force {
                            this.worktree_remove_needs_force = true;
                        }
                        this.inspect_pr_worktree(cx);
                        cx.toast(
                            Toast::new(format!("Could not remove worktree: {error:#}"))
                                .icon(IconRole::Warning),
                        );
                    }
                }
                cx.notify();
            }));
        }));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn render_worktree_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.store.read(cx).checking_out_pr;

        let Some(worktree) = self.pr_worktree.as_ref() else {
            return Button::new("checkout-pr")
                .label("Check out")
                .icon(Icon::named(IconRole::GitBranch))
                .variant(ButtonVariant::Secondary)
                .small()
                .loading(busy)
                .disabled(busy)
                .tooltip(Tooltip::text(
                    "Check out into a git worktree and open terminal",
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.checkout_pr_worktree(false, window, cx);
                }))
                .into_any_element();
        };

        let weak = cx.weak_entity();
        let path_text = worktree.path.display().to_string();
        let branch_text = worktree.branch.clone();
        let is_main = worktree.is_main;
        let show_force_remove = worktree.dirty || self.worktree_remove_needs_force;

        DropdownMenu::new(SharedString::from(format!(
            "pr-worktree-actions:{}",
            self.pr_id
        )))
        .flex_none()
        .label("Terminal")
        .icon(Icon::named(IconRole::Terminal))
        .variant(ButtonVariant::Secondary)
        .small()
        .loading(busy)
        .disabled(busy)
        .open(self.worktree_menu_open)
        .on_click(cx.listener(|this, _, window, cx| {
            if let Some(worktree) = this.pr_worktree.clone() {
                this.open_worktree_terminal(&worktree, window, cx);
            }
        }))
        .on_open_change(cx.processor(|this, open: bool, _, cx| {
            this.worktree_menu_open = open;
            cx.notify();
        }))
        .items(move |_, _| {
            let mut items = vec![
                MenuItem::new("Update worktree")
                    .icon(Icon::named(IconRole::Refresh))
                    .handler({
                        let weak = weak.clone();
                        move |window, cx| {
                            log_dropped(weak.update(cx, |this, cx| {
                                this.checkout_pr_worktree(true, window, cx);
                            }));
                        }
                    }),
                MenuItem::new("Copy worktree path")
                    .icon(Icon::named(IconRole::Copy))
                    .handler({
                        let path = path_text.clone();
                        move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
                            cx.toast(Toast::new("Copied worktree path").icon(IconRole::Check));
                        }
                    }),
                MenuItem::new("Copy branch name")
                    .icon(Icon::named(IconRole::GitBranch))
                    .handler({
                        let branch = branch_text.clone();
                        move |_, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(branch.clone()));
                            cx.toast(Toast::new("Copied branch name").icon(IconRole::Check));
                        }
                    }),
            ];

            if !is_main {
                items.push(MenuItem::separator());
                items.push(
                    MenuItem::new("Remove worktree")
                        .icon(Icon::named(IconRole::Close))
                        .destructive(true)
                        .handler({
                            let weak = weak.clone();
                            move |_, cx| {
                                log_dropped(weak.update(cx, |this, cx| {
                                    this.remove_pr_worktree(false, cx);
                                }));
                            }
                        }),
                );

                if show_force_remove {
                    items.push(
                        MenuItem::new("Force remove worktree")
                            .icon(Icon::named(IconRole::Warning))
                            .destructive(true)
                            .handler({
                                let weak = weak.clone();
                                move |_, cx| {
                                    log_dropped(weak.update(cx, |this, cx| {
                                        this.remove_pr_worktree(true, cx);
                                    }));
                                }
                            }),
                    );
                }
            }

            items
        })
        .into_any_element()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn render_worktree_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(worktree) = self.pr_worktree.as_ref() else {
            return div().into_any_element();
        };

        let theme = cx.theme();
        let border = theme.colors.border;
        let muted = theme.colors.muted_foreground;
        let mono = theme.mono_font;
        let full_path = worktree.path.display().to_string();
        let display_path = format_display_path(&worktree.path);
        let behind_pr = self
            .bound
            .as_ref()
            .and_then(|bound| bound.tip.as_deref())
            .is_some_and(|tip| worktree.head.as_deref() != Some(tip));

        h_flex()
            .flex_none()
            .h_9()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(border)
            .text_xs()
            .child(Icon::named(IconRole::GitBranch).size(px(14.)).color(muted))
            .child(
                div()
                    .flex_none()
                    .font_family(mono)
                    .child(SharedString::from(worktree.branch.clone())),
            )
            .child(
                div()
                    .id("pr-worktree-path")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(muted)
                    .tooltip(Tooltip::text(full_path))
                    .child(display_path),
            )
            .when(worktree.mirror_backed, |this| {
                this.child(
                    Badge::new("pr-worktree-mirror", "Mirror")
                        .variant(BadgeVariant::Outline)
                        .small()
                        .flex_none(),
                )
            })
            .when(behind_pr, |this| {
                this.child(
                    Badge::new("pr-worktree-behind", "Behind PR")
                        .variant(BadgeVariant::Outline)
                        .small()
                        .flex_none(),
                )
            })
            .when(worktree.dirty, |this| {
                this.child(
                    Badge::new("pr-worktree-dirty", "Modified")
                        .variant(BadgeVariant::Outline)
                        .small()
                        .flex_none(),
                )
            })
            .into_any_element()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_apply_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(source) = self.apply_source.clone() else {
            return;
        };

        let Some(pull_request) = self
            .store
            .read(cx)
            .pull_requests
            .iter()
            .find(|pr| pr.id == self.pr_id && pr.kind == Kind::GitPullRequest)
            .cloned()
        else {
            return;
        };

        let dialog = ApplyPatchDialog::new(
            self.store.clone(),
            pull_request,
            source,
            self.commits.len(),
            window,
            cx,
        );
        cx.open_dialog(dialog);
    }

    fn open_commit_diff(
        &mut self,
        worktree: PathBuf,
        commit_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = match self.store.read(cx).addr() {
            Some(addr) => SharedString::from(format!("commit:{addr}:{commit_id}")),
            None => SharedString::from(format!("commit:{}:{commit_id}", worktree.display())),
        };

        let workspace = self.workspace.clone();
        let commit_id = commit_id.to_owned();

        log_dropped(workspace.update(cx, |root, cx| {
            root.panels().clone().update(cx, |panels, cx| {
                panels.open(
                    PanelSlot::Split,
                    id,
                    move |window, cx| {
                        cx.new(|cx| {
                            CommitDiffView::new(
                                worktree.clone(),
                                commit_id.clone(),
                                false,
                                window,
                                cx,
                            )
                        })
                    },
                    window,
                    cx,
                )
            })
        }));
    }

    fn render_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        if self.bound.is_none() {
            return div();
        }

        let description = if self.description.is_empty() {
            SharedString::from("No description provided.")
        } else {
            self.description.clone()
        };

        div()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().colors.border)
            .p_2()
            .text_sm()
            .child(description)
    }

    fn render_commits(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.commits.len();

        v_flex()
            .w_full()
            .flex_none()
            .child(
                h_flex()
                    .flex_none()
                    .h_10()
                    .px_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().colors.border)
                    .child(Icon::named(IconRole::GitCommit))
                    .child(div().text_sm().font_semibold().child("Commits"))
                    .child(Badge::new("pr-commits-count", count.to_string())),
            )
            .when(count == 0, |this| {
                this.child(
                    div()
                        .p_2()
                        .text_sm()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child("No commits found"),
                )
            })
            .when(count > 0, |this| {
                this.child(
                    v_flex().max_h(px(320.)).min_h_0().child(
                        uniform_list(
                            "pr-commits",
                            count,
                            cx.processor(|this, range: Range<usize>, _window, cx| {
                                range.map(|index| this.render_commit(index, cx)).collect()
                            }),
                        )
                        .with_sizing_behavior(ListSizingBehavior::Infer),
                    ),
                )
            })
    }

    /// One commit row of the patch series.
    fn render_commit(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.commits.get(index) else {
            return div().into_any_element();
        };

        let commit = &row.commit;
        let row_id = row.id.clone();
        let worktree = self.worktree.clone();
        let theme = cx.theme();

        let element = h_flex()
            .id(row.id.clone())
            .px_2()
            .h_12()
            .w_full()
            .gap_3()
            .border_b_1()
            .border_color(theme.colors.border)
            .hover(|this| this.bg(theme.colors.muted_hover))
            .child(
                div()
                    .w_20()
                    .flex_none()
                    .text_sm()
                    .text_color(theme.colors.muted_foreground)
                    .child(row.short.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(commit.summary.clone()),
            )
            .child(GroupedBadge::new(
                row.stats_id.clone(),
                row.insertions,
                row.deletions,
            ));

        let element = element.on_click(cx.listener(move |this, _, window, cx| {
            if let Some(worktree) = worktree.clone() {
                this.open_commit_diff(worktree, &row_id, window, cx);
            }
        }));

        element.into_any_element()
    }

    /// Publishes a status transition for this pull request and shows a toast with the outcome.
    fn set_status(&mut self, next: RepoStatus, cx: &mut Context<Self>) {
        if self.updating_status {
            return;
        }

        let Some((root, previous)) = ({
            let store = self.store.read(cx);
            store
                .pull_requests
                .iter()
                .find(|pr| pr.id == self.pr_id && pr.kind == Kind::GitPullRequest)
                .map(|pr| (pr.clone(), store.status_of(pr)))
        }) else {
            return;
        };

        if previous == next {
            return;
        }

        self.status_menu_open = false;
        self.updating_status = true;
        cx.notify();

        let task = self
            .store
            .update(cx, |store, cx| store.set_status(&root, next, &[], cx));

        self.status_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            log_dropped(this.update(cx, |this, cx| {
                this.updating_status = false;
                let toast = match result {
                    Ok(()) => Toast::new(StatusTarget::PullRequest.updated_toast(previous, next))
                        .icon(IconRole::Check),
                    Err(error) => Toast::new(format!("Could not update status: {error:#}"))
                        .icon(IconRole::Warning),
                };
                cx.toast(toast);
                cx.notify();
            }));
        }));
    }

    fn render_status_actions(
        &self,
        status: RepoStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (primary, menu_items) = StatusTarget::PullRequest.actions(status);
        let weak = cx.weak_entity();

        DropdownMenu::new(SharedString::from(format!(
            "pr-status-actions:{}",
            self.pr_id
        )))
        .flex_none()
        .label(primary.label)
        .icon(Icon::named(primary.icon))
        .variant(ButtonVariant::Secondary)
        .small()
        .loading(self.updating_status)
        .disabled(self.updating_status)
        .open(self.status_menu_open)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.set_status(primary.status, cx);
        }))
        .on_open_change(cx.processor(|this, open: bool, _, cx| {
            this.status_menu_open = open;
            cx.notify();
        }))
        .items(move |_, _| {
            menu_items
                .iter()
                .map(|action| {
                    let target_status = action.status;
                    MenuItem::new(action.label)
                        .icon(Icon::named(action.icon))
                        .handler({
                            let weak = weak.clone();
                            move |_, cx| {
                                log_dropped(weak.update(cx, |this, cx| {
                                    this.set_status(target_status, cx);
                                }));
                            }
                        })
                })
                .collect()
        })
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (
            title,
            status,
            can_set_status,
            branch,
            author,
            created_at,
            target_branch,
            applied_commits,
            labels,
        ) = {
            let store = self.store.read(cx);
            let Some(root) = store
                .pull_requests
                .iter()
                .find(|pr| pr.id == self.pr_id && pr.kind == Kind::GitPullRequest)
            else {
                return div();
            };
            (
                root.activity_subject(),
                store.status_of(root),
                store.can_set_status(root, cx),
                root.branch_name(),
                root.pubkey,
                root.created_at,
                store.head.clone(),
                store.applied_commits_of(root).to_vec(),
                root.labels()
                    .into_iter()
                    .map(SharedString::from)
                    .collect::<Vec<_>>(),
            )
        };

        let profile = self.directory.read(cx).profile(&author, cx);
        let author_name = profile.name();
        let author_picture = profile.picture();

        let backend = Backend::global(cx);
        let can_update = backend.read(cx).current_user() == Some(author);
        #[cfg(not(target_arch = "wasm32"))]
        let can_apply = self.apply_source.is_some();
        #[cfg(not(target_arch = "wasm32"))]
        let applying = self.store.read(cx).applying_patch;
        let muted = cx.theme().colors.muted_foreground;

        v_flex()
            .flex_none()
            .p_2()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .font_semibold()
                    .text_ellipsis()
                    .child(title),
            )
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(StatusTarget::PullRequest.badge(status))
                    .when_some(applied_commits.first(), |this, commit| {
                        let short = commit.short_id();
                        let label = match applied_commits.len() {
                            1 => short,
                            count => SharedString::from(format!("{short} +{}", count - 1)),
                        };

                        this.child(
                            Badge::new("applied-commit", label)
                                .icon(Icon::named(IconRole::GitCommit))
                                .variant(BadgeVariant::Outline)
                                .tooltip(Tooltip::text(applied_commits.join(", ")))
                                .small(),
                        )
                    })
                    .child(div().text_color(muted).child("opened by"))
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_1()
                            .child(
                                Avatar::new(author)
                                    .name(author_name.clone())
                                    .picture(author_picture)
                                    .small(),
                            )
                            .child(div().min_w_0().truncate().child(author_name)),
                    )
                    .child(
                        div()
                            .text_color(muted)
                            .child(SharedString::from(relative_time(created_at))),
                    )
                    .when_some(target_branch, |this, target| {
                        this.child(div().text_color(muted).child("targeting"))
                            .child(
                                Badge::new(
                                    (
                                        ElementId::from("target-branch"),
                                        SharedString::from(target.clone()),
                                    ),
                                    target.clone(),
                                )
                                .variant(BadgeVariant::Outline)
                                .small()
                                .flex_none(),
                            )
                    })
                    .when_some(branch, |this, branch| {
                        this.child(div().text_color(muted).child("from")).child(
                            Badge::new(
                                (
                                    ElementId::from("source-branch"),
                                    SharedString::from(branch.clone()),
                                ),
                                branch.clone(),
                            )
                            .variant(BadgeVariant::Outline)
                            .small()
                            .flex_none(),
                        )
                    })
                    .child(div().flex_1())
                    .when(can_update, |this| {
                        let button =
                            Button::new("update-pr")
                                .label("Update")
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let root = this
                                        .store
                                        .read(cx)
                                        .pull_requests
                                        .iter()
                                        .find(|pr| {
                                            pr.id == this.pr_id && pr.kind == Kind::GitPullRequest
                                        })
                                        .cloned();

                                    if let Some(root) = root {
                                        let dialog =
                                            UpdatePrDialog::new(this.store.clone(), root, cx);
                                        cx.open_dialog(dialog);
                                    }
                                }));

                        #[cfg(not(target_arch = "wasm32"))]
                        let button = button
                            .when(can_apply, |button| button.variant(ButtonVariant::Secondary));

                        this.child(button)
                    })
                    .when(can_set_status, |this| {
                        this.child(self.render_status_actions(status, cx))
                    })
                    .map(|this| {
                        #[cfg(not(target_arch = "wasm32"))]
                        let this =
                            this.child(self.render_worktree_actions(cx))
                                .when(can_apply, |this| {
                                    this.child(
                                        Button::new("apply-patch")
                                            .label("Apply patch")
                                            .icon(Icon::named(IconRole::GitCommit))
                                            .small()
                                            .loading(applying)
                                            .disabled(applying)
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_apply_dialog(window, cx);
                                            })),
                                    )
                                });
                        this
                    }),
            )
            .when(!labels.is_empty(), |this| {
                this.child(
                    h_flex()
                        .flex_wrap()
                        .gap_1()
                        .children(labels.iter().enumerate().map(|(ix, label)| {
                            Badge::new(
                                SharedString::from(format!("pr-header-label:{ix}")),
                                label.clone(),
                            )
                            .variant(BadgeVariant::Outline)
                            .xsmall()
                            .flex_none()
                        })),
                )
            })
    }
}

/// The pull request discussion, shown in the split pane.
struct PullRequestSidebarView {
    store: Entity<RepoStore>,
    pr_id: EventId,
    comment_input: Entity<InputState>,
    directory: Entity<ProfileDirectory>,
    scroll_handle: ScrollHandle,
    comments_scroll: ListState,
    _subscription: Subscription,
}

impl PullRequestSidebarView {
    fn new(
        store: Entity<RepoStore>,
        pr_id: EventId,
        directory: Entity<ProfileDirectory>,
        cx: &mut Context<Self>,
    ) -> Self {
        let comment_input = InputState::builder().multiline().build(cx);
        let weak = cx.weak_entity();

        let subscription = cx.observe(&store, |this, _store, cx| {
            this.track_participants(cx);
            cx.notify();
        });

        cx.defer(move |cx| {
            log_dropped(weak.update(cx, |this, cx| {
                this.track_participants(cx);
            }));
        });

        Self {
            store,
            pr_id,
            comment_input,
            directory,
            scroll_handle: ScrollHandle::new(),
            comments_scroll: ListState::new(0, ListAlignment::Top, px(48.)),
            _subscription: subscription,
        }
    }

    fn track_participants(&mut self, cx: &mut Context<Self>) {
        let store = self.store.read(cx);

        let author = store
            .pull_requests
            .iter()
            .find(|pr| pr.id == self.pr_id && pr.kind == Kind::GitPullRequest)
            .map(|root| root.pubkey);
        let owner = store.announcement.as_ref().map(|a| a.owner);

        let comments: Vec<_> = store
            .comments_of(&self.pr_id)
            .map(|comment| comment.pubkey)
            .collect();

        self.directory
            .track_participants(author, owner, comments.into_iter(), cx);
    }

    /// One comment card of the pull request's discussion.
    fn render_comment(&self, ix: usize, cx: &App) -> AnyElement {
        let Some(comment) = self.store.read(cx).comments_of(&self.pr_id).nth(ix) else {
            return div().into_any_element();
        };

        let profile = self.directory.read(cx).profile(&comment.pubkey, cx);
        let author = profile.name();
        let age = relative_time(comment.created_at);
        let content = SharedString::from(comment.content.as_str());

        v_flex()
            .gap_1()
            .p_3()
            .border_1()
            .border_color(cx.theme().colors.border)
            .rounded(cx.theme().radius.control)
            .child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Avatar::new(comment.pubkey)
                                    .name(author.clone())
                                    .picture(profile.picture())
                                    .small(),
                            )
                            .child(author),
                    )
                    .child(
                        div()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child("commented"),
                    )
                    .child(
                        div()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child(SharedString::from(age)),
                    ),
            )
            .child(div().text_sm().child(content))
            .into_any_element()
    }

    /// Posts the sidebar composer's text as a comment on this pull request.
    fn submit_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let content = self.comment_input.read(cx).value().trim().to_string();
        if content.is_empty() {
            return;
        }

        let event = self
            .store
            .read(cx)
            .pull_requests
            .iter()
            .find(|event| event.id == self.pr_id)
            .cloned();

        if let Some(event) = event {
            self.store
                .update(cx, |store, cx| store.comment(&event, content, cx));
        }

        self.comment_input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }
}

impl Panel for PullRequestSidebarView {
    fn title(&self, _cx: &App) -> SharedString {
        SharedString::from(SIDEBAR_ID)
    }
}

impl Render for PullRequestSidebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);

        let Some(root) = store
            .pull_requests
            .iter()
            .find(|pr| pr.id == self.pr_id && pr.kind == Kind::GitPullRequest)
        else {
            return if store.loaded {
                EmptyState::centered(NOT_FOUND).into_any_element()
            } else {
                Spinner::centered("pr-loading").into_any_element()
            };
        };

        let root_id = root.id;
        let labels: Vec<SharedString> = root.labels().into_iter().map(SharedString::from).collect();
        let comments = self.store.read(cx).comments_of(&root_id).count();

        if self.comments_scroll.item_count() != comments {
            self.comments_scroll.reset(comments);
        }

        v_flex()
            .size_full()
            .min_h_0()
            .child(
                ScrollArea::new("pr-discussion-scroll")
                    .handle(self.scroll_handle.clone())
                    .flex_1()
                    .min_h_0()
                    .child(
                        v_flex()
                            .p_2()
                            .gap_4()
                            .child(
                                v_flex()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .text_color(cx.theme().colors.muted_foreground)
                                            .child("Labels"),
                                    )
                                    .when(labels.is_empty(), |this| {
                                        this.child(
                                            div()
                                                .text_sm()
                                                .text_color(cx.theme().colors.muted_foreground)
                                                .child("None yet."),
                                        )
                                    })
                                    .when(!labels.is_empty(), |this| {
                                        this.child(h_flex().flex_wrap().gap_1().children(
                                            labels.iter().enumerate().map(|(ix, label)| {
                                                Badge::new(
                                                    SharedString::from(format!(
                                                        "pr-sidebar-label:{ix}"
                                                    )),
                                                    label.clone(),
                                                )
                                                .variant(BadgeVariant::Outline)
                                                .small()
                                                .flex_none()
                                            }),
                                        ))
                                    }),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(Icon::named(IconRole::Message))
                                    .child(div().text_sm().font_semibold().child("Discussion"))
                                    .child(Badge::new(
                                        format!("discussion-count:{root_id}"),
                                        comments.to_string(),
                                    )),
                            )
                            .child(
                                v_flex().max_h(rems(24.)).min_h_0().child(
                                    list(
                                        self.comments_scroll.clone(),
                                        cx.processor(|this, ix: usize, _window, cx| {
                                            this.render_comment(ix, cx)
                                        }),
                                    )
                                    .with_sizing_behavior(ListSizingBehavior::Infer),
                                ),
                            ),
                    ),
            )
            .child(
                div().flex_none().p_2().child(
                    v_flex()
                        .gap_2()
                        .child(
                            Input::new("pr-comment-input", self.comment_input.clone())
                                .placeholder("Leave a comment...")
                                .rows(4),
                        )
                        .child(
                            h_flex()
                                .justify_between()
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(cx.theme().colors.muted_foreground)
                                        .child(
                                            Icon::named(IconRole::Markdown)
                                                .size(px(12.))
                                                .color(cx.theme().colors.muted_foreground),
                                        )
                                        .child("Markdown is supported"),
                                )
                                .child(
                                    Button::new("pr-comment")
                                        .label("Comment")
                                        .tooltip(Tooltip::text("Post comment"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.submit_comment(window, cx)
                                        })),
                                ),
                        ),
                ),
            )
            .into_any_element()
    }
}

impl Panel for PullRequestDetailView {
    fn title(&self, cx: &App) -> SharedString {
        let store = self.store.read(cx);
        match store
            .pull_requests
            .iter()
            .find(|pr| pr.id == self.pr_id && pr.kind == Kind::GitPullRequest)
        {
            Some(root) => SharedString::from(root.activity_subject()),
            None => {
                let hex = self.pr_id.to_hex();
                let short = hex.get(..8).unwrap_or(&hex);
                SharedString::from(format!("PR {short}"))
            }
        }
    }

    fn prefix(&self, cx: &App) -> Option<AnyElement> {
        let owner = self.store.read(cx).announcement.as_ref().map(|a| a.owner)?;
        let profile = self.directory.read(cx).profile(&owner, cx);

        Some(
            Avatar::new(owner)
                .name(profile.name())
                .picture(profile.picture())
                .small()
                .into_any_element(),
        )
    }

    fn loading(&self, _cx: &App) -> bool {
        self.loading
    }
}

impl Render for PullRequestDetailView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.loading {
            return v_flex()
                .size_full()
                .child(Spinner::centered("pr-loading"))
                .into_any_element();
        }

        if let Some(error) = self.error.clone() {
            return v_flex()
                .size_full()
                .child(EmptyState::centered(error))
                .into_any_element();
        }

        ScrollArea::new("pr-detail-scroll")
            .handle(self.scroll_handle.clone())
            .size_full()
            .child(
                v_flex()
                    .id("pull-request-detail")
                    .w_full()
                    .child(self.render_header(cx))
                    .map(|this| {
                        #[cfg(not(target_arch = "wasm32"))]
                        let this = this.when(self.pr_worktree.is_some(), |this| {
                            this.child(self.render_worktree_bar(cx))
                        });
                        this
                    })
                    .child(self.render_body(cx))
                    .child(self.render_commits(cx))
                    .child(self.pane.update(cx, |pane, cx| pane.render_flow(cx))),
            )
            .into_any_element()
    }
}
