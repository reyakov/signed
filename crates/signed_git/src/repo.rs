use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use gix::bstr::ByteSlice;
use gix::diff::blob::UnifiedDiff;
use gix::interrupt::IS_INTERRUPTED;
use gix::path::from_bstr;
use gix::progress::Discard;
use nostr::prelude::*;
use percent_encoding::percent_decode_str;

use crate::GixResultExt as _;
use crate::auth::GitHttpAuth;
use crate::diff::{CommitDiff, DiffStatus, FileDiff, HunkCollector};
use crate::history::{CommitList, FileCommit, MAX_LISTED_COMMITS};
use crate::nip34::{GraspSignals, Nip34Binding, Nip34Json, Nip34Kind, Nip34Metadata};
use crate::sync::{RefRejection, RepoSyncStatus};
use crate::worktree::WorktreeSnapshot;

const OBJECT_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoRefState {
    pub refs: Vec<(String, String)>,
    pub head: Option<String>,
}

impl RepoRefState {
    /// Creates a ref state from its refs and current branch.
    fn new(refs: Vec<(String, String)>, head: Option<String>) -> Self {
        Self { refs, head }
    }
}

/// The owner named by a `nostr://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NostrOwner {
    PublicKey(PublicKey),
    /// A NIP-05 address to look up before the owner is known.
    Nip05(Nip05Address),
}

impl NostrOwner {
    /// The public key, `None` for a NIP-05 address.
    pub fn public_key(&self) -> Option<PublicKey> {
        match self {
            Self::PublicKey(public_key) => Some(*public_key),
            Self::Nip05(_) => None,
        }
    }
}

/// The parts of a `nostr://` repository URL (NIP-34, "Nostr Clone URL format").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NostrRepoUrl {
    pub owner: NostrOwner,
    /// The `d` tag of the repository announcement, percent-decoded.
    pub identifier: String,
    /// The grasp relays the URL hints at, `wss://` restored.
    pub relays: Vec<RelayUrl>,
}

/// A worktree registered with a git repository, parsed from `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedWorktree {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub bare: bool,
    pub prunable: bool,
    pub is_main: bool,
}

pub struct Repo {
    pub(crate) inner: gix::Repository,
}

impl Repo {
    /// Wraps an already opened gix repository.
    pub(crate) fn new(inner: gix::Repository) -> Self {
        Self { inner }
    }

    /// Opens the repository at `workdir` with the object cache that diffs and walks need.
    pub fn open(workdir: &Path) -> Result<Self> {
        let mut repo = gix::open(workdir)?;
        repo.object_cache_size_if_unset(OBJECT_CACHE_BYTES);
        Ok(Self::new(repo))
    }

    /// Discovers the repository containing `path`, including subdirectories and linked worktrees.
    pub fn discover(path: &Path) -> Result<Self> {
        let mut repo = gix::discover(path)?;
        repo.object_cache_size_if_unset(OBJECT_CACHE_BYTES);
        Ok(Self::new(repo))
    }

    /// Initializes a repository at `path` with a README and an initial commit.
    pub fn init(path: &Path, name: &str, description: &str) -> Result<String> {
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        std::fs::create_dir_all(path)?;
        let repo = gix::init(path)?;

        let (signature, mut time_buf) = Self::repository_signature();

        let signature = signature.to_ref(&mut time_buf);
        let head = gix::refs::FullName::try_from("HEAD")?;

        repo.edit_references_as(
            [RefEdit {
                change: Change::Update {
                    log: LogChange {
                        mode: RefLog::AndReference,
                        force_create_reflog: false,
                        message: "checkout: moving to main".into(),
                    },
                    expected: PreviousValue::Any,
                    new: gix::refs::Target::Symbolic(
                        gix::refs::FullName::try_from("refs/heads/main")
                            .map_err(|e| anyhow::anyhow!("invalid ref name: {e}"))?,
                    ),
                },
                name: head,
                deref: false,
            }],
            Some(signature),
        )?;

        let readme = if description.trim().is_empty() {
            format!("# {name}\n")
        } else {
            format!("# {name}\n\n{description}\n")
        };

        std::fs::write(path.join("README.md"), &readme)?;

        let blob = repo.write_object(gix::objs::Blob {
            data: readme.into_bytes(),
        })?;

        let tree = repo.write_object(gix::objs::Tree {
            entries: vec![gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Blob.into(),
                filename: gix::bstr::BString::from("README.md"),
                oid: blob.into(),
            }],
        })?;

        let commit = repo.commit_as(
            signature,
            signature,
            "HEAD",
            "Initial commit",
            tree,
            Vec::<gix::ObjectId>::new(),
        )?;

        let mut index = repo.index_from_tree(&tree)?;
        index
            .write(gix::index::write::Options::default(), Default::default())
            .into_anyhow()?;

