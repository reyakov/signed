use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Axis, Context, Entity, EventEmitter, InteractiveElement as _, IntoElement,
    ListAlignment, ListSizingBehavior, ListState, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, list, px, rems,
};
use gpui::{AppContext as _, Hsla, Subscription, Task};
#[cfg(not(target_arch = "wasm32"))]
use signed_git::Repo;
use signed_git::{CommitDiff, DiffLineKind, FileDiff};
use signed_git::{FileCommit, GitCache};
use ui::avatar::Avatar;
use ui::badge::GroupedBadge;
use ui::button::{Button, ButtonVariant};
use ui::clipboard::ClipboardButton;
use ui::common::StyledExt as _;
use ui::common::{Sizable as _, h_flex, v_flex};
use ui::empty_state::EmptyState;
use ui::icons::{Icon, IconRole};
use ui::layout::panel::Panel;
use ui::layout::resizable::{Resizable, ResizableState};
use ui::scrollbar::Scrollbar;
use ui::separator::Separator;
use ui::spinner::Spinner;
use ui::switch::Switch;
use ui::theme::ActiveTheme as _;
use ui::toggle::Toggle;
use ui::tooltip::Tooltip;
use ui::tree::{Tree, TreeItem, TreeItemSeed};
use utils::relative_time_secs;

#[cfg(not(target_arch = "wasm32"))]
use crate::shared::labels::ShortIdExt as _;

const GUTTER_WIDTH: f32 = 44.;
pub const DIFF_ROW_HEIGHT: f32 = 20.;

/// One virtualized row of a single file's diff.
#[derive(Clone)]
enum DiffRow {
    Hunk {
        old_start: u32,
        old_lines: u32,
        new_start: u32,
        new_lines: u32,
    },
    Line {
        kind: DiffLineKind,
        /// The old-side line number, empty for additions.
        old: SharedString,
        /// The new-side line number, empty for deletions.
        new: SharedString,
        text: SharedString,
    },
}

impl DiffRow {
    /// The rows of `file`, hunks interleaved with their lines.
    fn from_file(file: &FileDiff) -> Vec<Self> {
        let mut rows = Vec::new();
        for hunk in file.hunks.iter() {
            rows.push(Self::Hunk {
                old_start: hunk.old_start,
                old_lines: hunk.old_lines,
                new_start: hunk.new_start,
                new_lines: hunk.new_lines,
            });
            rows.extend(hunk.lines.iter().map(|line| {
                Self::Line {
                    kind: line.kind,
                    old: line
                        .old
                        .map(|number| SharedString::from(number.to_string()))
                        .unwrap_or_default(),
                    new: line
                        .new
                        .map(|number| SharedString::from(number.to_string()))
                        .unwrap_or_default(),
                    text: SharedString::from(line.text.clone()),
                }
            }));
        }
        rows
    }

    /// Renders one diff row against the file's hunks.
    fn render(&self, wrap: bool, cx: &App) -> AnyElement {
        match self {
            Self::Hunk {
                old_start,
                old_lines,
                new_start,
                new_lines,
            } => div()
                .px_2()
                .w_full()
                .h(px(DIFF_ROW_HEIGHT))
                .font_family(cx.theme().mono_font)
                .text_xs()
                .bg(cx.theme().colors.muted)
                .border_y_1()
                .border_color(cx.theme().colors.border)
                .text_color(cx.theme().colors.muted_foreground)
                .child(SharedString::from(format!(
                    "@@ -{},{} +{},{} @@",
                    old_start, old_lines, new_start, new_lines
                )))
                .into_any_element(),
            Self::Line {
                kind,
                old,
                new,
                text,
            } => render_diff_line(*kind, old, new, text, wrap, cx).into_any_element(),
        }
    }
}

/// Emitted when the user activates the Download commit button.
pub enum DiffPaneEvent {
    DownloadCommit,
}

/// One virtualized row of the multi-file diff list.
#[derive(Clone)]
enum PaneRow {
    Header {
        file_index: usize,
        gap: bool,
        expanded: bool,
    },
    Note {
        message: SharedString,
        last: bool,
    },
    Line {
        row: DiffRow,
        last: bool,
    },
}

