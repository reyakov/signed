use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Error;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, IntoElement,
    ParentElement as _, Render, SharedString, StyleRefinement, Styled as _, Task, Window, div, px,
};
#[cfg(not(target_arch = "wasm32"))]
use signed_git::Repo;
#[cfg(not(target_arch = "wasm32"))]
use signed_git::WorktreeSnapshot;
use signed_git::{FileCommit, GitCache};
use ui::avatar::Avatar;
use ui::button::{Button, ButtonVariant};
use ui::code::CodeViewState;
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::empty_state::EmptyState;
use ui::highlight::Language;
use ui::markdown::MarkdownViewState;
use ui::spinner::Spinner;
use ui::theme::ActiveTheme as _;
use ui::tooltip::Tooltip;
use ui::tree::{Tree, TreeItem, TreeItemSeed};
use utils::relative_time_secs;

use crate::shared::labels::{ShortIdExt as _, StrExt as _};

const MAX_PREVIEW_BYTES: usize = 1024 * 1024;
const MAX_PREVIEWED_FILES: usize = 32;
const MAX_PREVIEW_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Opens a commit's diff; the preview header's commit button fires it.
pub type OpenCommitHandler = Rc<dyn Fn(String, &mut Window, &mut App)>;

/// The tree picked a folder or file, so the repository panel should show Files.
#[derive(Clone, Copy, Debug)]
pub enum RepoFilesEvent {
    Activated,
}

enum FileContent {
    Text(String),
    Binary,
    TooLarge,
    Failed(String),
}

impl FileContent {
    /// Classifies raw bytes, refusing files too large to preview.
    fn from_bytes(bytes: Vec<u8>) -> Self {
        if bytes.len() > MAX_PREVIEW_BYTES {
            return Self::TooLarge;
        }

        match String::from_utf8(bytes) {
            Ok(text) => Self::Text(text),
            Err(_) => Self::Binary,
        }
    }
}

struct MarkdownView {
    /// `None` means the repository README.
    path: Option<SharedString>,
    state: Entity<MarkdownViewState>,
    /// Hash of the source, so the same document is not re-parsed on a refresh.
    source_hash: u64,
}

struct CodeView {
    /// Source path, relative to the worktree root.
    path: SharedString,
    state: Entity<CodeViewState>,
    /// Hash of the source, so the same document is not re-parsed on a refresh.
    source_hash: u64,
}

pub struct RepoFilesView {
    seeds: Vec<TreeItemSeed>,
    expanded: HashSet<String>,
    rows: Arc<Vec<TreeItem>>,
    selected_index: Option<usize>,
    worktree: Option<PathBuf>,
    worktree_paths: Vec<String>,
    md: Option<MarkdownView>,
    code: Option<CodeView>,
    readme_name: Option<SharedString>,
    selected_file: Option<SharedString>,
    files: HashMap<String, FileContent>,
    file_order: VecDeque<String>,
    preview_bytes: usize,
    loading_files: HashSet<String>,
    commits: HashMap<String, FileCommit>,
    #[cfg(not(target_arch = "wasm32"))]
    pending_commits: Vec<String>,
    #[cfg(not(target_arch = "wasm32"))]
    loading_commits: bool,
    /// The commit whose tree is browsed instead of the worktree.
    commit: Option<FileCommit>,
    tasks: Vec<Task<Result<(), Error>>>,
    /// Bumped when the previews are cleared, so loads started before it are dropped.
    generation: u64,
}

impl EventEmitter<RepoFilesEvent> for RepoFilesView {}

