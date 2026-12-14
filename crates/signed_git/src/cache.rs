use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use anyhow::Result;
#[cfg(target_arch = "wasm32")]
use anyhow::anyhow;
#[cfg(target_arch = "wasm32")]
use gpui::http_client::HttpClient;
use nostr::prelude::Url;
use signed_core::{Announcement, RepoAddr};

use crate::auth::GitHttpAuth;
#[cfg(not(target_arch = "wasm32"))]
use crate::repo::Repo;
#[cfg(target_arch = "wasm32")]
use crate::web::WebRepo;
use crate::{CommitDiff, CommitList, FileCommit, WorktreeSnapshot};

static GLOBAL: OnceLock<GitCache> = OnceLock::new();

#[cfg_attr(not(target_arch = "wasm32"), derive(Debug, Clone))]
pub struct GitCache {
    #[cfg(not(target_arch = "wasm32"))]
    root: PathBuf,
    #[cfg(not(target_arch = "wasm32"))]
    worktrees_root: PathBuf,
    #[cfg(not(target_arch = "wasm32"))]
    clone_locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
    #[cfg(target_arch = "wasm32")]
    http: Arc<dyn HttpClient>,
    #[cfg(target_arch = "wasm32")]
    mirrors: Mutex<HashMap<PathBuf, Arc<WebRepo>>>,
}