/// The commit's header strings, built once when the commit loads.
struct CommitHeader {
    /// `(label, shown)` for the date's day label.
    date_label: SharedString,
    relative: SharedString,
    co_authors: Vec<SharedString>,
}

pub struct DiffPane {
    diff: Option<Arc<CommitDiff>>,
    seeds: Vec<TreeItemSeed>,
    expanded: HashSet<String>,
    rows: Arc<Vec<TreeItem>>,
    selected_index: Option<usize>,
    tree_visible: bool,
    split: Entity<ResizableState>,
    expanded_files: HashSet<String>,
    pane_rows: Arc<Vec<PaneRow>>,
    files: Arc<[FileDiff]>,
    list: ListState,
    /// Scroll state of the inline flow rows.
    flow: ListState,
    wrap: bool,
    downloadable: bool,
}

impl DiffPane {
    pub fn new(downloadable: bool, cx: &mut Context<Self>) -> Self {
        let split = ResizableState::new(cx);
        split.update(cx, |split, cx| {
            split.set_sizes([px(260.)], cx);
        });

        Self {
            diff: None,
            seeds: Vec::new(),
            expanded: HashSet::new(),
            rows: Arc::default(),
            selected_index: None,
            tree_visible: false,
            split,
            expanded_files: HashSet::new(),
            pane_rows: Arc::default(),
            files: Arc::default(),
            list: ListState::new(0, ListAlignment::Top, px(320.)),
            flow: ListState::new(0, ListAlignment::Top, px(24.)),
            wrap: false,
            downloadable,
        }
    }

    pub fn diff(&self) -> Option<&CommitDiff> {
        self.diff.as_deref()
    }

    pub fn set_diff(&mut self, diff: CommitDiff, cx: &mut Context<Self>) {
        let mut paths: Vec<PathBuf> = diff
            .files
            .iter()
            .map(|file| PathBuf::from(&file.path))
            .collect();
        paths.sort();

        self.seeds = TreeItemSeed::from_paths(&paths);
        self.expanded = TreeItemSeed::collect_expanded(&self.seeds);
        self.rows = Arc::new(TreeItemSeed::flatten_all(&self.seeds, &self.expanded));
        self.selected_index = None;
        self.files = diff.files.clone().into();
        self.diff = Some(Arc::new(diff));

        self.expanded_files.clear();
        self.rebuild_rows();
        self.list = ListState::new(self.pane_rows.len(), ListAlignment::Top, px(320.));
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.diff = None;
        self.files = Arc::default();
        self.seeds.clear();
        self.expanded.clear();
        self.rows = Arc::default();
        self.selected_index = None;
        self.expanded_files.clear();
        self.pane_rows = Arc::default();
        self.list = ListState::new(0, ListAlignment::Top, px(320.));
        cx.notify();
    }

