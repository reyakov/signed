#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSyncStatus {
    /// The checked-out branch, `None` when detached.
    pub head: Option<String>,
    /// Commit ids reachable from HEAD but not from the Nostr state refs, newest first.
    pub ahead_commits: Vec<String>,
}