impl RepoFilesView {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self {
            seeds: Vec::new(),
            expanded: HashSet::new(),
            rows: Arc::default(),
            selected_index: None,
            worktree: None,
            worktree_paths: Vec::new(),
            md: None,
            code: None,
            readme_name: None,
            selected_file: None,
            files: HashMap::new(),
            file_order: VecDeque::new(),
            preview_bytes: 0,
            loading_files: HashSet::new(),
            commits: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            pending_commits: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            loading_commits: false,
            commit: None,
            tasks: Vec::new(),
            generation: 0,
        }
    }

    pub fn set_worktree(&mut self, path: PathBuf) {
        self.worktree = Some(path);
    }

    /// Browses the files of `commit` instead of the worktree, or the worktree when `None`.
    pub fn pin_commit(&mut self, commit: Option<FileCommit>) {
        self.commit = commit;
    }

    pub fn apply_entries(
        &mut self,
        tree: Vec<TreeItemSeed>,
        paths: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        self.worktree_paths = paths;
        self.seeds = tree;
        let folder_ids = TreeItemSeed::collect_expanded(&self.seeds);
        self.expanded.retain(|id| folder_ids.contains(id));
        self.rebuild_rows();
        cx.notify();
    }

    fn rebuild_rows(&mut self) {
        self.rows = Arc::new(TreeItemSeed::flatten_all(&self.seeds, &self.expanded));
        self.selected_index = self.selected_file.as_ref().and_then(|path| {
            self.rows
                .iter()
                .position(|row| row.key().to_string() == path.as_ref())
        });
    }

    fn toggle_folder(&mut self, id: &str) {
        if !self.expanded.remove(id) {
            self.expanded.insert(id.to_owned());
        }
        self.rebuild_rows();
    }

    /// Point the README pane at `path`/`bytes`, or clear it when absent.
    pub fn set_readme(
        &mut self,
        path: Option<&Path>,
        bytes: Option<&[u8]>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((path, bytes)) = path.zip(bytes) else {
            let changed = self.readme_name.is_some() || self.md.is_some();
            self.readme_name = None;
            self.md = None;
            return changed;
        };

        let name: SharedString = path.to_string_lossy().into();
        let mut changed = self.readme_name.as_ref() != Some(&name);
        self.readme_name = Some(name);
        self.label_commit(&path.to_string_lossy());
        #[cfg(not(target_arch = "wasm32"))]
        self.load_commit(&path.to_string_lossy(), cx);

        if let Ok(text) = std::str::from_utf8(bytes) {
            changed |= self.set_markdown(None, text, cx);
        }

        changed
    }

    /// Drop every cached preview and the README, e.g. on a branch switch.
    pub fn clear_previews(&mut self) {
        self.selected_file = None;
        self.selected_index = None;
        self.files.clear();
        self.file_order.clear();
        self.preview_bytes = 0;
        self.loading_files.clear();
        self.commits.clear();
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pending_commits.clear();
            self.loading_commits = false;
        }
        self.md = None;
        self.code = None;
        self.readme_name = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Refresh after the mirror caught up with the remote.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn catch_up(
        &mut self,
        snapshot: &WorktreeSnapshot,
        tree: Vec<TreeItemSeed>,
        paths: Vec<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut changed = false;

        if paths != self.worktree_paths {
            self.apply_entries(tree, paths, cx);
            changed = true;
        }

        let present: HashSet<String> = snapshot
            .entries
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();

        let mut previewed: Vec<String> = Vec::new();
        previewed.extend(self.files.keys().cloned());
        previewed.extend(self.selected_file.clone().map(|path| path.to_string()));

        if let Some(path) = self.md.as_ref().and_then(|md| md.path.clone()) {
            previewed.push(path.to_string());
        }
        if let Some(path) = self.code.as_ref().map(|code| code.path.clone()) {
            previewed.push(path.to_string());
        }

        previewed.sort();
        previewed.dedup();

        for path in previewed {
            if !present.contains(&path) {
                if let Some(FileContent::Text(text)) = self.files.remove(&path) {
                    self.preview_bytes -= text.len();
                }

                self.commits.remove(&path);

                if self.selected_file.as_deref() == Some(path.as_str()) {
                    self.selected_file = None;
                }

                if self.md.as_ref().and_then(|md| md.path.as_deref()) == Some(path.as_str()) {
                    self.md = None;
                }

                if self.code.as_ref().map(|code| code.path.as_ref()) == Some(path.as_str()) {
                    self.code = None;
                }
                changed = true;
            }
        }

        if self.selected_file.is_none() {
            changed |= self.set_readme(
                snapshot.readme_path.as_deref(),
                snapshot.readme.as_deref(),
                cx,
            );
        }

        changed
    }

    fn pane_title(&self) -> SharedString {
        self.selected_file
            .clone()
            .or_else(|| self.readme_name.clone())
            .unwrap_or_else(|| "Overview".into())
    }

    fn activate_row(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(index) else {
            return;
        };
        let id = row.key().to_string();
        let expandable = row.is_expandable();

        self.selected_index = Some(index);

        // Folder disclosure now toggles from the tree's row click handler.
        if !expandable {
            self.open_file(&id, window, cx);
        }
        cx.emit(RepoFilesEvent::Activated);
        cx.notify();
    }

    pub fn render_content(&self, cx: &App, open_commit: &OpenCommitHandler) -> AnyElement {
        const BINARY: &str = "Binary file. Preview not supported";
        const TOO_LARGE: &str = "File is too large to preview";
        const NO_README: &str = "No README found";

        let pane_title = self.pane_title();

        let commit = match &self.selected_file {
            Some(path) => self.commits.get(path.as_ref()),
            None => self
                .readme_name
                .as_ref()
                .and_then(|name| self.commits.get(name.as_ref())),
        };

        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                h_flex()
                    .px_4()
                    .h_12()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(240.))
                            .text_xs()
                            .font_medium()
                            .text_color(cx.theme().colors.muted_foreground)
                            .truncate()
                            .child(pane_title),
                    )
                    .when_some(commit, |this, commit| {
                        this.child(
                            Button::new("repo-preview-commit")
                                .variant(ButtonVariant::Ghost)
                                .small()
                                .flex_1()
                                .min_w_0()
                                .full_width(true)
                                .tooltip(Tooltip::text("View commit"))
                                .on_click({
                                    let open_commit = open_commit.clone();
                                    let commit_id = commit.id.clone();
                                    move |_, window, cx| {
                                        open_commit(commit_id.clone(), window, cx);
                                    }
                                })
                                .child(
                                    h_flex()
                                        .px_2()
                                        .w_full()
                                        .gap_3()
                                        .text_xs()
                                        .child(
                                            h_flex()
                                                .flex_none()
                                                .gap_2()
                                                .child(
                                                    Avatar::new(commit.author.clone())
                                                        .name(commit.author.clone())
                                                        .xsmall(),
                                                )
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .max_w(px(160.))
                                                        .font_medium()
                                                        .truncate()
                                                        .child(commit.author.clone()),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(commit.summary.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(cx.theme().colors.muted_foreground)
                                                .child(relative_time_secs(commit.time)),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(cx.theme().colors.muted_foreground)
                                                .child(commit.id.short_id()),
                                        ),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .when_some(self.selected_file.clone(), |this, path| {
                        this.child(match self.files.get(path.as_ref()) {
                            Some(FileContent::Text(_)) if path.as_ref().is_markdown_path() => {
                                self.markdown_element(Some(path.as_ref()))
                            }
                            Some(FileContent::Text(_)) => self.code_element(path.as_ref()),
                            Some(FileContent::Binary) => {
                                EmptyState::centered(BINARY).into_any_element()
                            }
                            Some(FileContent::TooLarge) => {
                                EmptyState::centered(TOO_LARGE).into_any_element()
                            }
                            Some(FileContent::Failed(message)) => {
                                EmptyState::centered(message).into_any_element()
                            }
                            None => Spinner::centered("repo-preview-spinner").into_any_element(),
                        })
                    })
                    .when(
                        self.selected_file.is_none() && self.readme_name.is_some(),
                        |this| this.child(self.markdown_element(None)),
                    )
                    .when(
                        self.selected_file.is_none() && self.readme_name.is_none(),
                        |this| this.child(EmptyState::centered(NO_README)),
                    ),
            )
            .into_any_element()
    }

    fn set_markdown(
        &mut self,
        path: Option<SharedString>,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let hash = text.source_hash();

        if let Some(md) = &self.md
            && md.path == path
            && md.source_hash == hash
        {
            return false;
        }

        if let Some(md) = self.md.take()
            && md.path == path
        {
            md.state.update(cx, |state, cx| {
                state.set_source(text, cx);
            });
            self.md = Some(MarkdownView {
                path,
                state: md.state,
                source_hash: hash,
            });
            return true;
        }

        let state = cx.new(|cx| MarkdownViewState::new("repo-readme", text, cx));
        self.md = Some(MarkdownView {
            path,
            state,
            source_hash: hash,
        });

        true
    }

    fn markdown_element(&self, path: Option<&str>) -> AnyElement {
        let Some(md) = &self.md else {
            return Spinner::centered("repo-preview-spinner").into_any_element();
        };

        let ready = match path {
            Some(path) => md.path.as_deref() == Some(path),
            None => md.path.is_none(),
        };

        if !ready {
            return Spinner::centered("repo-preview-spinner").into_any_element();
        }

        div()
            .size_full()
            .overflow_hidden()
            .child(
                md.state
                    .clone()
                    .cached(StyleRefinement::default().size_full()),
            )
            .into_any_element()
    }

    fn set_code(&mut self, path: SharedString, text: &str, cx: &mut Context<Self>) {
        let hash = text.source_hash();
        let language = Language::from_path(path.as_ref());

        if let Some(code) = &self.code
            && code.path == path
            && code.source_hash == hash
        {
            return;
        }

        if let Some(code) = self.code.take()
            && code.path == path
        {
            code.state.update(cx, |state, cx| {
                state.set_source(text, language, cx);
            });
            self.code = Some(CodeView {
                path,
                state: code.state,
                source_hash: hash,
            });
            return;
        }

        let state = cx.new(|cx| CodeViewState::new("repo-code", text, language, cx));
        self.code = Some(CodeView {
            path,
            state,
            source_hash: hash,
        });
    }

    fn code_element(&self, path: &str) -> AnyElement {
        let Some(code) = &self.code else {
            return Spinner::centered("repo-preview-spinner").into_any_element();
        };

        if code.path.as_ref() != path {
            return Spinner::centered("repo-preview-spinner").into_any_element();
        }

        div()
            .size_full()
            .overflow_hidden()
            .child(
                code.state
                    .clone()
                    .cached(StyleRefinement::default().size_full()),
            )
            .into_any_element()
    }

    fn open_file(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_file = Some(path.into());

        if self.files.contains_key(path) {
            if let Some(FileContent::Text(text)) = self.files.get(path) {
                let text = text.clone();

                if path.is_markdown_path() {
                    if self.md.as_ref().map(|md| md.path.as_deref()) != Some(Some(path)) {
                        self.set_markdown(Some(path.into()), &text, cx);
                    }
                } else if self.code.as_ref().map(|code| code.path.as_str()) != Some(path) {
                    self.set_code(path.into(), &text, cx);
                }
            }
            return;
        }

        if self.loading_files.contains(path) {
            return;
        }

        let rel = Path::new(path);
        let unsafe_path = rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            });

        let Some(worktree) = self.worktree.clone() else {
            return;
        };

        // Tree paths originate from git, so symlink escapes are accepted.
        if unsafe_path {
            self.files.insert(
                path.to_string(),
                FileContent::Failed("Cannot open file".into()),
            );
            cx.notify();
            return;
        }

        self.loading_files.insert(path.to_string());
        let path = path.to_string();
        let commit = self.commit.as_ref().map(|commit| commit.id.clone());

        self.label_commit(&path);
        #[cfg(not(target_arch = "wasm32"))]
        self.load_commit(&path, cx);

        let generation = self.generation;

        let task: Task<Result<(), Error>> = cx.spawn_in(window, async move |this, cx| {
            let path_for_read = path.clone();
            let content = cx
                .background_spawn(async move {
                    match commit {
                        Some(commit) => {
                            let cache = GitCache::global();
                            cache
                                .read_at(&worktree, &commit, Path::new(&path_for_read))
                                .await
                                .map(|bytes| {
                                    bytes.map_or_else(
                                        || FileContent::Failed("File is not in this commit".into()),
                                        FileContent::from_bytes,
                                    )
                                })
                        }
                        None => {
                            let full = worktree.join(&path_for_read);

                            let metadata = match std::fs::metadata(&full) {
                                Ok(metadata) => metadata,
                                Err(error) => return Err(anyhow::anyhow!("{}", error)),
                            };

                            if metadata.len() > MAX_PREVIEW_BYTES as u64 {
                                return Ok(FileContent::TooLarge);
                            }

                            let bytes = match std::fs::read(&full) {
                                Ok(bytes) => bytes,
                                Err(error) => return Err(anyhow::anyhow!("{}", error)),
                            };

                            Ok(FileContent::from_bytes(bytes))
                        }
                    }
                })
                .await;

            this.update_in(cx, |this, _window, cx| {
                if generation != this.generation {
                    return;
                }
                this.loading_files.remove(&path);

                match content {
                    Ok(kind) => {
                        if let FileContent::Text(text) = &kind {
                            if path.is_markdown_path() {
                                let same = this.md.as_ref().map(|md| md.path.as_deref())
                                    == Some(Some(path.as_str()));
                                if !same {
                                    this.set_markdown(Some(path.clone().into()), text, cx);
                                }
                            } else {
                                let same = this.code.as_ref().map(|code| code.path.as_str())
                                    == Some(path.as_str());
                                if !same {
                                    this.set_code(path.clone().into(), text, cx);
                                }
                            }
                            this.preview_bytes += text.len();
                        }
                        this.files.insert(path.clone(), kind);
                        this.file_order.push_back(path);
                        this.evict_previews();
                    }
                    Err(error) => {
                        this.files
                            .insert(path, FileContent::Failed(error.to_string()));
                    }
                }

                cx.notify();
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }

    fn evict_previews(&mut self) {
        while (self.files.len() > MAX_PREVIEWED_FILES
            || self.preview_bytes > MAX_PREVIEW_CACHE_BYTES)
            && self.file_order.len() > 1
        {
            let Some(path) = self.file_order.pop_front() else {
                break;
            };

            if Some(path.as_str()) == self.selected_file.as_deref() {
                self.file_order.push_back(path);
                continue;
            }

            if let Some(FileContent::Text(text)) = self.files.remove(&path) {
                self.preview_bytes -= text.len();
            }

            if self.md.as_ref().and_then(|md| md.path.as_deref()) == Some(path.as_str()) {
                self.md = None;
            }

            if self
                .code
                .as_ref()
                .is_some_and(|code| code.path.as_ref() == path.as_str())
            {
                self.code = None;
            }
            self.commits.remove(&path);
        }
    }

    /// A pinned tree labels every file with the commit being browsed.
    fn label_commit(&mut self, path: &str) {
        if let Some(commit) = &self.commit {
            self.commits.insert(path.to_string(), commit.clone());
        }
    }

    /// Queues a lookup of the commit that last touched `path`.
    #[cfg(not(target_arch = "wasm32"))]
    fn load_commit(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.commit.is_some()
            || self.commits.contains_key(path)
            || self.pending_commits.iter().any(|p| p == path)
        {
            return;
        }

        self.pending_commits.push(path.to_string());

        if !self.loading_commits {
            self.load_commits(cx);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn load_commits(&mut self, cx: &mut Context<Self>) {
        if self.pending_commits.is_empty() || self.loading_commits {
            return;
        }

        let Some(worktree) = self.worktree.clone() else {
            self.pending_commits.clear();
            return;
        };

        self.loading_commits = true;

        let paths = std::mem::take(&mut self.pending_commits);
        let generation = self.generation;

        let task: Task<Result<(), Error>> = cx.spawn(async move |this, cx| {
            let rels: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            let result = cx
                .background_spawn(async move {
                    Repo::open(&worktree).and_then(|repo| repo.last_commits(&rels))
                })
                .await;

            this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                this.loading_commits = false;

                match result {
                    Ok(found) => {
                        for (path, commit) in found {
                            this.commits
                                .insert(path.to_string_lossy().into_owned(), commit);
                        }
                    }
                    Err(error) => log::warn!("failed to load the last commits: {error}"),
                }

                if !this.pending_commits.is_empty() {
                    this.load_commits(cx);
                }

                cx.notify();
            })?;

            Ok(())
        });

        self.tasks.push(task);
    }
}

impl Render for RepoFilesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = Arc::clone(&self.rows);
        let selected = self.selected_index;

        Tree::new("repo-tree")
            .pr_2()
            .selected(selected)
            .items(move |_, _| Arc::clone(&rows))
            .on_change(cx.processor(|this, index: Option<usize>, window, cx| {
                if let Some(index) = index {
                    this.activate_row(index, window, cx);
                }
            }))
            .on_disclosure(cx.processor(|this, index: usize, _window, cx| {
                let id = this.rows.get(index).map(|row| row.key().to_string());
                if let Some(id) = id {
                    this.toggle_folder(&id);
                    cx.emit(RepoFilesEvent::Activated);
                    cx.notify();
                }
            }))
    }
}