    pub fn set_tree_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.tree_visible = visible;
        cx.notify();
    }

    pub fn toggle_wrap(&mut self, cx: &mut Context<Self>) {
        self.wrap = !self.wrap;
        cx.notify();
    }

    fn all_expanded(&self) -> bool {
        self.diff.as_ref().is_some_and(|diff| {
            !diff.files.is_empty()
                && diff
                    .files
                    .iter()
                    .all(|file| self.expanded_files.contains(&file.path))
        })
    }

    fn rebuild_rows(&mut self) {
        let Some(diff) = self.diff.as_ref() else {
            self.pane_rows = Arc::default();
            self.list.reset(0);
            return;
        };

        let mut pane_rows = Vec::new();
        for (file_index, file) in diff.files.iter().enumerate() {
            let expanded = self.expanded_files.contains(&file.path);
            pane_rows.push(PaneRow::Header {
                file_index,
                gap: file_index > 0,
                expanded,
            });

            if !expanded {
                continue;
            }

            if file.binary {
                pane_rows.push(PaneRow::Note {
                    message: SharedString::from("Diff not available"),
                    last: true,
                });
                continue;
            }

            if file.hunks.is_empty() {
                pane_rows.push(PaneRow::Note {
                    message: SharedString::from("No content changes"),
                    last: true,
                });
                continue;
            }

            let rows = DiffRow::from_file(file);
            let last_row = rows.len().saturating_sub(1);

            pane_rows.extend(
                rows.into_iter()
                    .enumerate()
                    .map(|(row_index, row)| PaneRow::Line {
                        row,
                        last: row_index == last_row,
                    }),
            );
        }

        self.pane_rows = Arc::new(pane_rows);
        self.list.reset(self.pane_rows.len());
        self.flow.reset(self.pane_rows.len());
    }

    fn toggle_folder(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.expanded.remove(id) {
            self.expanded.insert(id.to_owned());
        }

        self.rows = Arc::new(TreeItemSeed::flatten_all(&self.seeds, &self.expanded));
        self.selected_index = self
            .selected_index
            .and_then(|index| self.rows.get(index).map(|_| index));

        cx.notify();
    }

    fn activate_row(&mut self, index: usize, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index) else {
            return;
        };

        let id = row.key().to_string();
        let expandable = row.is_expandable();
        self.selected_index = Some(index);

        if expandable {
            self.toggle_folder(&id, cx);
        } else {
            self.selected_index = self.rows.iter().position(|row| row.key().to_string() == id);

            if self.expanded_files.insert(id.clone()) {
                self.rebuild_rows();
            }

            let header_index = self.pane_rows.iter().position(|row| match row {
                PaneRow::Header { file_index, .. } => self
                    .diff
                    .as_ref()
                    .and_then(|diff| diff.files.get(*file_index))
                    .is_some_and(|file| file.path == id),
                _ => false,
            });

            if let Some(header_index) = header_index {
                self.list.scroll_to_reveal_item(header_index);
            }

            cx.notify();
        }
    }

    fn render_toolbar(
        &self,
        show_tree_toggle: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let (insertions, deletions) = self.diff().map_or((0, 0), |diff| {
            (
                diff.files.iter().map(|file| file.insertions).sum(),
                diff.files.iter().map(|file| file.deletions).sum(),
            )
        });

        let files = self.diff().map_or(0, |diff| diff.files.len());
        let all_expanded = self.all_expanded();

        h_flex()
            .h_12()
            .px_2()
            .gap_2()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().colors.border)
            .when(show_tree_toggle, |this| {
                this.child(
                    Toggle::new("toggle-tree")
                        .icon(Icon::named(IconRole::PanelLeft))
                        .pressed(self.tree_visible)
                        .accessibility_label("Toggle file tree")
                        .on_change(cx.processor(|this, pressed: bool, _, cx| {
                            this.set_tree_visible(pressed, cx)
                        })),
                )
            })
            .when(insertions > 0 || deletions > 0, |this| {
                this.child(GroupedBadge::new(
                    "toolbar-diff-stats",
                    insertions,
                    deletions,
                ))
            })
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().colors.muted_foreground)
                    .child(SharedString::from(format!("{files} changed files"))),
            )
            .child(div().flex_1())
            .child(
                Switch::new("wrap-lines")
                    .label("Wrap")
                    .checked(self.wrap)
                    .small()
                    .on_change(cx.processor(|this, checked: bool, _, cx| {
                        if checked != this.wrap {
                            this.toggle_wrap(cx);
                        }
                    })),
            )
            .child(
                Button::new("expand-all")
                    .label(if all_expanded { "Collapse" } else { "Expand" })
                    .icon(Icon::named(IconRole::UnfoldVertical))
                    .variant(ButtonVariant::Ghost)
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.all_expanded() {
                            this.expanded_files.clear();
                        } else if let Some(diff) = this.diff.as_ref() {
                            this.expanded_files =
                                diff.files.iter().map(|file| file.path.clone()).collect();
                        }
                        this.rebuild_rows();
                        cx.notify();
                    })),
            )
            .when(self.downloadable, |this| {
                this.child(
                    Button::new("download")
                        .label("Download")
                        .icon(Icon::named(IconRole::Download))
                        .variant(ButtonVariant::Ghost)
                        .tooltip(Tooltip::text("Download commit"))
                        .small()
                        .on_click(cx.listener(|_, _, _, cx| {
                            cx.emit(DiffPaneEvent::DownloadCommit);
                        })),
                )
            })
    }

    fn render_file_list(&self, cx: &Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .h_full()
            .debug_selector(|| "commit-diff-files-list".to_owned())
            .child(
                list(
                    self.list.clone(),
                    cx.processor(|this, ix: usize, _window, cx| this.render_pane_row(ix, cx)),
                )
                .size_full()
                .p_2(),
            )
            .child(Scrollbar::vertical("commit-diff-files", self.list.clone()))
    }

    /// One virtualized row of the file list.
    fn render_pane_row(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.pane_rows.get(ix) else {
            return div().into_any_element();
        };

        let view = cx.weak_entity();
        row.render(&self.files, &view, self.wrap, cx)
    }

    /// Renders every diff row inline, for embedding in a page that scrolls as a whole.
    pub fn render_flow(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let Some(diff) = self.diff.as_ref() else {
            return div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().colors.muted_foreground)
                .child("No changes");
        };

        if diff.files.is_empty() {
            return div()
                .p_4()
                .text_sm()
                .text_color(cx.theme().colors.muted_foreground)
                .child("No files changed");
        }

        let wrap = self.wrap;
        let rows = Arc::clone(&self.pane_rows);
        let files = Arc::clone(&self.files);
        let view = cx.weak_entity();

        v_flex()
            .w_full()
            .child(self.render_toolbar(false, cx))
            .child(
                v_flex()
                    .w_full()
                    .p_2()
                    .max_h(rems(24.))
                    .min_h_0()
                    .occlude()
                    .child(
                        list(self.flow.clone(), move |ix, _window, cx| {
                            rows.get(ix)
                                .map(|row| row.render(&files, &view, wrap, cx))
                                .unwrap_or_else(|| div().into_any_element())
                        })
                        .with_sizing_behavior(ListSizingBehavior::Infer),
                    ),
            )
    }
}

