//! In-memory git mirror that fetches objects over smart HTTP.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context, Result, anyhow, bail};
use futures::AsyncReadExt as _;
use gpui::http_client::{AsyncBody, HttpClient, Request};
use nostr::prelude::Url;

use crate::auth::GitHttpAuth;
use crate::diff::{CommitDiff, DiffStatus, FileDiff, blob_diff};
use crate::history::{CommitList, FileCommit, MAX_LISTED_COMMITS};
use crate::protocol::{self as git, EntryKind, Object};
use crate::worktree::WorktreeSnapshot;

type Queue = BinaryHeap<Reverse<(i64, String)>>;

pub struct WebRepo {
    http: Arc<dyn HttpClient>,
    auth: Option<GitHttpAuth>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The clone URL that answered the last request.
    url: String,
    /// Capabilities advertised by `url`.
    capabilities: Vec<String>,
    /// Advertised refs as `(full name, object id)`.
    refs: Vec<(String, String)>,
    /// The ref `HEAD` points at, as `refs/heads/<name>`.
    default_branch: Option<String>,
    /// The commit `HEAD` points at; `None` for an empty repository.
    head: Option<String>,
    /// The tip whose whole history is held, once fetched.
    history: Option<String>,
    objects: HashMap<String, Object>,
}

impl WebRepo {
    pub(crate) async fn open(
        http: Arc<dyn HttpClient>,
        clone_urls: &[Url],
        auth: Option<GitHttpAuth>,
    ) -> Result<Self> {
        if clone_urls.is_empty() {
            bail!("the announcement lists no clone URLs");
        }

        let mut failures = Vec::new();
        for clone_url in clone_urls {
            let url = git::transport_url(clone_url.as_str());
            match Self::advertise(Arc::clone(&http), &url, auth.as_ref()).await {
                Ok(advertisement) => {
                    return Ok(Self {
                        http,
                        auth,
                        state: Mutex::new(State {
                            url,
                            capabilities: advertisement.capabilities,
                            refs: advertisement.refs,
                            default_branch: advertisement.default_branch,
                            head: advertisement.head,
                            history: None,
                            objects: HashMap::new(),
                        }),
                    });
                }
                Err(error) => failures.push(format!("{url}: {error:#}")),
            }
        }

        let mut message = format!("failed to reach any mirror: {}", failures.join("; "));
        if failures
            .iter()
            .any(|failure| failure.contains("Failed to fetch"))
        {
            message.push_str(" (the mirror must allow cross-origin requests)");
        }
        bail!("{message}")
    }

    /// Re-lists the refs; `true` when HEAD moved.
    pub(crate) async fn refresh(&self) -> Result<bool> {
        let url = self.lock().url.clone();
        let advertisement =
            Self::advertise(Arc::clone(&self.http), &url, self.auth.as_ref()).await?;

        let (old_head, new_head, haves) = {
            let mut state = self.lock();
            let new_head = advertisement.head;
            let old_head = std::mem::replace(&mut state.head, new_head.clone());
            // The old head stands in for its history only when that history is held.
            let haves = match (&old_head, &state.history) {
                (Some(old), Some(history)) if old == history => vec![old.clone()],
                _ => Vec::new(),
            };
            state.capabilities = advertisement.capabilities;
            state.refs = advertisement.refs;
            state.default_branch = advertisement.default_branch;
            (old_head, new_head, haves)
        };

        if old_head == new_head {
            return Ok(false);
        }

        if let Some(new_head) = &new_head {
            self.ensure_history(new_head, &haves).await?;
        }

        Ok(true)
    }

    /// The advertised `HEAD` commit; no network.
    pub(crate) fn head(&self) -> Option<String> {
        self.lock().head.clone()
    }