impl GitCache {
    /// Creates a cache rooted at `root`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(root: PathBuf) -> Self {
        let worktrees_root = root.join("worktrees");
        Self::with_worktrees_root(root, worktrees_root)
    }

    /// Creates a cache rooted at `root` with managed worktrees stored under `worktrees_root`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_worktrees_root(root: PathBuf, worktrees_root: PathBuf) -> Self {
        Self {
            root,
            worktrees_root,
            clone_locks: Arc::default(),
        }
    }

    /// Creates a cache that talks to mirrors through `http`.
    #[cfg(target_arch = "wasm32")]
    fn new(http: Arc<dyn HttpClient>) -> Self {
        Self {
            http,
            mirrors: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the cache root directory.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the managed worktrees root directory.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn worktrees_root(&self) -> &Path {
        &self.worktrees_root
    }

    /// Returns the managed worktrees directory for `addr`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn worktrees_dir(&self, addr: &RepoAddr) -> PathBuf {
        self.worktrees_root.join(Self::mirror_name(addr))
    }

    /// Returns the managed worktree path for pull request `branch` of `addr`.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn pr_worktree_path(&self, addr: &RepoAddr, branch: &str) -> PathBuf {
        self.worktrees_dir(addr).join(Self::sanitize_path_component(
            branch.strip_prefix("pr/").unwrap_or(branch),
        ))
    }

    /// Returns the cache path for a repository address.
    pub fn repo_path(&self, addr: &RepoAddr) -> PathBuf {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.root.join(Self::mirror_name(addr))
        }
        #[cfg(target_arch = "wasm32")]
        {
            Self::mirror_name(addr)
        }
    }

    /// The `<owner hex>/<identifier>-<fnv>` part that identifies `addr` inside the cache.
    pub(crate) fn mirror_name(addr: &RepoAddr) -> PathBuf {
        let identifier = addr.identifier();
        PathBuf::from(addr.public_key().to_hex()).join(format!(
            "{}-{}",
            Self::sanitize_path_component(identifier),
            {
                let mut hash: u64 = 0xcbf29ce484222325;
                for byte in identifier.as_bytes() {
                    hash ^= u64::from(*byte);
                    hash = hash.wrapping_mul(0x100000001b3);
                }
                format!("{hash:016x}")
            },
        ))
    }

    /// Opens the cached repository, or `None` when it is not cloned yet.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open(&self, addr: &RepoAddr) -> Result<Option<Repo>> {
        let path = self.repo_path(addr);
        match gix::open(&path) {
            Ok(repo) => Ok(Some(Repo::new(repo))),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Returns the mirror opened for `addr` in this page, or `None` when there is none.
    #[cfg(target_arch = "wasm32")]
    pub fn open(&self, addr: &RepoAddr) -> Result<Option<Arc<WebRepo>>> {
        Ok(self.locked().get(&self.repo_path(addr)).cloned())
    }

    /// Returns the clone lock for `path`, creating it on first use.
    #[cfg(not(target_arch = "wasm32"))]
    fn clone_lock(&self, path: &Path) -> Arc<Mutex<()>> {
        let mut locks = self
            .clone_locks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(locks.entry(path.to_path_buf()).or_default())
    }

    /// Returns the cached repository, cloning from one of `clone_urls` on first use.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn ensure_clone<U: AsRef<str>>(
        &self,
        addr: &RepoAddr,
        clone_urls: &[U],
        auth: Option<&GitHttpAuth>,
    ) -> Result<Repo> {
        let path = self.repo_path(addr);

        // Lock the clone lock for this path to prevent concurrent clones.
        let clone_lock = self.clone_lock(&path);
        let _clone_guard = clone_lock.lock().unwrap_or_else(PoisonError::into_inner);

        // Refreshes the cached repository if it is already cloned, or clones it from one of `clone_urls` otherwise.
        if let Ok(Some(repo)) = self.open(addr) {
            if let Err(error) = repo.fetch(auth) {
                log::warn!("failed to refresh the cached repository: {error:#}");
            }
            return Ok(repo);
        }

        // Create the parent directory if it does not exist.
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Remove the cached clone if it exists but is unusable.
        if path.exists() {
            log::warn!("removing unusable cached clone at {}", path.display());
            std::fs::remove_dir_all(&path)?;
        }

        Repo::clone(clone_urls, &path, auth)
    }

    /// Returns the mirror of `addr`, contacting the first of `clone_urls` that answers.
    #[cfg(target_arch = "wasm32")]
    pub async fn ensure_clone(
        &self,
        addr: &RepoAddr,
        clone_urls: &[Url],
        auth: Option<&GitHttpAuth>,
    ) -> Result<Arc<WebRepo>> {
        if let Some(mirror) = self.open(addr)? {
            return Ok(mirror);
        }

        let mirror =
            Arc::new(WebRepo::open(Arc::clone(&self.http), clone_urls, auth.cloned()).await?);

        let mut mirrors = self.locked();

        Ok(Arc::clone(
            mirrors.entry(self.repo_path(addr)).or_insert(mirror),
        ))
    }

    /// Removes the cached mirror for `addr` from disk or memory.
    pub fn evict(&self, addr: &RepoAddr) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let path = self.repo_path(addr);
            let clone_lock = self.clone_lock(&path);
            let _clone_guard = clone_lock.lock().unwrap_or_else(PoisonError::into_inner);

            if let Err(error) = std::fs::remove_dir_all(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!(
                    "failed to evict cached repository at {}: {error}",
                    path.display()
                );
            }

            let worktrees = self.worktrees_dir(addr);
            if let Err(error) = std::fs::remove_dir_all(&worktrees)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!(
                    "failed to evict worktrees at {}: {error}",
                    worktrees.display()
                );
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.locked().remove(&self.repo_path(addr));
        }
    }

    /// Re-lists the refs of the mirror at `key`; `true` when HEAD moved.
    #[cfg(target_arch = "wasm32")]
    pub async fn refresh(&self, key: &Path) -> Result<bool> {
        self.mirror(key)?.refresh().await
    }

    /// The commit `r#ref` of the mirror at `key` points at, or `None` when unadvertised.
    #[cfg(target_arch = "wasm32")]
    pub async fn resolve_ref(&self, key: &Path, r#ref: &str) -> Result<Option<FileCommit>> {
        self.mirror(key)?.resolve_ref(r#ref).await
    }

    #[cfg(target_arch = "wasm32")]
    fn locked(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Arc<WebRepo>>> {
        self.mirrors.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(target_arch = "wasm32")]
    fn mirror(&self, key: &Path) -> Result<Arc<WebRepo>> {
        self.locked()
            .get(key)
            .cloned()
            .ok_or_else(|| anyhow!("{} is not opened in this page", key.display()))
    }

    /// Maps untrusted relay content onto a safe single path component.
    pub fn sanitize_path_component(id: &str) -> String {
        let sanitized: String = id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect();

        if sanitized == "." || sanitized == ".." {
            return "_".to_owned();
        }

        sanitized
    }

    /// Returns the `owner/identifier` namespace used for fork checkouts.
    pub fn fork_namespace(announcement: &Announcement) -> String {
        format!(
            "{}/{}",
            announcement.owner.to_hex(),
            Self::sanitize_path_component(&announcement.id)
        )
    }

    /// Installs the process-wide cache rooted at `root`; later calls keep the first one.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn install_global(root: impl Into<PathBuf>) {
        if GLOBAL.set(Self::new(root.into())).is_err() {
            log::warn!("git cache root is already set, keeping the first one");
        }
    }

    /// Installs the process-wide cache rooted at `root` with worktrees under `worktrees_root`; later calls keep the first one.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn install_global_with_worktrees(
        root: impl Into<PathBuf>,
        worktrees_root: impl Into<PathBuf>,
    ) {
        if GLOBAL
            .set(Self::with_worktrees_root(
                root.into(),
                worktrees_root.into(),
            ))
            .is_err()
        {
            log::warn!("git cache root is already set, keeping the first one");
        }
    }

    /// Installs the page-wide cache talking through `http`; later calls keep the first one.
    #[cfg(target_arch = "wasm32")]
    pub fn install_global(http: Arc<dyn HttpClient>) {
        if GLOBAL.set(Self::new(http)).is_err() {
            log::warn!("git cache is already set, keeping the first one");
        }
    }

    /// The cache installed by [`Self::install_global`].
    pub fn global() -> &'static Self {
        GLOBAL
            .get()
            .expect("git cache is initialized by signed_state::init")
    }

    /// Returns the installed process-wide cache, or `None` when not initialized.
    pub fn try_global() -> Option<&'static Self> {
        GLOBAL.get()
    }

    /// A folder name for a checkout of `name`, `repository` when nothing safe is left.
    pub fn checkout_name(name: &str) -> String {
        let name = Self::sanitize_path_component(name);

        if name.is_empty() {
            "repository".to_owned()
        } else {
            name
        }
    }

    /// Makes the repository of `addr` readable and returns the key its content is read through.
    pub async fn ensure_mirror(
        &self,
        addr: &RepoAddr,
        clone_urls: &[Url],
        auth: Option<&GitHttpAuth>,
    ) -> Result<PathBuf> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.ensure_clone(addr, clone_urls, auth)?;
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.ensure_clone(addr, clone_urls, auth).await?;
        }
        Ok(self.repo_path(addr))
    }

    /// The worktree or mirror state of the repository at `key`.
    pub async fn snapshot(&self, key: &Path) -> Result<WorktreeSnapshot> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.snapshot()
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.snapshot().await
        }
    }

    /// The HEAD commit id of the repository at `key`, or `None` without commits.
    pub async fn head(&self, key: &Path) -> Result<Option<String>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Ok(Repo::open(key)?.head())
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(self.mirror(key)?.head())
        }
    }

    /// Lists at most `MAX_LISTED_COMMITS` commits of the repository at `key` plus the real total.
    pub async fn all_commits(&self, key: &Path) -> Result<CommitList> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.all_commits()
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.all_commits().await
        }
    }

    /// The commit `id` of the repository at `key`, or `None` when unknown.
    pub async fn commit(&self, key: &Path, id: &str) -> Result<Option<FileCommit>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.commit(id)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.commit(id).await
        }
    }

    /// The change `id` introduces in the repository at `key`.
    pub async fn commit_diff(&self, key: &Path, id: &str) -> Result<CommitDiff> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.commit_diff(id)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.commit_diff(id).await
        }
    }

    /// The tree change from `base` to `tip` in the repository at `key`.
    pub async fn range_diff(&self, key: &Path, base: &str, tip: &str) -> Result<CommitDiff> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.range_diff(base, tip)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.range_diff(base, tip).await
        }
    }

    /// The commits in `base..tip` of the repository at `key`, newest first.
    pub async fn commit_range(&self, key: &Path, base: &str, tip: &str) -> Result<Vec<FileCommit>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.commit_range(base, tip)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.commit_range(base, tip).await
        }
    }

    /// The merge base of `a` and `b` in the repository at `key`, or `None` for unrelated histories.
    pub async fn merge_base(&self, key: &Path, a: &str, b: &str) -> Result<Option<String>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.merge_base(a, b)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.merge_base(a, b).await
        }
    }

    /// Every path in the tree of commit `id` in the repository at `key`, directories first.
    pub async fn entries_at(&self, key: &Path, id: &str) -> Result<Vec<PathBuf>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.entries_at(id)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.entries_at(id).await
        }
    }

    /// The file at `rel` in the tree of commit `id` of the repository at `key`, or `None`.
    pub async fn read_at(&self, key: &Path, id: &str, rel: &Path) -> Result<Option<Vec<u8>>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Repo::open(key)?.read_at(id, rel)
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.mirror(key)?.read_at(id, rel).await
        }
    }
}