impl EventEmitter<DiffPaneEvent> for DiffPane {}

impl PaneRow {
    /// Renders one row of the inline flow.
    fn render(
        &self,
        files: &[FileDiff],
        pane: &WeakEntity<DiffPane>,
        wrap: bool,
        cx: &App,
    ) -> AnyElement {
        let border = cx.theme().colors.border;
        let surface = cx.theme().colors.surface;

        match self {
            PaneRow::Header {
                file_index,
                gap,
                expanded,
            } => {
                let Some(file) = files.get(*file_index) else {
                    return div().into_any_element();
                };
                let path = file.path.clone();
                let title = match &file.old_path {
                    Some(old) => SharedString::from(format!("{old} → {}", file.path)),
                    None => SharedString::from(file.path.clone()),
                };

                div()
                    .w_full()
                    .when(*gap, |this| this.pt_2())
                    .child(
                        h_flex()
                            .id(("file-header", *file_index))
                            .debug_selector(move || format!("commit-diff-file-card-{file_index}"))
                            .h_10()
                            .px_2()
                            .gap_2()
                            .bg(surface)
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .hover(|this| this.bg(cx.theme().colors.muted_hover))
                            .when(*expanded, |this| this.rounded_t_lg().border_b_0())
                            .when(!*expanded, |this| this.rounded_lg())
                            .child(
                                Icon::named(if *expanded {
                                    IconRole::ChevronDown
                                } else {
                                    IconRole::ChevronRight
                                })
                                .color(cx.theme().colors.muted_foreground),
                            )
                            .child(div().min_w_0().truncate().text_sm().child(title))
                            .when(file.insertions > 0 || file.deletions > 0, |this| {
                                this.child(GroupedBadge::new(
                                    ("file-diff-stats", *file_index),
                                    file.insertions,
                                    file.deletions,
                                ))
                            })
                            .child(div().flex_1())
                            .child(
                                Button::new(("view-file", *file_index))
                                    .label("View file")
                                    .icon(Icon::named(IconRole::Eye))
                                    .variant(ButtonVariant::Ghost)
                                    .small()
                                    .on_click(|_, _, cx| cx.stop_propagation()),
                            )
                            .on_click({
                                let pane = pane.clone();
                                move |_, _, cx| {
                                    if let Err(error) = pane.update(cx, |this, cx| {
                                        if !this.expanded_files.remove(&path) {
                                            this.expanded_files.insert(path.clone());
                                        }
                                        this.rebuild_rows();
                                        cx.notify();
                                    }) {
                                        log::warn!("failed to toggle diff file: {error}");
                                    }
                                }
                            }),
                    )
                    .into_any_element()
            }
            PaneRow::Note { message, last, .. } => div()
                .w_full()
                .border_x_1()
                .border_color(border)
                .bg(surface)
                .px_3()
                .py_2()
                .text_xs()
                .text_color(cx.theme().colors.muted_foreground)
                .when(*last, |this| this.border_b_1().rounded_b_lg())
                .child(message.clone())
                .into_any_element(),
            PaneRow::Line { row, last, .. } => div()
                .w_full()
                .border_x_1()
                .border_color(border)
                .bg(surface)
                .when(*last, |this| this.border_b_1().rounded_b_lg())
                .child(row.render(wrap, cx))
                .into_any_element(),
        }
    }
}

