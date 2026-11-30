use std::path::PathBuf;

use crate::history::FileCommit;

pub struct WorktreeSnapshot {
    pub entries: Vec<PathBuf>,
    pub readme_path: Option<PathBuf>,
    pub readme: Option<Vec<u8>>,
    pub current_branch: Option<String>,
    pub head_commit: Option<FileCommit>,
    pub branches: Vec<String>,
    pub tags: Vec<String>,
}
