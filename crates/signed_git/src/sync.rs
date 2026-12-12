use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSyncStatus {
    /// The checked-out branch, `None` when detached.
    pub head: Option<String>,
    /// Commit ids reachable from HEAD but not from the Nostr state refs, newest first.
    pub ahead_commits: Vec<String>,
    /// HEAD commit id when the checked-out branch diverged from its Nostr state tip (requires force push).
    pub diverged_head: Option<String>,
}

/// Why a non-forced ref update was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefRejection {
    /// The remote branch tip is not an ancestor of the pushed commit.
    NonFastForward { name: String, remote: String },
    /// A remote tag already exists with a different target.
    TagExists { name: String, remote: String },
}

impl fmt::Display for RefRejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFastForward { name, .. } => write!(f, "{name} (non-fast-forward)"),
            Self::TagExists { name, .. } => write!(f, "{name} (tag already exists)"),
        }
    }
}