impl Render for DiffPane {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let empty = match self.diff.as_ref() {
            None => Some("No changes"),
            Some(diff) if diff.files.is_empty() => Some("No files changed"),
            Some(_) => None,
        };
        let background = cx.theme().colors.background;
        let cx: &Context<Self> = cx;

        v_flex()
            .size_full()
            .min_h_0()
            .when_some(empty, |this, message| {
                this.child(EmptyState::centered(message))
            })
            .when(empty.is_none(), |this| {
                this.bg(background)
                    .child(self.render_toolbar(true, cx))
                    .when(self.tree_visible, |this| {
                        this.child(
                            h_flex().flex_1().min_h_0().child(
                                Resizable::new("commit-diff-split", self.split.clone())
                                    .axis(Axis::Horizontal)
                                    .pane_with_min(
                                        {
                                            let rows = Arc::clone(&self.rows);
                                            v_flex().h_full().min_h_0().p_2().child(
                                                Tree::new("commit-diff-tree")
                                                    .selected(self.selected_index)
                                                    .items(move |_, _| Arc::clone(&rows))
                                                    .on_change(cx.processor(
                                                        |this, index: Option<usize>, window, cx| {
                                                            if let Some(index) = index {
                                                                this.activate_row(
                                                                    index, window, cx,
                                                                );
                                                            }
                                                        },
                                                    ))
                                                    .on_disclosure(cx.processor(
                                                        |this, index: usize, _, cx| {
                                                            let id = this
                                                                .rows
                                                                .get(index)
                                                                .map(|row| row.key().to_string());
                                                            if let Some(id) = id {
                                                                this.toggle_folder(&id, cx);
                                                            }
                                                        },
                                                    )),
                                            )
                                        },
                                        px(120.),
                                    )
                                    .pane_with_min(self.render_file_list(cx), px(240.))
                                    .flex_1()
                                    .min_w_0()
                                    .h_full(),
                            ),
                        )
                    })
                    .when(!self.tree_visible, |this| {
                        this.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .child(self.render_file_list(cx)),
                        )
                    })
            })
    }
}

pub struct CommitDiffView {
    worktree: PathBuf,
    commit: FileCommit,
    header: CommitHeader,
    /// The diff is being computed on a background task.
    loading: bool,
    error: Option<SharedString>,
    pane: Entity<DiffPane>,
    tasks: Vec<Task<Result<(), anyhow::Error>>>,
    _download_subscription: Option<Subscription>,
}

impl CommitDiffView {
    pub fn new(
        worktree: PathBuf,
        commit_id: String,
        downloadable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pane = cx.new(|cx| DiffPane::new(downloadable, cx));

        #[cfg(not(target_arch = "wasm32"))]
        let subscription = Some(cx.subscribe(
            &pane,
            |this, _, DiffPaneEvent::DownloadCommit, cx| {
                this.download_patch(cx);
            },
        ));
        #[cfg(target_arch = "wasm32")]
        let subscription = None;

        cx.defer_in(window, |this, window, cx| {
            this.load(window, cx);
        });

        Self {
            worktree,
            header: CommitHeader {
                date_label: SharedString::default(),
                relative: SharedString::default(),
                co_authors: Vec::new(),
            },
            commit: FileCommit {
                id: commit_id,
                summary: String::new(),
                description: None,
                author: String::new(),
                time: 0,
                date_label: String::new(),
                parents: Vec::new(),
            },
            loading: true,
            error: None,
            pane,
            tasks: Vec::new(),
            _download_subscription: subscription,
        }
    }

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        cx.notify();

