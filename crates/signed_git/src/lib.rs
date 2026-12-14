mod auth;
mod cache;
mod diff;
mod history;
mod nip34;
mod patch;
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) mod protocol;
#[cfg(not(target_arch = "wasm32"))]
mod repo;
#[cfg(not(target_arch = "wasm32"))]
mod scan;
mod sync;
#[cfg(target_arch = "wasm32")]
mod web;
mod worktree;

pub use auth::GitHttpAuth;
#[cfg(target_arch = "wasm32")]
pub use auth::WebHttpAuthorizer;
pub use cache::GitCache;
pub use diff::{CommitDiff, DiffHunk, DiffLine, DiffLineKind, DiffStatus, FileDiff};
pub use history::{CommitList, FileCommit, MAX_LISTED_COMMITS};
pub use nip34::{GraspSignals, Nip34Binding, Nip34Kind, Nip34Metadata};
pub use patch::PatchParser;
#[cfg(not(target_arch = "wasm32"))]
pub use repo::{LinkedWorktree, NostrOwner, NostrRepoUrl, Repo, RepoRefState};
#[cfg(not(target_arch = "wasm32"))]
pub use scan::LocalRepo;
pub use sync::{RefRejection, RepoSyncStatus};
#[cfg(target_arch = "wasm32")]
pub use web::WebRepo;
pub use worktree::WorktreeSnapshot;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) trait GixResultExt<T> {
    /// Converts a gix result into an `anyhow` result.
    fn into_anyhow(self) -> anyhow::Result<T>;
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> GixResultExt<T> for Result<T, gix::Error> {
    fn into_anyhow(self) -> anyhow::Result<T> {
        self.map_err(anyhow::Error::new)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T, E> GixResultExt<T> for Result<T, gix::Exn<E>>
where
    E: std::error::Error + Send + Sync + 'static,
{
    fn into_anyhow(self) -> anyhow::Result<T> {
        self.map_err(|exn| anyhow::Error::from(exn.into_error()))
    }
}
