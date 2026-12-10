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

impl WorktreeSnapshot {
    /// The top-level README among `entries`, preferring markdown extensions.
    pub fn pick_readme(entries: &[PathBuf]) -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = entries
            .iter()
            .filter(|path| {
                path.components().count() == 1
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.to_ascii_lowercase().starts_with("readme"))
            })
            .cloned()
            .collect();

        candidates.sort_by_key(|path| {
            let ext = path
                .extension()
                .map(|e| e.to_string_lossy().to_ascii_lowercase());

            match ext.as_deref() {
                Some("md") => 0,
                Some("markdown") => 1,
                Some("mdown") => 2,
                Some("mkdn") => 3,
                Some(_) => 5,
                None => 4,
            }
        });

        candidates.into_iter().next()
    }
}