        Ok(commit.to_string())
    }

    /// Clones the first working URL into `path` and fetches the NIP-34 refs.
    pub fn clone<U: AsRef<str>>(
        clone_urls: &[U],
        path: &Path,
        auth: Option<&GitHttpAuth>,
    ) -> Result<Self> {
        if path.exists() {
            anyhow::bail!("destination {} already exists", path.display());
        }

        let mut last_error = None;
        for url in clone_urls {
            match Self::clone_from(url.as_ref(), path, auth) {
                Ok(repo) => return Ok(repo),
                Err(error) => last_error = Some(error),
            }
        }

        match last_error {
            Some(error) => Err(error).context("failed to clone from any mirror"),
            None => anyhow::bail!("no clone URLs provided"),
        }
    }

    /// Clones a single URL into `path`.
    fn clone_from(url: &str, path: &Path, auth: Option<&GitHttpAuth>) -> Result<Self> {
        let transport_url = Self::transport_url(url);
        let extra_header = auth.and_then(|auth| auth.extra_header(&transport_url));
        let parsed_url = gix::url::parse(transport_url.as_str()).into_anyhow()?;

        let mut prepare =
            gix::prepare_clone(parsed_url, path)?.with_fetch_options(Self::nostr_fetch_options()?);

        if let Some(header) = extra_header {
            let url_for_options = transport_url;
            prepare = prepare.configure_connection(move |connection| {
                Self::apply_http_auth(connection, &url_for_options, Some(&header))
            });
        }

        let (mut checkout, _fetch) = prepare.fetch_then_checkout(Discard, &IS_INTERRUPTED)?;
        let (repo, _checkout) = checkout.main_worktree(Discard, &IS_INTERRUPTED)?;

        Ok(Self::new(repo))
    }

    /// Attaches an HTTP `Authorization` header to a `gix` remote connection when present.
    fn apply_http_auth(
        connection: &mut gix::remote::Connection<
            '_,
            '_,
            '_,
            Box<dyn gix::protocol::transport::client::blocking_io::Transport + Send>,
        >,
        url: &str,
        extra_header: Option<&str>,
    ) -> gix::Result<()> {
        let Some(header) = extra_header else {
            return Ok(());
        };

        let remote = connection.remote();
        let options = remote.repo().transport_options(
            gix::bstr::BStr::new(url),
            remote.name().map(gix::remote::Name::as_bstr),
        )?;

        if let Some(mut boxed) = options {
            if let Some(http_options) =
                boxed.downcast_mut::<gix::protocol::transport::client::blocking_io::http::Options>()
            {
                http_options.extra_headers.push(header.to_owned());
            }
            connection.set_transport_options(boxed);
        }

        Ok(())
    }

    /// Returns the underlying gix repository.
    pub fn inner(&self) -> &gix::Repository {
        &self.inner
    }

    /// Returns the worktree directory, or `None` for a bare repository.
    pub fn workdir(&self) -> Option<&Path> {
        self.inner.workdir()
    }

    /// Returns the worktree directory, or `.` for a bare repository.
    pub(crate) fn workdir_or_dot(&self) -> &Path {
        self.inner.workdir().unwrap_or_else(|| Path::new("."))
    }

    /// Returns the worktree directory, or the git directory for a bare repository.
    fn git_dir_or_workdir(&self) -> &Path {
        self.inner.workdir().unwrap_or_else(|| self.inner.git_dir())
    }

    /// Returns the HEAD commit id, or `None` for an unborn HEAD.
    pub fn head(&self) -> Option<String> {
        self.inner.head_id().ok().map(|id| id.to_string())
    }

    /// Returns the merge base of `a` and `b`, or `None` for unrelated histories.
    pub fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        let a = self.inner.rev_parse_single(a.as_bytes())?;
        let b = self.inner.rev_parse_single(b.as_bytes())?;
        let bases = self.inner.merge_bases_many(a.detach(), &[b.detach()])?;
        Ok(bases.first().map(|id| id.to_string()))
    }

    /// Resolves `revision` to an object id, like `git rev-parse`.
    pub fn resolve(&self, revision: &str) -> Result<String> {
        Ok(self
            .inner
            .rev_parse_single(revision.as_bytes())?
            .detach()
            .to_string())
    }

    /// Whether `ancestor` is reachable from `descendant`, like `git merge-base --is-ancestor`.
    pub fn is_ancestor(&self, ancestor: &str, descendant: &str) -> Result<bool> {
        let ancestor = self.inner.rev_parse_single(ancestor.as_bytes())?;
        let descendant = self.inner.rev_parse_single(descendant.as_bytes())?;

        Ok(self
            .inner
            .is_ancestor(ancestor.detach(), descendant.detach())?)
    }

    /// Returns `Ok(None)` when updating `name` from `remote_oid` to `local_oid` is allowed without `--force`,
    /// or `Ok(Some(rejection))` when `--force` is required.
    pub fn check_fast_forward(
        &self,
        name: &str,
        remote_oid: &str,
        local_oid: &str,
    ) -> Result<Option<RefRejection>> {
        if remote_oid == local_oid {
            return Ok(None);
        }

        if name.starts_with("refs/tags/") {
            return Ok(Some(RefRejection::TagExists {
                name: name.to_owned(),
                remote: remote_oid.to_owned(),
            }));
        }

        if name.starts_with("refs/heads/") {
            let local = self
                .inner
                .rev_parse_single(local_oid.as_bytes())?
                .object()?
                .peel_to_commit()?
                .id()
                .detach();
            let Ok(remote) = self
                .inner
                .rev_parse_single(remote_oid.as_bytes())
                .ok()
                .and_then(|id| id.object().ok())
                .and_then(|object| object.peel_to_commit().ok())
                .map(|commit| commit.id().detach())
                .ok_or(())
            else {
                return Ok(Some(RefRejection::NonFastForward {
                    name: name.to_owned(),
                    remote: remote_oid.to_owned(),
                }));
            };

            if self.inner.is_ancestor(remote, local)? {
                return Ok(None);
            }

            return Ok(Some(RefRejection::NonFastForward {
                name: name.to_owned(),
                remote: remote_oid.to_owned(),
            }));
        }

        Ok(None)
    }

    /// Lists commit ids reachable from HEAD but not `base`, oldest first.
    pub fn commits_since(&self, base: Option<&str>) -> Result<Vec<String>> {
        let head = match self.inner.head_id() {
            Ok(head) => head,
            Err(_) if base.is_none() => return Ok(Vec::new()),
            Err(e) => return Err(e).context("repository has no commits"),
        };

        let mut walk =
            self.inner
                .rev_walk([head])
                .sorting(gix::revision::walk::Sorting::ByCommitTime(
                    gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
                ));
        if let Some(base) = base {
            let base = self.inner.rev_parse_single(base.as_bytes())?;
            walk = walk.with_hidden([base]);
        }

        let mut commits = Vec::new();

        for info in walk.all()? {
            commits.push(info?.id().to_string());
        }

        commits.reverse();

        Ok(commits)
    }

    /// Returns the first commit of the history, or `None` without commits.
    pub fn root_commit(&self) -> Result<Option<String>> {
        let Ok(head) = self.inner.head_id() else {
            return Ok(None);
        };

        for info in self
            .inner
            .rev_walk([head])
            .sorting(gix::revision::walk::Sorting::ByCommitTime(
                gix::traverse::commit::simple::CommitTimeOrder::NewestFirst,
            ))
            .all()?
        {
            let info = info?;
            if info.parent_ids().next().is_none() {
                return Ok(Some(info.id().to_string()));
            }
        }

        Ok(None)
    }

    /// Lists sorted ref names equal to or nested under `prefix`.
    pub fn refs_with_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let pattern = prefix.trim_end_matches('/');
        let mut names = Vec::new();

        for reference in self.inner.references()?.all()? {
            let reference = reference.map_err(|error| anyhow::anyhow!("{error}"))?;
            let name = String::from_utf8_lossy(reference.name().as_bstr()).into_owned();

            let under_pattern = name
                .strip_prefix(pattern)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));

            if under_pattern {
                names.push(name);
            }
        }

        names.sort();

        Ok(names)
    }

    /// Deletes every ref under `prefix`.
    pub fn delete_refs_with_prefix(&self, prefix: &str) -> Result<()> {
        use gix::refs::transaction::{Change, PreviousValue, RefEdit, RefLog};

        let refs = self.refs_with_prefix(prefix)?;
        if refs.is_empty() {
            return Ok(());
        }

        let edits: Vec<RefEdit> = refs
            .iter()
            .map(|name| {
                let full = gix::refs::FullName::try_from(name.as_str())
                    .map_err(|e| anyhow::anyhow!("invalid ref name {name}: {e}"))?;
                Ok(RefEdit {
                    change: Change::Delete {
                        expected: PreviousValue::Any,
                        log: RefLog::AndReference,
                    },
                    name: full,
                    deref: false,
                })
            })
            .collect::<Result<Vec<_>>>()?;

        self.inner.edit_references(edits)?;

        Ok(())
    }

    /// Returns the checked out branch name, or `None` when detached.
    pub fn current_branch(&self) -> Option<String> {
        let head = self.inner.head().ok()?;
        let name = head.referent_name()?;
        Some(String::from_utf8_lossy(name.shorten()).into_owned())
    }

    /// Lists sorted local branch names.
    pub fn branches(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for reference in self.inner.references()?.local_branches()? {
            let reference = reference.map_err(|error| anyhow::anyhow!("{error}"))?;
            names.push(String::from_utf8_lossy(reference.name().shorten()).into_owned());
        }
        names.sort();
        Ok(names)
    }

    /// Snapshots branch and tag refs with their oids plus the current branch.
    pub fn ref_state(&self) -> Result<RepoRefState> {
        let mut refs = Vec::new();

        for reference in self.inner.references()?.local_branches()? {
            let reference = reference.map_err(|error| anyhow::anyhow!("{error}"))?;
            refs.push((
                String::from_utf8_lossy(reference.name().as_bstr()).into_owned(),
                reference.id().to_string(),
            ));
        }

        for reference in self.inner.references()?.tags()? {
            let reference = reference.map_err(|error| anyhow::anyhow!("{error}"))?;
            refs.push((
                String::from_utf8_lossy(reference.name().as_bstr()).into_owned(),
                reference.id().to_string(),
            ));
        }
        refs.sort();

        let head = match self.inner.head() {
            Ok(head) => head
                .referent_name()
                .filter(|name| name.as_bstr().starts_with(b"refs/heads/"))
                .map(|name| String::from_utf8_lossy(name.shorten()).into_owned()),
            Err(_) => None,
        };

        Ok(RepoRefState::new(refs, head))
    }

    /// Fast-forwards local branches to their origin counterparts, reporting any move.
    pub fn fast_forward_branches(&self) -> Result<bool> {
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        if self.workdir().is_none() {
            return Ok(false);
        }

        let current = self.current_branch();
        let heads = self.refs_with_prefix("refs/heads")?;

        let (signature, mut time_buf) = Self::repository_signature();
        let signature = signature.to_ref(&mut time_buf);

        let mut moved = false;

        for head in heads {
            let Some(branch) = head.strip_prefix("refs/heads/") else {
                continue;
            };

            let remote = format!("refs/remotes/origin/{branch}");
            let Ok(mut remote_reference) = self.inner.find_reference(&remote) else {
                continue;
            };

            let Ok(mut local_reference) = self.inner.find_reference(&head) else {
                continue;
            };

            let Ok(remote_oid) = remote_reference.peel_to_id() else {
                continue;
            };

            let Ok(local_oid) = local_reference.peel_to_id() else {
                continue;
            };

            let remote_oid = remote_oid.detach();
            let local_oid = local_oid.detach();

            if local_oid == remote_oid {
                continue;
            }

            let fast_forward = match self.inner.is_ancestor(local_oid, remote_oid) {
                Ok(fast_forward) => fast_forward,
                Err(error) => {
                    log::warn!("could not compare {branch} with origin: {error:#}");
                    continue;
                }
            };

            if !fast_forward {
                continue;
            }

            let full = gix::refs::FullName::try_from(head.as_str())
                .map_err(|e| anyhow::anyhow!("invalid ref name: {e}"))?;

            let edit = |new: gix::refs::Target| RefEdit {
                change: Change::Update {
                    log: LogChange {
                        mode: RefLog::AndReference,
                        force_create_reflog: false,
                        message: format!("merge {remote}: Fast-forward").into(),
                    },
                    expected: PreviousValue::ExistingMustMatch(gix::refs::Target::Object(
                        local_oid,
                    )),
                    new,
                },
                name: full.clone(),
                deref: false,
            };

            if current.as_deref() == Some(branch) {
                if self.is_dirty() {
                    continue;
                }

                let tree = self.inner.find_object(remote_oid)?.peel_to_tree()?.id;

                self.force_checkout(&tree)?;

                self.inner.edit_references_as(
                    [edit(gix::refs::Target::Object(remote_oid))],
                    Some(signature),
                )?;

                moved = true;
            } else {
                self.inner.edit_references_as(
                    [edit(gix::refs::Target::Object(remote_oid))],
                    Some(signature),
                )?;

                moved = true;
            }
        }

        Ok(moved)
    }

    /// Diffs a commit against its first parent, skipping trees and submodules.
    pub fn commit_diff(&self, id: &str) -> Result<CommitDiff> {
        let commit_id = self.inner.rev_parse_single(id.as_bytes())?;
        let commit = commit_id.object()?.into_commit();
        let new_tree = commit.tree()?;
        let old_tree = match commit.parent_ids().next() {
            Some(parent) => Some(parent.object()?.into_commit().tree()?),
            None => None,
        };
        Self::tree_diff(self, old_tree.as_ref(), &new_tree)
    }

    /// Produces the unified diff of a commit against its first parent, as `git show` prints it.
    pub fn commit_patch(&self, id: &str) -> Result<String> {
        let output = Self::run_git(
            self.workdir_or_dot(),
            &["show", "--format=", "--first-parent", id],
            "git show",
        )?;

        if !output.status.success() {
            bail!(
                "git show failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Diffs the trees of `base` and `tip` directly, files sorted by path.
    pub fn range_diff(&self, base: &str, tip: &str) -> Result<CommitDiff> {
        let base_tree = self
            .inner
            .rev_parse_single(base.as_bytes())?
            .object()?
            .into_commit()
            .tree()?;
        let tip_tree = self
            .inner
            .rev_parse_single(tip.as_bytes())?
            .object()?
            .into_commit()
            .tree()?;
        Self::tree_diff(self, Some(&base_tree), &tip_tree)
    }

    /// Produces file diffs between two trees, skipping trees and submodules.
    fn tree_diff(
        repo: &Repo,
        old_tree: Option<&gix::Tree<'_>>,
        new_tree: &gix::Tree<'_>,
    ) -> Result<CommitDiff> {
        use gix::diff::blob::platform::prepare_diff::Operation;
        use gix::object::tree::diff::Change;
        use gix::objs::tree::EntryKind;

        let changes = repo
            .inner
            .diff_tree_to_tree(old_tree, Some(new_tree), None)?;

        let mut cache = repo.inner.diff_resource_cache_for_tree_diff()?;
        let mut files = Vec::new();

        for change in changes {
            let attached = Change::from_change_ref(change.to_ref(), &repo.inner, &repo.inner);

            let (path, old_path, status) = match attached {
                Change::Addition {
                    location,
                    entry_mode,
                    ..
                } if !matches!(entry_mode.kind(), EntryKind::Tree | EntryKind::Commit) => {
                    (location.to_owned(), None, DiffStatus::Added)
                }
                Change::Deletion {
                    location,
                    entry_mode,
                    ..
                } if !matches!(entry_mode.kind(), EntryKind::Tree | EntryKind::Commit) => {
                    (location.to_owned(), None, DiffStatus::Deleted)
                }
                Change::Modification {
                    location,
                    previous_entry_mode,
                    entry_mode,
                    ..
                } if !matches!(entry_mode.kind(), EntryKind::Tree | EntryKind::Commit)
                    && !matches!(
                        previous_entry_mode.kind(),
                        EntryKind::Tree | EntryKind::Commit
                    ) =>
                {
                    (location.to_owned(), None, DiffStatus::Modified)
                }
                Change::Rewrite {
                    location,
                    source_location,
                    source_entry_mode,
                    entry_mode,
                    copy,
                    ..
                } if !matches!(entry_mode.kind(), EntryKind::Tree | EntryKind::Commit)
                    && !matches!(
                        source_entry_mode.kind(),
                        EntryKind::Tree | EntryKind::Commit
                    ) =>
                {
                    let status = if copy {
                        DiffStatus::Copied
                    } else {
                        DiffStatus::Renamed
                    };
                    (
                        location.to_owned(),
                        Some(source_location.to_owned()),
                        status,
                    )
                }
                _ => continue,
            };

            let platform = attached.diff(&mut cache)?;
            let outcome = platform.resource_cache.prepare_diff().into_anyhow()?;

            let (binary, hunks, insertions, deletions) = match outcome.operation {
                Operation::InternalDiff { algorithm, change } => {
                    let input = change.patch_input();
                    let diff = gix::diff::blob::diff_with_slider_heuristics(algorithm, &input);

                    let mut hunks = Vec::new();
                    let mut insertions = 0usize;
                    let mut deletions = 0usize;

                    let collector = HunkCollector::new(&mut hunks, &mut insertions, &mut deletions);
                    UnifiedDiff::new(&diff, &input, collector, Default::default()).consume()?;

                    (false, hunks, insertions, deletions)
                }
                Operation::SourceOrDestinationIsBinary => (true, Vec::new(), 0, 0),
                Operation::NeitherExists => {
                    bail!("tried to diff resources that are both considered removed")
                }
                Operation::ExternalCommand { .. } => {
                    unreachable!("external diff drivers are disabled")
                }
            };

            files.push(FileDiff::new(
                String::from_utf8_lossy(&path).into_owned(),
                old_path.map(|p| String::from_utf8_lossy(&p).into_owned()),
                status,
                insertions,
                deletions,
                binary,
                hunks,
            ));
        }

        files.sort_by(|a, b| a.path.cmp(&b.path));

        Ok(CommitDiff::new(files))
    }

    /// Finds the newest commit touching each path, skipping paths never committed.
    pub fn last_commits(&self, rels: &[PathBuf]) -> Result<Vec<(PathBuf, FileCommit)>> {
        use gix::traverse::commit::simple::CommitTimeOrder;

        let Some(head) = self.inner.head_id().ok() else {
            return Ok(Vec::new());
        };

        let mut pending: Vec<PathBuf> = Vec::with_capacity(rels.len());
        let mut seen: HashSet<&Path> = HashSet::with_capacity(rels.len());

        for rel in rels {
            if seen.insert(rel.as_path()) {
                pending.push(rel.clone());
            }
        }

        let walk = self
            .inner
            .rev_walk([head])
            .sorting(gix::revision::walk::Sorting::ByCommitTime(
                CommitTimeOrder::NewestFirst,
            ));

        let mut found = Vec::new();
        for info in walk.all()? {
            if pending.is_empty() {
                break;
            }
            let info = info?;
            let commit = info.object()?;
            let tree = commit.tree()?;
            let parent_tree = match info.parent_ids().next() {
                Some(parent) => Some(parent.object()?.into_commit().tree()?),
                None => None,
            };

            let mut ix = 0;
            while ix < pending.len() {
                let rel = &pending[ix];
                let blob = tree.lookup_entry_by_path(rel)?;
                let parent_blob = match &parent_tree {
                    Some(tree) => tree.lookup_entry_by_path(rel)?,
                    None => None,
                };

                if blob.map(|entry| entry.id().detach())
                    != parent_blob.map(|entry| entry.id().detach())
                {
                    found.push((rel.clone(), FileCommit::from_commit(&commit)?));
                    pending.swap_remove(ix);
                } else {
                    ix += 1;
                }
            }
        }

        Ok(found)
    }

    /// Lists at most `MAX_LISTED_COMMITS` commits plus the real total.
    pub fn all_commits(&self) -> Result<CommitList> {
        use gix::traverse::commit::simple::CommitTimeOrder;

        let Some(head) = self.inner.head_id().ok() else {
            return Ok(CommitList::new(0, Vec::new()));
        };

        let walk = self
            .inner
            .rev_walk([head])
            .sorting(gix::revision::walk::Sorting::ByCommitTime(
                CommitTimeOrder::NewestFirst,
            ));

        let mut commits = Vec::new();
        let mut total = 0;

        for info in walk.all()? {
            let info = info?;
            total += 1;
            if commits.len() < MAX_LISTED_COMMITS {
                commits.push(FileCommit::from_commit_summary(&info.object()?)?);
            }
        }

        Ok(CommitList::new(total, commits))
    }

    /// Lists commits in `base..tip`, newest first.
    pub fn commit_range(&self, base: &str, tip: &str) -> Result<Vec<FileCommit>> {
        use gix::traverse::commit::simple::CommitTimeOrder;

        let base_id = self.inner.rev_parse_single(base.as_bytes())?;
        let tip_id = self.inner.rev_parse_single(tip.as_bytes())?;
        let walk = self
            .inner
            .rev_walk([tip_id])
            .sorting(gix::revision::walk::Sorting::ByCommitTime(
                CommitTimeOrder::NewestFirst,
            ))
            .with_hidden([base_id]);

        let mut commits = Vec::new();

        for info in walk.all()? {
            let info = info?;
            commits.push(FileCommit::from_commit_summary(&info.object()?)?);
        }

        Ok(commits)
    }

    /// Returns the HEAD commit, or `None` for an unborn HEAD.
    pub fn head_commit(&self) -> Result<Option<FileCommit>> {
        let Some(head) = self.inner.head_id().ok() else {
            return Ok(None);
        };
        let commit = head.object()?.into_commit();
        Ok(Some(FileCommit::from_commit(&commit)?))
    }

    /// Resolves `id` to a commit, or `None` when unknown.
    pub fn commit(&self, id: &str) -> Result<Option<FileCommit>> {
        match self.inner.rev_parse_single(id.as_bytes()) {
            Ok(commit_id) => {
                let commit = commit_id.object()?.into_commit();
                Ok(Some(FileCommit::from_commit(&commit)?))
            }
            Err(_) => Ok(None),
        }
    }

    /// Returns whether the worktree has index or untracked changes.
    pub fn is_dirty(&self) -> bool {
        match self.inner.is_dirty() {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }

        let Ok(platform) = self.inner.status(Discard) else {
            return false;
        };

        let Ok(mut changes) = platform.into_index_worktree_iter(Vec::<gix::bstr::BString>::new())
        else {
            return false;
        };

        for change in changes.by_ref() {
            match change {
                Ok(gix::status::index_worktree::Item::DirectoryContents { .. }) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }

        false
    }

    /// Lists the commits the checkout has that the Nostr state refs lack.
    pub fn sync_status(&self, remote_refs: &[(String, String)]) -> RepoSyncStatus {
        let head = self.current_branch();
        let diverged_head = head
            .as_deref()
            .and_then(|branch| self.diverged_head(branch, remote_refs));
        RepoSyncStatus {
            head,
            ahead_commits: self.head_ahead_commits(remote_refs),
            diverged_head,
        }
    }

    fn diverged_head(&self, branch: &str, remote_refs: &[(String, String)]) -> Option<String> {
        let head = self.inner.head_id().ok()?.detach();
        let name = format!("refs/heads/{branch}");
        let (_, published) = remote_refs.iter().find(|(refname, _)| refname == &name)?;

        let published = self
            .inner
            .rev_parse_single(published.as_bytes())
            .ok()?
            .object()
            .ok()?
            .peel_to_commit()
            .ok()?
            .id()
            .detach();

        if head == published {
            return None;
        }

        let published_is_ancestor = self.inner.is_ancestor(published, head).ok()?;
        let head_is_ancestor = self.inner.is_ancestor(head, published).ok()?;

        (!published_is_ancestor && !head_is_ancestor).then(|| head.to_string())
    }

    /// Commit ids reachable from HEAD but not from any remote ref, newest first.
    fn head_ahead_commits(&self, remote_refs: &[(String, String)]) -> Vec<String> {
        let Ok(head) = self.inner.head_id() else {
            return Vec::new();
        };

        let mut hidden = Vec::with_capacity(remote_refs.len());

        for (_, commit) in remote_refs {
            let Some(id) = self.inner.rev_parse_single(commit.as_bytes()).ok() else {
                return Vec::new();
            };
            let Ok(object) = id.object() else {
                return Vec::new();
            };
            let Ok(commit) = object.peel_to_commit() else {
                return Vec::new();
            };
            hidden.push(commit.id().detach());
        }

        let Ok(walk) = self.inner.rev_walk([head]).with_hidden(hidden).all() else {
            return Vec::new();
        };

        let ahead: Vec<String> = walk
            .filter_map(Result::ok)
            .take(MAX_LISTED_COMMITS)
            .map(|info| info.id().to_string())
            .collect();

        let Some(branch) = self.current_branch() else {
            return Vec::new();
        };

        let name = format!("refs/heads/{branch}");
        let Some((_, published)) = remote_refs.iter().find(|(refname, _)| refname == &name) else {
            // A branch missing on Nostr creates nothing, so every commit is safe.
            return ahead;
        };

        let Ok(published) = self.inner.rev_parse_single(published.as_bytes()) else {
            return Vec::new();
        };

        let cache = self.inner.commit_graph_if_enabled().unwrap_or(None);
        let mut graph = self.inner.revision_graph(cache.as_ref());
        let mut is_descendant = |commit: gix::ObjectId| {
            self.inner
                .is_ancestor_with_graph(published.detach(), commit, &mut graph)
                .unwrap_or(false)
        };

        // None of the ahead commits can extend a tip HEAD no longer descends from.
        if !is_descendant(head.detach()) {
            return Vec::new();
        }

        ahead
            .into_iter()
            .filter(|commit| {
                self.inner
                    .rev_parse_single(commit.as_bytes())
                    .ok()
                    .is_some_and(|commit| is_descendant(commit.detach()))
            })
            .collect()
    }

    /// Lists every worktree path relative to the root, directories first.
    pub fn entries(&self) -> Result<Vec<PathBuf>> {
        let workdir = self.inner.workdir().context("repository has no worktree")?;
        let mut entries: Vec<(PathBuf, bool)> = Vec::new();

        Self::collect_entries(workdir, workdir, &mut entries)?;
        entries.sort_by(|(a, a_is_dir), (b, b_is_dir)| {
            b_is_dir
                .cmp(a_is_dir)
                .then_with(|| a.as_os_str().cmp(b.as_os_str()))
        });

        Ok(entries.into_iter().map(|(path, _)| path).collect())
    }

    /// Lists every path in the tree of commit `id`, directories first like `entries`.
    pub fn entries_at(&self, id: &str) -> Result<Vec<PathBuf>> {
        let commit_id = self.inner.rev_parse_single(id.as_bytes())?;
        let tree = commit_id.object()?.into_commit().tree()?;

        let mut entries: Vec<(PathBuf, bool)> = Vec::new();

        for entry in tree.traverse().breadthfirst.files()? {
            if !entry.mode.is_blob() {
                continue;
            }
            let path = gix::path::from_bstring(entry.filepath)?;
            for dir in path
                .ancestors()
                .skip(1)
                .filter(|dir| !dir.as_os_str().is_empty())
            {
                entries.push((dir.to_path_buf(), true));
            }
            entries.push((path, false));
        }

        entries.sort_by(|(a, a_is_dir), (b, b_is_dir)| {
            b_is_dir
                .cmp(a_is_dir)
                .then_with(|| a.as_os_str().cmp(b.as_os_str()))
        });
        entries.dedup_by(|a, b| a.0 == b.0);

        Ok(entries.into_iter().map(|(path, _)| path).collect())
    }

    /// Reads a worktree file, or `None` when missing.
    pub fn read(&self, rel: &Path) -> Result<Option<Vec<u8>>> {
        let workdir = self.inner.workdir().context("repository has no worktree")?;
        let path = workdir.join(rel);

        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::IsADirectory => Ok(None),
            Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Reads a file from the tree of commit `id`, or `None` when it has no file at `rel`.
    pub fn read_at(&self, id: &str, rel: &Path) -> Result<Option<Vec<u8>>> {
        let commit_id = self.inner.rev_parse_single(id.as_bytes())?;
        let tree = commit_id.object()?.into_commit().tree()?;

        match tree.lookup_entry_by_path(rel)? {
            Some(entry) if entry.mode().is_blob() => {
                let mut blob = entry.object()?;
                Ok(Some(std::mem::take(&mut blob.data)))
            }
            _ => Ok(None),
        }
    }

    pub fn snapshot(&self) -> Result<WorktreeSnapshot> {
        let entries = self.entries()?;
        let state = self.ref_state()?;
        let readme_path = WorktreeSnapshot::pick_readme(&entries);

        let readme = match &readme_path {
            Some(path) => self.read(path)?,
            None => None,
        };

        let names = |prefix: &str| -> Vec<String> {
            state
                .refs
                .iter()
                .filter(|(name, _)| name.starts_with(prefix))
                .map(|(name, _)| name[prefix.len()..].to_owned())
                .collect()
        };

        Ok(WorktreeSnapshot {
            entries,
            readme_path,
            readme,
            current_branch: state.head,
            head_commit: self.head_commit()?,
            branches: names("refs/heads/"),
            tags: names("refs/tags/"),
        })
    }

    /// Checks out a local branch, replacing worktree contents.
    pub fn checkout_branch(&self, name: &str) -> Result<()> {
        let full = format!("refs/heads/{name}");

        let branch = gix::refs::FullName::try_from(full.as_str())
            .map_err(|e| anyhow::anyhow!("invalid ref name: {e}"))?;

        let mut reference = self.inner.find_reference(&full)?;
        let tree = reference.peel_to_tree()?.id;

        let (signature, mut time_buf) = Self::repository_signature();
        let signature = signature.to_ref(&mut time_buf);

        // HEAD moves only once the worktree holds the new content.
        self.force_checkout(&tree)?;

        self.move_head(
            signature,
            gix::refs::Target::Symbolic(branch),
            &format!("checkout: moving to {name}"),
        )?;

        Ok(())
    }

    /// Detaches HEAD onto a tag, replacing worktree contents.
    pub fn checkout_tag(&self, name: &str) -> Result<()> {
        let full = format!("refs/tags/{name}");

        let mut reference = self.inner.find_reference(&full)?;
        let commit = reference.peel_to_id()?;
        let tree = reference.peel_to_tree()?.id;

        let (signature, mut time_buf) = Self::repository_signature();
        let signature = signature.to_ref(&mut time_buf);

        self.force_checkout(&tree)?;
        self.move_head(
            signature,
            gix::refs::Target::Object(commit.detach()),
            &format!("checkout: moving to {name}"),
        )?;

        Ok(())
    }

    /// Writes `tree` over the worktree and removes files absent from it.
    pub(crate) fn force_checkout(&self, tree: &gix::hash::oid) -> Result<()> {
        let workdir = self
            .inner
            .workdir()
            .context("repository has no worktree")?
            .to_path_buf();

        let mut index = self.inner.index_from_tree(tree)?;

        // `overwrite_existing` below is `git checkout --force`; never discard uncommitted work.
        if self.inner.is_dirty()? {
            bail!("uncommitted changes would be overwritten; commit or stash them first");
        }

        let previous = self.inner.index_or_empty()?;
        let tracked: HashSet<&gix::bstr::BStr> = previous
            .entries()
            .iter()
            .map(|entry| entry.path(&previous))
            .collect();

        if let Some(path) = index
            .entries()
            .iter()
            .map(|entry| entry.path(&index))
            .find(|path| {
                !tracked.contains(path)
                    && from_bstr(*path).is_ok_and(|path| workdir.join(path).exists())
            })
        {
            bail!(
                "untracked file {} would be overwritten",
                String::from_utf8_lossy(path)
            );
        }

        let keep: HashSet<PathBuf> = index
            .entries()
            .iter()
            .map(|entry| PathBuf::from(String::from_utf8_lossy(entry.path(&index)).into_owned()))
            .collect();

        for entry in previous.entries() {
            let rel = entry.path(&previous);
            let rel = PathBuf::from(String::from_utf8_lossy(rel).into_owned());

            if keep.contains(&rel) {
                continue;
            }

            let path = workdir.join(&rel);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("failed to remove {}", path.display()));
                }
            }
        }

        let mut options = self
            .inner
            .checkout_options(gix_worktree::stack::state::attributes::Source::IdMapping)?;
        options.overwrite_existing = true;

        let objects = self.inner.objects.clone().into_arc()?;
        let files = gix::progress::Discard;
        let bytes = gix::progress::Discard;

        gix_worktree_state::checkout(
            &mut index,
            workdir,
            objects,
            &files,
            &bytes,
            &gix::interrupt::IS_INTERRUPTED,
            options,
        )
        .into_anyhow()?;

        index
            .write(gix::index::write::Options::default(), Default::default())
            .into_anyhow()?;

        Ok(())
    }

    /// Moves HEAD with a reflog entry.
    fn move_head(
        &self,
        signature: gix::actor::SignatureRef<'_>,
        target: gix::refs::Target,
        message: &str,
    ) -> Result<()> {
        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};

        let head = gix::refs::FullName::try_from("HEAD")
            .map_err(|e| anyhow::anyhow!("invalid ref name: {e}"))?;

        self.inner.edit_references_as(
            [RefEdit {
                change: Change::Update {
                    log: LogChange {
                        mode: RefLog::AndReference,
                        force_create_reflog: false,
                        message: message.into(),
                    },
                    expected: PreviousValue::Any,
                    new: target,
                },
                name: head,
                deref: false,
            }],
            Some(signature),
        )?;

        Ok(())
    }

    /// Recursively collects paths under `dir` relative to `root`, skipping `.git`.
    fn collect_entries(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, bool)>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_name() == ".git" {
                continue;
            }

            let is_dir = entry.file_type()?.is_dir();
            let path = entry.path();
            let rel = path.strip_prefix(root)?.to_path_buf();
            out.push((rel, is_dir));

            if is_dir {
                Self::collect_entries(root, &path, out)?;
            }
        }
        Ok(())
    }

    /// Verifies the checkout has a worktree, no in-progress git operation, and no uncommitted tracked changes.
    pub fn check_clean_worktree(&self) -> Result<()> {
        self.inner.workdir().context("repository has no worktree")?;

        // Refuse before `git am` so failure cleanup can never abort a pre-existing operation.
        if self.inner.state().is_some() {
            bail!(
                "a git operation is already in progress in this checkout; finish or abort it first"
            );
        }

        // Ignore untracked files so unrelated files do not block `git am`.
        if self.inner.is_dirty()? {
            bail!("checkout has uncommitted changes; commit or stash them before applying a patch");
        }

        Ok(())
    }

    /// Formats stderr and stdout from a failed git process into one message.
    fn format_git_output(output: &std::process::Output) -> String {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stdout = stdout.trim();

        match (stderr.is_empty(), stdout.is_empty()) {
            (false, true) => stderr.to_owned(),
            (true, false) => stdout.to_owned(),
            (false, false) => format!("{stderr}\n{stdout}"),
            (true, true) => format!("exit status {}", output.status),
        }
    }

    /// Builds a deterministic `pr/` branch name from a pull request event id, optional branch hint, and subject.
    pub fn pr_branch_name(pr_id_hex: &str, branch_name: Option<&str>, subject: &str) -> String {
        let short: String = pr_id_hex
            .chars()
            .take(8)
            .map(|ch| ch.to_ascii_lowercase())
            .collect();

        let mut cleaned = branch_name
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| subject.trim());

        loop {
            if let Some(rest) = cleaned.strip_prefix("refs/heads/") {
                cleaned = rest;
            } else if let Some(rest) = cleaned.strip_prefix("pr/") {
                cleaned = rest;
            } else {
                break;
            }
        }

        let mut slug = String::new();
        let mut previous_dash = false;
        for ch in cleaned.chars() {
            if ch.is_ascii_alphanumeric() {
                slug.push(ch.to_ascii_lowercase());
                previous_dash = false;
            } else if !slug.is_empty() && !previous_dash {
                slug.push('-');
                previous_dash = true;
            }
        }

        while slug.ends_with('-') {
            slug.pop();
        }

        if slug.len() > 48 {
            slug.truncate(48);
            while slug.ends_with('-') {
                slug.pop();
            }
        }

        if slug.is_empty() {
            format!("pr/{short}")
        } else {
            format!("pr/{slug}-{short}")
        }
    }

    /// Lists all worktrees registered with this repository, main worktree first.
    pub fn list_worktrees(&self) -> Result<Vec<LinkedWorktree>> {
        let output = Self::run_git(
            self.git_dir_or_workdir(),
            &["worktree", "list", "--porcelain"],
            "git worktree list",
        )?;

        if !output.status.success() {
            bail!(
                "git worktree list failed: {}",
                Self::format_git_output(&output)
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut worktrees = Vec::new();
        let mut current: Option<LinkedWorktree> = None;

        for raw_line in stdout.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() {
                if let Some(worktree) = current.take() {
                    worktrees.push(worktree);
                }
                continue;
            }

            if let Some(path) = line.strip_prefix("worktree ") {
                if let Some(worktree) = current.take() {
                    worktrees.push(worktree);
                }
                current = Some(LinkedWorktree {
                    path: PathBuf::from(path),
                    head: None,
                    branch: None,
                    bare: false,
                    prunable: false,
                    is_main: worktrees.is_empty(),
                });
            } else if let Some(worktree) = current.as_mut() {
                if let Some(head) = line.strip_prefix("HEAD ") {
                    worktree.head = Some(head.to_owned());
                } else if let Some(branch) = line.strip_prefix("branch refs/heads/") {
                    worktree.branch = Some(branch.to_owned());
                } else if line == "bare" {
                    worktree.bare = true;
                } else if line == "prunable" || line.starts_with("prunable ") {
                    worktree.prunable = true;
                }
            }
        }

        if let Some(worktree) = current.take() {
            worktrees.push(worktree);
        }

        Ok(worktrees)
    }

    /// Returns the registered worktree checked out on `branch`, if any.
    pub fn worktree_for_branch(&self, branch: &str) -> Result<Option<LinkedWorktree>> {
        Ok(self
            .list_worktrees()?
            .into_iter()
            .find(|worktree| worktree.branch.as_deref() == Some(branch)))
    }

    /// Returns the main worktree path of this repository.
    pub fn main_worktree_path(&self) -> Result<Option<PathBuf>> {
        Ok(self
            .list_worktrees()?
            .into_iter()
            .find(|worktree| worktree.is_main)
            .map(|worktree| worktree.path))
    }

    /// Prunes stale linked worktree administrative records.
    pub fn prune_worktrees(&self) -> Result<()> {
        let output = Self::run_git(
            self.git_dir_or_workdir(),
            &["worktree", "prune"],
            "git worktree prune",
        )?;

        if !output.status.success() {
            bail!(
                "git worktree prune failed: {}",
                Self::format_git_output(&output)
            );
        }

        Ok(())
    }

    /// Ensures pull request `commit` exists locally by fetching across `clone_urls` as needed.
    pub fn fetch_pr_commit<U: AsRef<str>>(
        &self,
        commit: &str,
        event_ids: &[&str],
        clone_urls: &[U],
        branch_hint: Option<&str>,
        auth: Option<&GitHttpAuth>,
    ) -> Result<String> {
        if self.commit(commit)?.is_some() {
            return self.resolve(commit);
        }

        let short: String = commit.chars().take(12).collect();
        if clone_urls.is_empty() {
            bail!("failed to fetch pull request commit {short}: no clone URLs available");
        }

        let dir = self.git_dir_or_workdir();
        let branch_hint = branch_hint
            .map(str::trim)
            .map(|hint| hint.strip_prefix("refs/heads/").unwrap_or(hint))
            .filter(|hint| !hint.is_empty());

        let mut last_error: Option<String> = None;

        for url in clone_urls {
            let transport_url = Self::transport_url(url.as_ref());

            // Fetch each NIP-34 event ref separately so one missing ref does not abort another.
            let mut seen_events = HashSet::new();
            for event_id in event_ids {
                if event_id.is_empty() || !seen_events.insert(*event_id) {
                    continue;
                }

                let refspec = format!("+refs/nostr/{event_id}:refs/nostr/{event_id}");
                let output = Self::run_git_with_auth(
                    dir,
                    &transport_url,
                    auth,
                    &["fetch", "--no-tags", &transport_url, &refspec],
                    "git fetch",
                )?;

                if !output.status.success() {
                    last_error = Some(Self::format_git_output(&output));
                }

                if self.commit(commit)?.is_some() {
                    return self.resolve(commit);
                }
            }

            // Direct commit SHA fetch when the server permits uploadpack.allowAnySHA1InWant.
            let output = Self::run_git_with_auth(
                dir,
                &transport_url,
                auth,
                &["fetch", "--no-tags", &transport_url, commit],
                "git fetch",
            )?;

            if !output.status.success() {
                last_error = Some(Self::format_git_output(&output));
            }

            if self.commit(commit)?.is_some() {
                return self.resolve(commit);
            }

            if let Some(hint) = branch_hint {
                let refspec = format!("refs/heads/{hint}");
                let output = Self::run_git_with_auth(
                    dir,
                    &transport_url,
                    auth,
                    &["fetch", "--no-tags", &transport_url, &refspec],
                    "git fetch",
                )?;

                if !output.status.success() {
                    last_error = Some(Self::format_git_output(&output));
                }

                if self.commit(commit)?.is_some() {
                    return self.resolve(commit);
                }
            }

            // Fetch remote heads into FETCH_HEAD only, avoiding local ref pollution.
            let output = Self::run_git_with_auth(
                dir,
                &transport_url,
                auth,
                &["fetch", "--no-tags", &transport_url, "refs/heads/*"],
                "git fetch",
            )?;

            if !output.status.success() {
                last_error = Some(Self::format_git_output(&output));
            }

            if self.commit(commit)?.is_some() {
                return self.resolve(commit);
            }
        }

        match last_error {
            Some(detail) => bail!("failed to fetch pull request commit {short}: {detail}"),
            None => bail!("pull request commit {short} was not found on any clone URL"),
        }
    }

    /// Creates a linked worktree at `path` on `branch` starting at `start_point`.
    pub fn add_worktree(&self, branch: &str, path: &Path, start_point: &str) -> Result<()> {
        if let Err(error) = self.prune_worktrees() {
            log::warn!("failed to prune stale worktrees: {error:#}");
        }

        if path.exists() {
            bail!("worktree destination already exists: {}", path.display());
        }

        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let output = Self::git_command(self.git_dir_or_workdir())
            .args(["worktree", "add", "-B", branch])
            .arg(path)
            .arg(start_point)
            .stderr(Stdio::piped())
            .output()
            .context("failed to spawn `git worktree add`")?;

        if !output.status.success() {
            bail!(
                "git worktree add failed: {}",
                Self::format_git_output(&output)
            );
        }

        Ok(())
    }

    /// Updates a clean linked worktree at `worktree_path` to `target_commit` on `branch`.
    pub fn update_worktree_branch(
        worktree_path: &Path,
        branch: &str,
        target_commit: &str,
    ) -> Result<()> {
        let repo = Self::open(worktree_path)?;
        repo.check_clean_worktree()?;

        let output = Self::run_git(
            worktree_path,
            &["checkout", "-B", branch, target_commit],
            "git checkout",
        )?;

        if !output.status.success() {
            bail!("git checkout failed: {}", Self::format_git_output(&output));
        }

        Ok(())
    }

    /// Points local `branch` at `target` without changing any worktree.
    pub fn force_branch_ref(&self, branch: &str, target: &str) -> Result<()> {
        let output = Self::run_git(
            self.git_dir_or_workdir(),
            &["branch", "-f", branch, target],
            "git branch -f",
        )?;

        if !output.status.success() {
            bail!("git branch -f failed: {}", Self::format_git_output(&output));
        }

        Ok(())
    }

    /// Removes a linked worktree and optionally deletes its `pr/` branch.
    pub fn remove_worktree(
        &self,
        worktree_path: &Path,
        delete_branch: Option<&str>,
        force: bool,
    ) -> Result<()> {
        let target = worktree_path
            .canonicalize()
            .unwrap_or_else(|_| worktree_path.to_path_buf());

        let matched = self
            .list_worktrees()?
            .into_iter()
            .find(|worktree| {
                worktree
                    .path
                    .canonicalize()
                    .unwrap_or_else(|_| worktree.path.clone())
                    == target
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "{} is not a linked worktree of this repository",
                    worktree_path.display()
                )
            })?;

        if matched.is_main {
            bail!("cannot remove the main repository worktree");
        }

        if matched.path.exists() {
            let mut command = Self::git_command(self.git_dir_or_workdir());
            command.args(["worktree", "remove"]);

            if force {
                command.arg("--force");
            }

            let output = command
                .arg(&matched.path)
                .stderr(Stdio::piped())
                .output()
                .context("failed to spawn `git worktree remove`")?;

            if !output.status.success() {
                bail!(
                    "git worktree remove failed: {}",
                    Self::format_git_output(&output)
                );
            }
        } else {
            self.prune_worktrees()?;
        }

        if let Some(branch) = delete_branch
            && branch.starts_with("pr/")
            && self
                .inner
                .try_find_reference(&format!("refs/heads/{branch}"))?
                .is_some()
        {
            let output = Self::run_git(
                self.git_dir_or_workdir(),
                &["branch", "-D", branch],
                "git branch -D",
            )?;

            if !output.status.success() {
                bail!("git branch -D failed: {}", Self::format_git_output(&output));
            }
        }

        Ok(())
    }

    /// Applies an mbox patch series with `git am --3way`, returning created commit ids oldest first.
    pub fn apply_patch(&self, patch: &str) -> Result<Vec<String>> {
        let workdir = self
            .inner
            .workdir()
            .context("repository has no worktree")?
            .to_path_buf();

        if patch.trim().is_empty() {
            bail!("patch is empty");
        }

        self.check_clean_worktree()?;

        let before = self.head();

        let mut child = Self::git_command(&workdir)
            .args(["am", "--3way"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to spawn `git am`")?;

        let mut write_error = None;
        if let Some(mut stdin) = child.stdin.take()
            && let Err(error) = stdin.write_all(patch.as_bytes())
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            write_error = Some(error);
        }

        let output = child.wait_with_output()?;

        if !output.status.success() {
            let detail = Self::format_git_output(&output);
            let abort_error = if self.inner.git_dir().join("rebase-apply").exists() {
                match Self::run_git(&workdir, &["am", "--abort"], "git am --abort") {
                    Ok(abort) if abort.status.success() => None,
                    Ok(abort) => Some(Self::format_git_output(&abort)),
                    Err(error) => Some(error.to_string()),
                }
            } else {
                None
            };

            if let Some(abort_detail) = abort_error {
                bail!("git am failed: {detail} (also failed to abort: {abort_detail})");
            }
            bail!("git am failed: {detail}");
        }

        if let Some(error) = write_error {
            return Err(error.into());
        }

        let applied = self.commits_since(before.as_deref())?;
        if applied.is_empty() {
            bail!("git am succeeded without creating any commits");
        }

        Ok(applied)
    }

    /// Formats `base..tip` as an mbox, failing when the range is empty.
    pub fn format_patch_between(&self, base: &str, tip: &str) -> Result<String> {
        let output = Self::run_git(
            self.workdir_or_dot(),
            &["format-patch", "--stdout", &format!("{base}..{tip}")],
            "git format-patch",
        )?;

        if !output.status.success() {
            bail!(
                "git format-patch failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        let patch = String::from_utf8_lossy(&output.stdout).into_owned();

        if patch.trim().is_empty() {
            bail!("no commits between {base} and {tip}");
        }

        Ok(patch)
    }

    /// Fetch options that add the `refs/nostr/*` pull request refs.
    fn nostr_fetch_options() -> Result<gix::remote::ref_map::Options> {
        Ok(gix::remote::ref_map::Options {
            extra_refspecs: vec![
                gix::refspec::parse(
                    gix::bstr::BStr::new("+refs/nostr/*:refs/nostr/*"),
                    gix::refspec::parse::Operation::Fetch,
                )
                .into_anyhow()?
                .to_owned(),
            ],
            ..Default::default()
        })
    }

    /// Fetches `origin` including the `refs/nostr/*` PR refs.
    pub fn fetch(&self, auth: Option<&GitHttpAuth>) -> Result<()> {
        let remote = self.inner.find_remote("origin")?;
        let url = remote
            .url(gix::remote::Direction::Fetch)
            .map(|url| url.to_string());

        let extra_header = url
            .as_deref()
            .and_then(|url| auth.and_then(|auth| auth.extra_header(url)));

        let mut connection = remote.connect(gix::remote::Direction::Fetch)?;
        if let (Some(url), Some(header)) = (url.as_deref(), extra_header.as_deref()) {
            Self::apply_http_auth(&mut connection, url, Some(header)).into_anyhow()?;
        }

        connection
            .prepare_fetch(Discard, Self::nostr_fetch_options()?)?
            .receive(Discard, &IS_INTERRUPTED)?;

        Ok(())
    }

    /// Pushes `commit` to `reference` at `url`.
    pub fn push_ref(
        &self,
        url: &str,
        commit: &str,
        reference: &str,
        auth: Option<&GitHttpAuth>,
    ) -> Result<()> {
        let output = Self::run_git_with_auth(
            self.workdir_or_dot(),
            url,
            auth,
            &["push", url, &format!("{commit}:{reference}")],
            "git push",
        )?;

        if !output.status.success() {
            bail!(
                "git push failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    /// Pushes `main` to the grasp repository at `base_url`.
    pub fn push_main(
        &self,
        base_url: &str,
        owner: &str,
        repo_id: &str,
        auth: Option<&GitHttpAuth>,
    ) -> Result<()> {
        self.push_refspecs(
            base_url,
            owner,
            repo_id,
            &["refs/heads/main:refs/heads/main"],
            auth,
        )
    }

    /// Mirrors branches and tags to `base_url`, using forced refspecs only when `force` is set.
    pub fn push_all(
        &self,
        base_url: &str,
        owner: &str,
        repo_id: &str,
        force: bool,
        auth: Option<&GitHttpAuth>,
    ) -> Result<()> {
        let refspecs = if force {
            ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]
        } else {
            ["refs/heads/*:refs/heads/*", "refs/tags/*:refs/tags/*"]
        };
        self.push_refspecs(base_url, owner, repo_id, &refspecs, auth)
    }

    /// Pushes explicit refspecs to the grasp repository at `base_url`.
    pub fn push_refspecs(
        &self,
        base_url: &str,
        owner: &str,
        repo_id: &str,
        refspecs: &[&str],
        auth: Option<&GitHttpAuth>,
    ) -> Result<()> {
        let url = format!("{base_url}/{owner}/{repo_id}.git");

        let mut args: Vec<&str> = Vec::with_capacity(refspecs.len() + 2);
        args.push("push");
        args.push(&url);
        args.extend_from_slice(refspecs);

        let output = Self::run_git_with_auth(self.workdir_or_dot(), &url, auth, &args, "git push")?;

        if !output.status.success() {
            bail!(
                "git push to {base_url} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(())
    }

    /// Lists branches and tags advertised by the remote at `url`.
    pub fn ls_remote(
        &self,
        url: &str,
        auth: Option<&GitHttpAuth>,
    ) -> Result<Vec<(String, String)>> {
        let url = Self::transport_url(url);
        let output = Self::run_git_with_auth(
            self.workdir_or_dot(),
            &url,
            auth,
            &["ls-remote", &url],
            "git ls-remote",
        )?;

        if !output.status.success() {
            bail!(
                "git ls-remote on {url} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        let refs = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                let (oid, name) = line.split_once('\t')?;
                let name = name.trim();

                (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
                    .then(|| (name.to_owned(), oid.to_owned()))
                    .filter(|(name, _)| !name.ends_with("^{}"))
            })
            .collect();

        Ok(refs)
    }

    /// The branch the remote at `url` advertises as its default, `None` when it names none.
    pub fn remote_head(&self, url: &str, auth: Option<&GitHttpAuth>) -> Result<Option<String>> {
        let url = Self::transport_url(url);
        let output = Self::run_git_with_auth(
            self.workdir_or_dot(),
            &url,
            auth,
            &["ls-remote", "--symref", &url, "HEAD"],
            "git ls-remote",
        )?;

        if !output.status.success() {
            bail!(
                "git ls-remote on {url} failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }

        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, name)| *name == "HEAD")
            .and_then(|(target, _)| target.strip_prefix("ref: refs/heads/"))
            .map(str::to_owned))
    }

    /// Sets the `origin` URL when the repository has no remote yet.
    pub fn ensure_origin(&self, url: &str) -> Result<()> {
        if self.inner.find_remote("origin").is_ok() {
            return Ok(());
        }

        self.edit_local_config(|config| {
            config
                .set_raw_value("remote.origin.url", url)
                .into_anyhow()?;
            config
                .set_raw_value("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")
                .into_anyhow()?;
            Ok(())
        })
    }

    /// Repoints `origin` at `url`, keeping any existing fetch refspec.
    pub fn set_origin(&self, url: &str) -> Result<()> {
        let had_origin = self.inner.find_remote("origin").is_ok();

        self.edit_local_config(|config| {
            config
                .set_raw_value("remote.origin.url", url)
                .into_anyhow()?;

            if !had_origin {
                config
                    .set_raw_value("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")
                    .into_anyhow()?;
            }

            Ok(())
        })
    }

    /// Returns the `origin` fetch URL, or `None` without an origin.
    pub fn origin_url(&self) -> Result<Option<String>> {
        let Ok(remote) = self.inner.find_remote("origin") else {
            return Ok(None);
        };

        Ok(remote
            .url(gix::remote::Direction::Fetch)
            .map(|url| url.to_string()))
    }

    /// Fetches `refspec` from the first working URL.
    pub fn fetch_refs<U: AsRef<str>>(
        &self,
        urls: &[U],
        refspec: &str,
        auth: Option<&GitHttpAuth>,
    ) -> Result<()> {
        let refspec = gix::refspec::parse(
            gix::bstr::BStr::new(refspec),
            gix::refspec::parse::Operation::Fetch,
        )
        .into_anyhow()
        .context("invalid fetch refspec")?
        .to_owned();

        let mut last_error = None;

        for url in urls {
            let transport_url = Self::transport_url(url.as_ref());
            let extra_header = auth.and_then(|auth| auth.extra_header(&transport_url));

            let outcome = (|| -> Result<()> {
                let options = gix::remote::ref_map::Options {
                    extra_refspecs: vec![refspec.clone()],
                    ..Default::default()
                };

                let remote = self
                    .inner
                    .remote_at(transport_url.as_str())
                    .with_context(|| format!("fetch from {transport_url} failed"))?;

                let mut connection = remote
                    .connect(gix::remote::Direction::Fetch)
                    .with_context(|| format!("fetch from {transport_url} failed"))?;

                if let Some(header) = extra_header.as_deref() {
                    Self::apply_http_auth(&mut connection, &transport_url, Some(header))
                        .into_anyhow()
                        .with_context(|| format!("fetch from {transport_url} failed"))?;
                }

                connection
                    .prepare_fetch(Discard, options)
                    .with_context(|| format!("fetch from {transport_url} failed"))?
                    .receive(Discard, &IS_INTERRUPTED)
                    .with_context(|| format!("fetch from {transport_url} failed"))?;
                Ok(())
            })();

            match outcome {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            }
        }

        match last_error {
            Some(error) => Err(error).context("failed to fetch from any mirror"),
            None => bail!("no fetch URLs provided"),
        }
    }

    /// Edits the repository config under a lock and saves it.
    pub(crate) fn edit_local_config(
        &self,
        edit: impl FnOnce(&mut gix::config::File) -> Result<()>,
    ) -> Result<()> {
        let config_path = self.inner.common_dir().join("config");

        let mut lock = gix::lock::File::acquire_to_update_resource(
            &config_path,
            gix::lock::acquire::Fail::Immediately,
            None,
            Default::default(),
        )
        .into_anyhow()
        .context("failed to lock repository config")?;

        let mut config =
            match gix::config::File::from_path_no_includes(config_path, gix::config::Source::Local)
            {
                Ok(config) => config,
                Err(error) if error.is_not_found() => gix::config::File::default(),
                Err(error) => {
                    return Err(error)
                        .into_anyhow()
                        .context("failed to read repository config");
                }
            };

        edit(&mut config)?;

        config
            .write_to(&mut lock)
            .context("failed to write repository config")?;

        lock.commit().context("failed to save repository config")?;

        Ok(())
    }

    /// Runs `git` in `dir` and returns its output.
    pub(crate) fn run_git(dir: &Path, args: &[&str], what: &str) -> Result<std::process::Output> {
        Self::git_command(dir)
            .args(args)
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("failed to spawn `{what}`"))
    }

    /// Runs `git` in `dir`, attaching an HTTP `Authorization` header for `url` when configured.
    pub(crate) fn run_git_with_auth(
        dir: &Path,
        url: &str,
        auth: Option<&GitHttpAuth>,
        args: &[&str],
        what: &str,
    ) -> Result<std::process::Output> {
        let mut command = Self::git_command(dir);
        if let Some(header) = auth.and_then(|auth| auth.extra_header(url)) {
            command.arg("-c").arg(format!("http.extraHeader={header}"));
        }

        command
            .args(args)
            .stderr(Stdio::piped())
            .output()
            .with_context(|| format!("failed to spawn `{what}`"))
    }

    /// Builds a `git` command working in `dir` without terminal prompts.
    pub(crate) fn git_command(dir: &Path) -> std::process::Command {
        let mut command = std::process::Command::new("git");
        command.arg("-C").arg(dir).env("GIT_TERMINAL_PROMPT", "0");
        command
    }

    /// Detects the repository's NIP-34 binding, or `None` without Nostr markers.
    pub fn nip34_binding(&self) -> Option<Nip34Binding> {
        let common_dir = self.inner.common_dir().to_path_buf();
        let workdir = self.inner.workdir().map(std::path::Path::to_path_buf);

        let mut signals = GraspSignals::default();
        let mut owner: Option<PublicKey> = None;
        let mut identifier: Option<String> = None;
        let mut grasp_urls: Vec<String> = Vec::new();

        if let Some(workdir) = &workdir {
            if let Ok(bytes) = std::fs::read(workdir.join("nip34.json"))
                && let Ok(config) = serde_json::from_slice::<Nip34Json>(&bytes)
            {
                signals.nip34_json = true;
                identifier = config.identifier.and_then(Self::non_empty);
                owner = config
                    .owner
                    .as_deref()
                    .and_then(|value| PublicKey::parse(value).ok());
            }

            if workdir.join("maintainers.yaml").is_file() {
                signals.maintainers_yaml = true;
            }
        }

        if let Ok(exclude) = std::fs::read_to_string(common_dir.join("info/exclude"))
            && exclude.contains("nip34.json")
        {
            signals.nip34_excluded = true;
        }

        if common_dir.join("nostr-cache.lmdb").is_file() {
            signals.nostr_cache = true;
        }

        if let Ok(config) = gix::config::File::from_path_no_includes(
            common_dir.join("config"),
            gix::config::Source::Local,
        ) {
            if let Some(value) = config.string("nostr.repo")
                && let Some((key, id)) = Self::coordinate_from_naddr(&value.to_str_lossy())
            {
                signals.nostr_repo_config = true;
                owner = Some(key);
                identifier = Some(id);
            }

            for key in ["nostr.repo-relay-only", "nostr.nostate", "nostr.private"] {
                if config.string(key).is_some() {
                    signals.nostr_aux_config = true;
                }
            }

            if let Some(sections) = config.sections_by_name("remote") {
                for section in sections {
                    let Some(name) = section.header().subsection_name() else {
                        continue;
                    };
                    let nak_grasp_remote = name.to_str_lossy().starts_with("nip34/grasp/");

                    for url in section.values("url") {
                        let url = url.to_str_lossy();

                        if url.starts_with("nostr://") {
                            signals.nostr_remote = true;
                            if owner.is_none()
                                && identifier.is_none()
                                && let Some(parsed) = Self::parse_nostr_url(&url)
                                && let Some(key) = parsed.owner.public_key()
                            {
                                owner = Some(key);
                                identifier = Some(parsed.identifier);
                            }
                        }

                        if Self::is_grasp_url(&url) {
                            signals.grasp_remote = true;
                            signals.nip34_grasp_remote |= nak_grasp_remote;
                            grasp_urls.push(url.to_string());

                            if owner.is_none()
                                && identifier.is_none()
                                && let Some((key, id)) = Self::grasp_parts(&url)
                            {
                                owner = Some(key);
                                identifier = Some(id);
                            }
                        }
                    }
                }
            }
        }

        if let Ok(platform) = self.inner.references()
            && let Ok(mut refs) = platform.prefixed(b"refs/heads/nip34/state/")
            && refs.next().is_some()
        {
            signals.nip34_state_refs = true;
        }

        if !signals.any() {
            return None;
        }

        let kind = if signals.nip34_json
            || signals.nostr_repo_config
            || signals.nip34_grasp_remote
            || signals.nip34_state_refs
        {
            Nip34Kind::Initialized
        } else if signals.nostr_remote {
            Nip34Kind::Cloned
        } else {
            Nip34Kind::ToolingOnly
        };

        Some(Nip34Binding::new(
            kind, signals, owner, identifier, grasp_urls,
        ))
    }

    /// Stores a NIP-34 coordinate in the `nostr.repo` config.
    pub fn set_nostr_repo(&self, naddr: &str) -> Result<()> {
        self.edit_local_config(|config| {
            config.set_raw_value("nostr.repo", naddr).into_anyhow()?;
            Ok(())
        })
    }

    /// Sets or removes `nostr.private` in the repository's local Git config.
    pub fn set_nostr_private(&self, private: bool) -> Result<()> {
        self.edit_local_config(|config| {
            if private {
                config
                    .set_raw_value("nostr.private", "true")
                    .into_anyhow()?;
            } else if let Ok(mut section) = config.section_mut("nostr", None) {
                while section.remove("private").is_some() {}
            }
            Ok(())
        })
    }

    /// Returns whether `nostr.private` is enabled in the repository's local Git config.
    pub fn is_nostr_private(&self) -> bool {
        let config_path = self.inner.common_dir().join("config");
        let Ok(config) =
            gix::config::File::from_path_no_includes(config_path, gix::config::Source::Local)
        else {
            return false;
        };

        config
            .boolean("nostr.private")
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// Writes `nak`'s `nip34.json` into the worktree and keeps the file out of the repository.
    pub fn write_nip34_json(&self, metadata: &Nip34Metadata) -> Result<()> {
        let workdir = self
            .inner
            .workdir()
            .ok_or_else(|| anyhow::anyhow!("the repository has no worktree"))?;

        let json = serde_json::to_string_pretty(metadata)?;
        std::fs::write(workdir.join("nip34.json"), json)?;

        let exclude = self.inner.common_dir().join("info").join("exclude");
        let mut content = match std::fs::read_to_string(&exclude) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };

        if content.lines().any(|line| line.trim() == "nip34.json") {
            return Ok(());
        }

        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }

        content.push_str("nip34.json\n");
        std::fs::create_dir_all(
            exclude
                .parent()
                .ok_or_else(|| anyhow::anyhow!("invalid exclude path"))?,
        )?;
        std::fs::write(&exclude, content)?;

        Ok(())
    }

    /// Matches grasp URLs by shape: two path segments with an npub owner.
    ///
    /// Returns whether a URL has the grasp server clone shape.
    pub fn is_grasp_url(url: &str) -> bool {
        let Ok(parsed) = Url::parse(url) else {
            return false;
        };

        if !matches!(parsed.scheme(), "http" | "https" | "grasp") {
            return false;
        }

        let path = parsed.path();
        if path.matches('/').count() != 2 || path.len() < 65 {
            return false;
        }

        Self::grasp_parts(url).is_some()
    }

    /// Splits a grasp URL into its owner and identifier.
    fn grasp_parts(url: &str) -> Option<(PublicKey, String)> {
        let parsed = Url::parse(url).ok()?;
        let mut segments = parsed.path_segments()?.filter(|part| !part.is_empty());

        let owner = PublicKey::parse(segments.next()?).ok()?;
        let identifier = Self::non_empty(segments.next()?.trim_end_matches(".git"))?;

        Some((owner, identifier))
    }

    /// Decodes an `naddr` coordinate of a git repo announcement.
    fn coordinate_from_naddr(value: &str) -> Option<(PublicKey, String)> {
        let coordinate = Nip19Coordinate::from_bech32(value).ok()?;
        if coordinate.kind != Kind::GitRepoAnnouncement {
            return None;
        }

        let identifier = Self::non_empty(coordinate.identifier.clone())?;
        Some((coordinate.public_key, identifier))
    }

    /// Parses a `nostr://` URL into its owner, announcement identifier and relay hints.
    pub fn parse_nostr_url(url: &str) -> Option<NostrRepoUrl> {
        let rest = url.strip_prefix("nostr://")?;

        if rest.starts_with("naddr1") {
            let Nip19Coordinate { coordinate, relays } = Nip19Coordinate::from_bech32(rest).ok()?;
            if coordinate.kind != Kind::GitRepoAnnouncement {
                return None;
            }

            return Some(NostrRepoUrl {
                owner: NostrOwner::PublicKey(coordinate.public_key),
                identifier: Self::non_empty(coordinate.identifier)?,
                relays,
            });
        }

        // `nostr://git@<pubkey>/...` names the owner after the `@`.
        let rest = rest
            .rsplit_once('@')
            .filter(|(_, after)| {
                after
                    .split('/')
                    .next()
                    .is_some_and(|first| PublicKey::parse(first).is_ok())
            })
            .map_or(rest, |(_, after)| after);

        let mut parts: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();

        if parts
            .first()
            .is_some_and(|first| matches!(*first, "ssh" | "https" | "http"))
        {
            parts.remove(0);
        }

        let [user, tail @ ..] = parts.as_slice() else {
            return None;
        };

        let owner = match PublicKey::parse(user) {
            Ok(public_key) => NostrOwner::PublicKey(public_key),
            Err(_) => NostrOwner::Nip05(Nip05Address::parse(user).ok()?),
        };

        let identifier = Self::percent_decode(parts.last()?);
        let identifier = Self::non_empty(identifier.trim_end_matches(".git"))?;

        let relays = match tail {
            [_identifier] => Vec::new(),
            [hint, _identifier] => vec![Self::relay_hint(hint)?],
            _ => return None,
        };

        Some(NostrRepoUrl {
            owner,
            identifier,
            relays,
        })
    }

    /// The relay a URL hint names, restoring an omitted `wss://` scheme.
    fn relay_hint(hint: &str) -> Option<RelayUrl> {
        let hint = Self::percent_decode(hint);
        let url = if hint.contains("://") {
            hint
        } else {
            format!("wss://{hint}")
        };
        RelayUrl::parse(&url).ok()
    }

    /// Decodes a percent-encoded URL segment.
    fn percent_decode(segment: &str) -> String {
        percent_decode_str(segment).decode_utf8_lossy().into_owned()
    }

    /// Returns `value` unless it is empty.
    fn non_empty(value: impl Into<String>) -> Option<String> {
        let value = value.into();
        (!value.is_empty()).then_some(value)
    }

    /// Returns the fixed author signature used for repository writes.
    pub(crate) fn repository_signature() -> (gix::actor::Signature, gix::date::parse::TimeBuf) {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or_default();

        let signature = gix::actor::Signature {
            name: gix::bstr::BString::from("Signed"),
            email: gix::bstr::BString::from("signed@localhost"),
            time: gix::date::Time { seconds, offset: 0 },
        };

        (signature, gix::date::parse::TimeBuf::default())
    }

    /// Rewrites `grasp://` URLs to `https://`, leaving others untouched.
    pub(crate) fn transport_url(url: &str) -> String {
        url.strip_prefix("grasp://")
            .map(|rest| format!("https://{rest}"))
            .unwrap_or_else(|| url.to_owned())
    }
}