        let worktree = self.worktree.clone();
        let id = self.commit.id.clone();

        let task: Task<Result<(), anyhow::Error>> = cx.spawn_in(window, async move |this, cx| {
            let commit = cx
                .background_spawn({
                    let worktree = worktree.clone();
                    let id = id.clone();
                    async move {
                        let cache = GitCache::global();
                        cache.commit(&worktree, &id).await
                    }
                })
                .await;

            let diff = cx
                .background_spawn(async move {
                    let cache = GitCache::global();
                    cache.commit_diff(&worktree, &id).await
                })
                .await;

            this.update_in(cx, |this, _window, cx| {
                this.loading = false;

                if let Ok(Some(commit)) = commit {
                    this.header = CommitHeader {
                        date_label: if commit.date_label.is_empty() {
                            SharedString::default()
                        } else {
                            SharedString::from(format!("({})", commit.date_label))
                        },
                        relative: SharedString::from(relative_time_secs(commit.time)),
                        co_authors: commit
                            .description
                            .as_deref()
                            .map(co_authors)
                            .unwrap_or_default(),
                    };
                    this.commit = commit;
                }

                match diff {
                    Ok(diff) => {
                        this.pane.update(cx, |pane, cx| pane.set_diff(diff, cx));
                    }
                    Err(error) => {
                        this.error = Some(error.to_string().into());
                    }
                }

                cx.notify();
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn download_patch(&mut self, cx: &mut Context<Self>) {
        let worktree = self.worktree.clone();
        let id = self.commit.id.clone();

        let suggested_name = format!("{}.patch", id.short_id());
        let prompt = cx.prompt_for_new_path(&worktree, Some(suggested_name.as_str()));

        let task: Task<Result<(), anyhow::Error>> = cx.spawn(async move |this, cx| {
            let destination = match prompt.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return Ok(()),
                Ok(Err(error)) => {
                    log::warn!("failed to open the commit patch save dialog: {error}");
                    return Ok(());
                }
                Err(_) => return Ok(()),
            };

            let saved = cx
                .background_spawn(async move {
                    let patch = Repo::open(&worktree).and_then(|repo| repo.commit_patch(&id))?;
                    std::fs::write(&destination, patch)?;
                    Ok::<(), anyhow::Error>(())
                })
                .await;

            if let Err(error) = saved {
                this.update(cx, |this, cx| {
                    this.error = Some(format!("{error:#}").into());
                    cx.notify();
                })?;
            }

            Ok(())
        });

        self.tasks.push(task);
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let commit = &self.commit;
        let muted = cx.theme().colors.muted_foreground;

        fn row(label: &'static str, value: impl IntoElement, muted: Hsla) -> impl IntoElement {
            h_flex()
                .h_6()
                .gap_2()
                .text_xs()
                .child(div().w_20().flex_none().text_color(muted).child(label))
                .child(div().flex_1().min_w_0().child(value))
        }

        v_flex()
            .flex_none()
            .px_4()
            .py_3()
            .w_full()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors.border)
            // The top right corner is the panel toolbar's.
            .child(
                div()
                    .min_w_0()
                    .pr_16()
                    .font_semibold()
                    .truncate()
                    .child(SharedString::from(commit.summary.clone())),
            )
            .when_some(commit.description.as_ref(), |this, description| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(SharedString::from(description)),
                )
            })
            .child(Separator::horizontal())
            .child(row(
                "Author",
                h_flex()
                    .gap_2()
                    .child(
                        Avatar::new(commit.author.clone())
                            .name(commit.author.clone())
                            .small(),
                    )
                    .child(
                        div()
                            .truncate()
                            .child(SharedString::from(commit.author.clone())),
                    ),
                muted,
            ))
            .children(
                self.header
                    .co_authors
                    .iter()
                    .cloned()
                    .map(|name| {
                        row(
                            "Co-author",
                            h_flex()
                                .gap_2()
                                .child(Avatar::new(name.clone()).name(name.clone()).small())
                                .child(div().min_w_0().truncate().child(name)),
                            muted,
                        )
                    })
                    .collect::<Vec<_>>(),
            )
            .child(row(
                "Date",
                h_flex().gap_2().child(self.header.relative.clone()).when(
                    !self.header.date_label.is_empty(),
                    |this| {
                        this.child(
                            div()
                                .text_color(muted)
                                .child(self.header.date_label.clone()),
                        )
                    },
                ),
                muted,
            ))
            .child(row(
                "Commit",
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(commit.id.clone())),
                    )
                    .child(ClipboardButton::new("commit-id", &commit.id).xsmall()),
                muted,
            ))
            .children(commit.parents.iter().enumerate().map(|(ix, parent)| {
                row(
                    "Parent",
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(parent.clone())),
                        )
                        .child(ClipboardButton::new(("commit-parent", ix), parent).xsmall()),
                    muted,
                )
            }))
    }
}