    pub(crate) async fn snapshot(&self) -> Result<WorktreeSnapshot> {
        let (head, default_branch, branches, tags) = {
            let state = self.lock();
            (
                state.head.clone(),
                state.default_branch.clone(),
                Self::ref_names(&state.refs, "refs/heads/"),
                Self::ref_names(&state.refs, "refs/tags/"),
            )
        };

        let (entries, readme_path, readme, head_commit): (
            Vec<PathBuf>,
            Option<PathBuf>,
            Option<Vec<u8>>,
            Option<FileCommit>,
        ) = match &head {
            Some(head) => {
                let entries = self.entries_at(head).await?;
                let readme_path = WorktreeSnapshot::pick_readme(&entries);
                let readme = match &readme_path {
                    Some(path) => self.read_at(head, path).await?,
                    None => None,
                };

                let head_commit = self
                    .commit(head)
                    .await?
                    .with_context(|| format!("HEAD commit {head} is missing from the mirror"))?;

                (entries, readme_path, readme, Some(head_commit))
            }
            None => (Vec::new(), None, None, None),
        };

        Ok(WorktreeSnapshot {
            entries,
            readme_path,
            readme,
            current_branch: default_branch.map(|branch| {
                branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&branch)
                    .to_owned()
            }),
            head_commit,
            branches,
            tags,
        })
    }

    pub(crate) async fn all_commits(&self) -> Result<CommitList> {
        let Some(head) = self.head() else {
            return Ok(CommitList::new(0, Vec::new()));
        };
        self.ensure_history(&head, &[]).await?;

        let commits = self.walk(&head, &HashSet::new())?;
        let total = commits.len();

        let commits = commits
            .into_iter()
            .take(MAX_LISTED_COMMITS)
            .map(|(id, commit)| commit.file_commit(id, false))
            .collect();

        Ok(CommitList::new(total, commits))
    }

    /// The commit `id`, or `None` when `id` is not an object id.
    pub(crate) async fn commit(&self, id: &str) -> Result<Option<FileCommit>> {
        if !is_object_id(id) {
            return Ok(None);
        }

        self.ensure_tree(id).await?;

        let state = self.lock();
        let commit = commit_data(&state, id)?;

        Ok(Some(commit.file_commit(id.to_owned(), true)))
    }

    pub(crate) async fn commit_diff(&self, id: &str) -> Result<CommitDiff> {
        self.ensure_tree(id).await?;
        let parent = commit_data(&self.lock(), id)?.parents.into_iter().next();
        let old = match &parent {
            Some(parent) => {
                self.ensure_tree(parent).await?;
                self.blobs(parent)?
            }
            None => HashMap::new(),
        };
        self.diff_blobs(&old, &self.blobs(id)?).await
    }

    pub(crate) async fn range_diff(&self, base: &str, tip: &str) -> Result<CommitDiff> {
        self.ensure_tree(base).await?;
        self.ensure_tree(tip).await?;
        self.diff_blobs(&self.blobs(base)?, &self.blobs(tip)?).await
    }

    /// Commits in `base..tip`, newest first.
    pub(crate) async fn commit_range(&self, base: &str, tip: &str) -> Result<Vec<FileCommit>> {
        self.ensure_history(tip, &[]).await?;
        if !self.holds(base) {
            self.fetch(&[base], None, Some("tree:0"), &[tip.to_owned()])
                .await?;
        }
        let hidden = self.ancestors(base)?;

        Ok(self
            .walk(tip, &hidden)?
            .into_iter()
            .map(|(id, commit)| commit.file_commit(id, false))
            .collect())
    }

    /// The newest commit both `a` and `b` descend from, or `None` for unrelated histories.
    pub(crate) async fn merge_base(&self, a: &str, b: &str) -> Result<Option<String>> {
        let haves: Vec<String> = self.lock().history.iter().cloned().collect();
        self.fetch(&[a, b], None, Some("tree:0"), &haves).await?;

        let mut state = self.lock();
        for id in [a, b] {
            if !state.objects.contains_key(id) {
                bail!("{id} is not on the mirror");
            }
        }
        state.history = Some(a.to_owned());

        let reachable_from_b = reachable(&state, b)?;
        let mut seen = HashSet::new();
        let mut queue = vec![a.to_owned()];
        let mut bases = Vec::new();

        while let Some(id) = queue.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let commit = commit_data(&state, &id)?;
            if reachable_from_b.contains(id.as_str()) {
                bases.push(Reverse((commit.committer_time, id)));
                continue;
            }
            queue.extend(commit.parents);
        }
        bases.sort();
        Ok(bases.into_iter().next().map(|Reverse((_, id))| id))
    }

    /// Every blob path in the tree of `id`, directories first.
    pub(crate) async fn entries_at(&self, id: &str) -> Result<Vec<PathBuf>> {
        self.ensure_tree(id).await?;

        let state = self.lock();

        let mut entries: Vec<(PathBuf, bool)> = Vec::new();
        let mut queue = vec![(root_tree(&state, id)?, PathBuf::new())];

        while let Some((tree, dir)) = queue.pop() {
            let Some(Object::Tree(data)) = state.objects.get(&tree) else {
                bail!("commit {id} has trees missing from the mirror");
            };

            for entry in git::parse_tree(data)? {
                let path = dir.join(String::from_utf8_lossy(&entry.name).as_ref());
                match entry.kind {
                    EntryKind::Tree => queue.push((entry.id, path)),
                    EntryKind::Blob => {
                        for ancestor in path.ancestors().skip(1) {
                            entries.push((ancestor.to_path_buf(), true));
                        }
                        entries.push((path, false));
                    }
                    EntryKind::Submodule => {}
                }
            }
        }

        entries.sort_by(|(a, a_is_dir), (b, b_is_dir)| {
            b_is_dir
                .cmp(a_is_dir)
                .then_with(|| a.as_os_str().cmp(b.as_os_str()))
        });
        entries.dedup_by(|a, b| a.0 == b.0);

        Ok(entries.into_iter().map(|(path, _)| path).collect())
    }

    /// The blob at `rel` in the tree of `id`, or `None` when no blob is there.
    pub(crate) async fn read_at(&self, id: &str, rel: &Path) -> Result<Option<Vec<u8>>> {
        self.ensure_tree(id).await?;
        let blob = {
            let state = self.lock();
            let mut tree = root_tree(&state, id)?;
            let mut components = rel.components().peekable();
            let mut blob = None;

            while let Some(component) = components.next() {
                let Component::Normal(name) = component else {
                    return Ok(None);
                };

                let Some(Object::Tree(data)) = state.objects.get(&tree) else {
                    bail!("commit {id} has trees missing from the mirror");
                };

                let entry = git::parse_tree(data)?
                    .into_iter()
                    .find(|entry| entry.name == name.as_encoded_bytes());

                match entry {
                    Some(entry) if entry.kind == EntryKind::Tree => tree = entry.id,
                    Some(entry) if components.peek().is_none() => {
                        if entry.kind == EntryKind::Blob {
                            blob = Some(entry.id);
                        }
                        break;
                    }
                    _ => return Ok(None),
                }
            }
            blob
        };

        let Some(blob) = blob else {
            return Ok(None);
        };

        if !self.holds(&blob) {
            self.fetch(&[&blob], None, None, &[]).await?;
        }

        let state = self.lock();

        match state.objects.get(&blob) {
            Some(Object::Blob(data)) => Ok(Some(data.clone())),
            _ => bail!("{blob} is not on the mirror"),
        }
    }

    /// The commit `r#ref` points at, following annotated tags; `None` when unadvertised.
    pub(crate) async fn resolve_ref(&self, r#ref: &str) -> Result<Option<FileCommit>> {
        let peeled = format!("{ref}^{{}}");
        let id = {
            let state = self.lock();
            state
                .refs
                .iter()
                .find(|(name, _)| *name == peeled)
                .or_else(|| state.refs.iter().find(|(name, _)| name == r#ref))
                .map(|(_, id)| id.clone())
        };

        let Some(id) = id else {
            return Ok(None);
        };

        // A depth of one brings a tagged commit and its trees, but no blob.
        self.fetch(&[&id], Some(1), Some("blob:none"), &[]).await?;
        let target = {
            let state = self.lock();
            match state.objects.get(&id) {
                Some(Object::Tag(data)) => git::parse_tag(data)?,
                Some(_) => id,
                None => bail!("{ref} is not on the mirror"),
            }
        };

        self.commit(&target).await
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn holds(&self, id: &str) -> bool {
        self.lock().objects.contains_key(id)
    }

    async fn advertise(
        http: Arc<dyn HttpClient>,
        url: &str,
        auth: Option<&GitHttpAuth>,
    ) -> Result<git::Advertisement> {
        let mut builder = Request::get(format!("{url}/info/refs?service=git-upload-pack"));

        if let Some(auth) = auth
            && let Some(authorization) = auth.header_value(url).await?
        {
            builder = builder.header("Authorization", authorization);
        }

        let request = builder.body(AsyncBody::from(()))?;
        let body = Self::request(&http, request).await?;

        git::parse_info_refs(&body)
    }

    async fn request(http: &Arc<dyn HttpClient>, request: Request<AsyncBody>) -> Result<Vec<u8>> {
        let mut response = http.send(request).await?;
        let status = response.status();
        let mut body = Vec::new();
        response.body_mut().read_to_end(&mut body).await?;
        if !status.is_success() {
            let preview = body.len().min(200);
            bail!(
                "HTTP {status}: {}",
                String::from_utf8_lossy(&body[..preview])
            );
        }
        Ok(body)
    }

    /// Runs one upload-pack exchange and stores the objects it returns.
    async fn fetch(
        &self,
        wants: &[&str],
        deepen: Option<u32>,
        filter: Option<&str>,
        haves: &[String],
    ) -> Result<()> {
        let (url, capabilities) = {
            let state = self.lock();
            (state.url.clone(), state.capabilities.clone())
        };

        let advertised = |capability: &str| capabilities.iter().any(|known| known == capability);
        let mut requested: Vec<&str> = ["ofs-delta", "no-progress", "side-band-64k"]
            .into_iter()
            .filter(|capability| advertised(capability))
            .collect();

        let filter = filter.filter(|_| advertised("filter"));
        if filter.is_some() {
            requested.push("filter");
        }

        let deepen = deepen.filter(|_| advertised("shallow"));
        let side_band = advertised("side-band-64k");
        let haves: Vec<&str> = haves.iter().map(String::as_str).collect();
        let body = git::upload_pack_request(wants, &requested, deepen, filter, &haves);

        let mut builder = Request::post(format!("{url}/git-upload-pack"))
            .header("Content-Type", "application/x-git-upload-pack-request")
            .header("Accept", "application/x-git-upload-pack-result");

        if let Some(auth) = &self.auth
            && let Some(authorization) = auth.header_value(&url).await?
        {
            builder = builder.header("Authorization", authorization);
        }

        let request = builder.body(AsyncBody::from(body))?;
        let response = Self::request(&self.http, request).await?;
        let pack = git::unpack_upload_pack(&response, side_band)?;

        let objects = git::parse_pack(&pack, &self.lock().objects)?;
        self.lock().objects.extend(objects);

        Ok(())
    }

    /// Holds the commit and its trees before returning; blobs stay on the mirror.
    async fn ensure_tree(&self, commit: &str) -> Result<()> {
        if root_tree(&self.lock(), commit).is_ok() {
            return Ok(());
        }

        if !is_object_id(commit) {
            bail!("{commit} is not on the mirror");
        }

        self.fetch(&[commit], Some(1), Some("blob:none"), &[])
            .await?;

        root_tree(&self.lock(), commit)
            .map(drop)
            .map_err(|_| anyhow!("{commit} is not on the mirror"))
    }

    /// Holds the whole history of `tip`; `haves` are tips whose whole history is held too.
    async fn ensure_history(&self, tip: &str, haves: &[String]) -> Result<()> {
        let mut known: Vec<String> = {
            let state = self.lock();

            if state.history.as_deref() == Some(tip) {
                return Ok(());
            }

            state
                .history
                .iter()
                .filter(|history| history.as_str() != tip)
                .cloned()
                .collect()
        };

        for have in haves {
            if have != tip && !known.contains(have) {
                known.push(have.clone());
            }
        }
        self.fetch(&[tip], None, Some("tree:0"), &known).await?;

        let mut state = self.lock();
        if !state.objects.contains_key(tip) {
            bail!("{tip} is not on the mirror");
        }
        state.history = Some(tip.to_owned());

        Ok(())
    }

    /// Commits reachable from `tip`, newest first, stopping before anything in `hidden`.
    fn walk(&self, tip: &str, hidden: &HashSet<String>) -> Result<Vec<(String, git::Commit)>> {
        let state = self.lock();
        let mut queue = Queue::new();
        let mut seen = HashSet::new();
        let mut commits = Vec::new();

        enqueue(&state, hidden, &mut queue, &mut seen, tip)?;

        while let Some(Reverse((_, id))) = queue.pop() {
            let commit = commit_data(&state, &id)?;
            for parent in &commit.parents {
                enqueue(&state, hidden, &mut queue, &mut seen, parent)?;
            }
            commits.push((id, commit));
        }

        Ok(commits)
    }

    fn ancestors(&self, commit: &str) -> Result<HashSet<String>> {
        Ok(self
            .walk(commit, &HashSet::new())?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    /// Blob ids of `commit` keyed by path; trees are walked and submodules skipped.
    fn blobs(&self, commit: &str) -> Result<HashMap<String, String>> {
        let state = self.lock();
        let mut blobs = HashMap::new();
        let mut queue = vec![(root_tree(&state, commit)?, PathBuf::new())];

        while let Some((tree, dir)) = queue.pop() {
            let Some(Object::Tree(data)) = state.objects.get(&tree) else {
                bail!("commit {commit} has trees missing from the mirror");
            };

            for entry in git::parse_tree(data)? {
                let path = dir.join(String::from_utf8_lossy(&entry.name).as_ref());
                match entry.kind {
                    EntryKind::Tree => queue.push((entry.id, path)),
                    EntryKind::Blob => {
                        blobs.insert(path.to_string_lossy().into_owned(), entry.id);
                    }
                    EntryKind::Submodule => {}
                }
            }
        }

        Ok(blobs)
    }

    /// Diffs two `path → blob id` maps, fetching the blobs it does not hold yet.
    async fn diff_blobs(
        &self,
        old: &HashMap<String, String>,
        new: &HashMap<String, String>,
    ) -> Result<CommitDiff> {
        let changes = git::changed_blobs(old, new);
        let missing = {
            let state = self.lock();
            let mut missing = HashSet::new();
            changes.iter().for_each(|(_, before, after)| {
                for id in [before, after].into_iter().flatten() {
                    if !state.objects.contains_key(id) {
                        missing.insert(id.clone());
                    }
                }
            });
            missing
        };

        if !missing.is_empty() {
            let wants: Vec<&str> = missing.iter().map(String::as_str).collect();
            self.fetch(&wants, None, None, &[]).await?;
        }

        let state = self.lock();
        let files = changes
            .into_iter()
            .map(|(path, before, after)| {
                let blob = |id: &Option<String>| -> Result<&[u8]> {
                    match id.as_ref().map(|id| (id, state.objects.get(id))) {
                        Some((_, Some(Object::Blob(data)))) => Ok(data),
                        Some((id, Some(_))) => bail!("{id} is not a blob"),
                        Some((id, None)) => bail!("{id} is not on the mirror"),
                        None => Ok(&[]),
                    }
                };

                let status = match (&before, &after) {
                    (None, Some(_)) => DiffStatus::Added,
                    (Some(_), None) => DiffStatus::Deleted,
                    _ => DiffStatus::Modified,
                };

                let (binary, hunks, insertions, deletions) =
                    blob_diff(blob(&before)?, blob(&after)?)?;

                Ok(FileDiff::new(
                    path, None, status, insertions, deletions, binary, hunks,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(CommitDiff::new(files))
    }

    /// Sorted ref names under `prefix` without it, skipping the peeled `^{}` entries.
    fn ref_names(refs: &[(String, String)], prefix: &str) -> Vec<String> {
        let mut names: Vec<String> = refs
            .iter()
            .filter(|(name, _)| name.starts_with(prefix) && !name.ends_with("^{}"))
            .map(|(name, _)| name[prefix.len()..].to_owned())
            .collect();
        names.sort();
        names
    }
}

/// Schedules `id` unless it is hidden or was seen before.
fn enqueue(
    state: &State,
    hidden: &HashSet<String>,
    queue: &mut Queue,
    seen: &mut HashSet<String>,
    id: &str,
) -> Result<()> {
    if hidden.contains(id) || !seen.insert(id.to_owned()) {
        return Ok(());
    }

    queue.push(Reverse((
        commit_data(state, id)?.committer_time,
        id.to_owned(),
    )));

    Ok(())
}

fn commit_data(state: &State, id: &str) -> Result<git::Commit> {
    match state.objects.get(id) {
        Some(Object::Commit(data)) => git::parse_commit(data),
        Some(_) => bail!("{id} is not a commit"),
        None => bail!("history is incomplete on the mirror"),
    }
}

/// The root tree id of `commit`, which both must be held.
fn root_tree(state: &State, commit: &str) -> Result<String> {
    let tree = commit_data(state, commit)?.tree;
    match state.objects.get(&tree) {
        Some(Object::Tree(_)) => Ok(tree),
        Some(_) => bail!("{tree} is not a tree"),
        None => bail!("commit {commit} has trees missing from the mirror"),
    }
}

/// Every commit reachable from `tip`, itself included.
fn reachable(state: &State, tip: &str) -> Result<HashSet<String>> {
    let mut seen = HashSet::new();
    let mut queue = vec![tip.to_owned()];

    while let Some(id) = queue.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        queue.extend(commit_data(state, &id)?.parents);
    }

    Ok(seen)
}

fn is_object_id(id: &str) -> bool {
    id.len() == 40
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl git::Commit {
    /// The history row of this commit, optionally without its description.
    fn file_commit(&self, id: String, with_description: bool) -> FileCommit {
        FileCommit::new(
            id,
            self.summary.clone(),
            if with_description {
                self.description.clone()
            } else {
                None
            },
            self.author.clone(),
            self.author_time,
            FileCommit::format_date(self.author_time, self.author_offset),
            self.parents.clone(),
        )
    }
}
