use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::WalkBuilder;

use crate::nip34::Nip34Binding;
use crate::repo::Repo;

const SCAN_MAX_DEPTH: usize = 12;

#[derive(Debug, Clone)]
pub struct LocalRepo {
    pub path: PathBuf,
    pub nip34: Option<Nip34Binding>,
    /// The `origin` fetch URL, when the repository has one.
    pub origin: Option<String>,
    /// The first commit of the history, the announcement's `euc`.
    pub root_commit: Option<String>,
}

impl LocalRepo {
    /// Finds git repositories under `root` up to `SCAN_MAX_DEPTH` deep, without descending into them.
    pub fn find_all(root: &Path) -> Vec<Self> {
        let Ok(root) = root.canonicalize() else {
            return Vec::new();
        };

        let found = Arc::new(Mutex::new(Vec::<PathBuf>::new()));

        let walker = WalkBuilder::new(&root)
            .max_depth(Some(SCAN_MAX_DEPTH))
            .require_git(false)
            .filter_entry({
                let found = found.clone();
                move |entry| {
                    let Some(kind) = entry.file_type() else {
                        return true;
                    };

                    if !kind.is_dir() {
                        return true;
                    }

                    if entry.file_name() == std::ffi::OsStr::new(".git") {
                        return false;
                    }

                    let dir = entry.path();

                    if dir.join(".git").exists() {
                        match found.lock() {
                            Ok(mut repos) => repos.push(dir.to_path_buf()),
                            Err(poisoned) => poisoned.into_inner().push(dir.to_path_buf()),
                        }
                        return false;
                    }

                    true
                }
            })
            .build();

        for _ in walker {}

        let mut repos = match found.lock() {
            Ok(mut repos) => std::mem::take(&mut *repos),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };

        repos.sort();
        repos
            .into_iter()
            .map(|path| {
                let repo = Repo::open(&path).ok();
                LocalRepo {
                    nip34: repo.as_ref().and_then(|repo| repo.nip34_binding()),
                    origin: repo
                        .as_ref()
                        .and_then(|repo| repo.origin_url().ok().flatten()),
                    root_commit: repo
                        .as_ref()
                        .and_then(|repo| repo.root_commit().ok().flatten()),
                    path,
                }
            })
            .collect()
    }
}