impl Panel for CommitDiffView {
    fn title(&self, _cx: &App) -> SharedString {
        let short = self.commit.id.get(..8).unwrap_or(&self.commit.id);
        SharedString::from(format!("Commit {short}"))
    }

    fn loading(&self, _cx: &App) -> bool {
        self.loading
    }

    fn toolbar(&self, _cx: &App) -> bool {
        true
    }
}

impl Render for CommitDiffView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .min_h_0()
            .child(self.render_header(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .when(self.loading, |this| {
                        this.child(Spinner::centered("commit-diff-loading"))
                    })
                    .when(!self.loading, |this| {
                        this.when_some(self.error.clone(), |this, error| {
                            this.child(EmptyState::centered(error))
                        })
                        .when(self.error.is_none(), |this| this.child(self.pane.clone()))
                    }),
            )
    }
}

/// The co-author names credited in a commit body, deduplicated in order.
fn co_authors(description: &str) -> Vec<SharedString> {
    let mut names: Vec<SharedString> = Vec::new();

    for line in description.lines() {
        let trimmed = line.trim();
        if !trimmed.to_lowercase().starts_with("co-authored-by:") {
            continue;
        }

        let name = trimmed
            .split_once(':')
            .map(|(_, value)| value.trim())
            .unwrap_or_default()
            .split('<')
            .next()
            .unwrap_or_default()
            .trim();

        if !name.is_empty() && !names.iter().any(|existing| existing.as_ref() == name) {
            names.push(SharedString::from(name.to_owned()));
        }
    }

    names
}

/// Renders one diff line with its old and new gutter numbers.
fn render_diff_line(
    kind: DiffLineKind,
    old: &SharedString,
    new: &SharedString,
    text: &SharedString,
    wrap: bool,
    cx: &App,
) -> impl IntoElement {
    let bg = match kind {
        DiffLineKind::Addition => Some(cx.theme().ramps.success.base.opacity(0.2)),
        DiffLineKind::Deletion => Some(cx.theme().ramps.destructive.base.opacity(0.2)),
        DiffLineKind::Context => None,
    };
    let gutter = cx.theme().colors.muted_foreground;

    h_flex()
        .w_full()
        .when(wrap, |row| row.min_h(px(DIFF_ROW_HEIGHT)))
        .when(!wrap, |row| row.h(px(DIFF_ROW_HEIGHT)))
        .font_family(cx.theme().mono_font)
        .text_xs()
        .when_some(bg, |this, bg| this.bg(bg))
        .child(
            div()
                .w(px(GUTTER_WIDTH))
                .flex_none()
                .pr_2()
                .text_right()
                .text_color(gutter)
                .child(old.clone()),
        )
        .child(
            div()
                .w(px(GUTTER_WIDTH))
                .flex_none()
                .pr_2()
                .text_right()
                .text_color(gutter)
                .child(new.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(cx.theme().colors.foreground)
                .when(!wrap, |content| {
                    content.overflow_hidden().whitespace_nowrap()
                })
                .child(text.clone()),
        )
}
