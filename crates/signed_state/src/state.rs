#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashSet;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;

#[cfg(not(target_arch = "wasm32"))]
use anyhow::bail;
use anyhow::{Error, anyhow};
#[cfg(not(target_arch = "wasm32"))]
use gpui::{AppContext, AsyncApp};
use nostr::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use nostr_sdk::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use signed_core::Announcement;
#[cfg(not(target_arch = "wasm32"))]
use signed_git::{GitHttpAuth, RefRejection, Repo};

#[cfg(not(target_arch = "wasm32"))]
use crate::backend::Backend;
use crate::push::grasp_base_url;
#[cfg(not(target_arch = "wasm32"))]
use crate::push::{GraspServer, NonFastForwardError, PushOutcome, stage_state_event};

/// How much to push to the grasp servers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GitPushMode {
    /// Mirror all branches and tags.
    #[default]
    All,
    /// Push `refs/heads/main` only (repo creation).
    Main,
    /// Push only the named ref from the declared state.
    Ref(String),
}

/// How to handle server-only refs when pushing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GitPushPolicy {
    /// Reconcile the local refs with the grasp servers, fetching missing refs before pushing.
    #[default]
    Reconcile,
    /// Declare the local refs only and delete server-only refs while pushing.
    ResetRemote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushStep {
    AnnounceRepository,
    /// Reconcile the repository announcement across its relays.
    SyncAnnouncement,
    /// Publish the state event to one grasp server.
    StageStateEvent(RelayUrl),
    /// Git push to one grasp server.
    PushObjects(RelayUrl),
    /// Fan the state event out to the relays.
    BroadcastStateEvent,
}

#[derive(Debug, Clone)]
pub enum PushStepStatus {
    Running(PushStep),
    Done(PushStep),
    Failed(PushStep, String),
}

impl PushStep {
    pub fn label(&self) -> String {
        match self {
            Self::AnnounceRepository => "Announce repository".to_owned(),
            Self::SyncAnnouncement => "Sync repository announcement".to_owned(),
            Self::StageStateEvent(relay) => format!("Publish state event -> {relay}"),
            Self::BroadcastStateEvent => "Publish state event to relays".to_owned(),
            Self::PushObjects(relay) => format!(
                "Push objects -> {}",
                grasp_base_url(relay).unwrap_or_else(|| relay.to_string())
            ),
        }
    }
}

impl PushStepStatus {
    pub fn step(&self) -> &PushStep {
        match self {
            Self::Running(step) | Self::Done(step) | Self::Failed(step, _) => step,
        }
    }
}

/// A git ref with the commit it points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRef {
    /// Full ref name, like `refs/heads/main` or `refs/tags/v1.0`.
    pub name: String,
    pub commit: Sha1Hash,
}

impl GitRef {
    pub fn new(name: impl Into<String>, commit: &str) -> Result<Self, Error> {
        let commit = Sha1Hash::from_str(commit).map_err(|_| anyhow!("invalid commit: {commit}"))?;

        Ok(Self {
            name: name.into(),
            commit,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncState {
    pub refs: Vec<GitRef>,
    pub head: Option<String>,
    /// Local repository to push from; `None` for states parsed from events.
    pub path: Option<PathBuf>,
    pub mode: GitPushMode,
    pub policy: GitPushPolicy,
    pub force: bool,
}

impl SyncState {
    pub fn build(id: &str, refs: &[GitRef], head: Option<&str>) -> EventBuilder {
        let mut tags = TagsMut::new();
        tags.push(Nip01Tag::identifier(id.to_owned()));

        for git_ref in refs {
            let commit = git_ref.commit.to_string();
            tags.push([git_ref.name.as_str(), commit.as_str()]);
        }

        if let Some(head) = head {
            let head_ref = format!("ref: refs/heads/{head}");
            tags.push(["HEAD", head_ref.as_str()]);
        }

        EventBuilder::new(Kind::RepoState).tags(tags.freeze())
    }

    pub fn parse(event: &Event) -> Self {
        let mut refs = Vec::new();
        let mut head = None;

        for tag in event.tags.iter() {
            match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::Head(branch)) => head = Some(branch),
                Ok(Nip34Tag::RefHead { branch, commit }) => {
                    refs.push(GitRef {
                        name: format!("refs/heads/{branch}"),
                        commit,
                    });
                }
                Ok(Nip34Tag::RefTag { name, commit }) => {
                    refs.push(GitRef {
                        name: format!("refs/tags/{name}"),
                        commit,
                    });
                }
                _ => {}
            }
        }

        Self {
            refs,
            head,
            path: None,
            mode: GitPushMode::default(),
            policy: GitPushPolicy::default(),
            force: false,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Reads the refs and head of a local repository, ready to push.
    pub fn from_repo(path: &Path) -> Result<Self, Error> {
        let repo = Repo::open(path)?;
        let state = repo.ref_state()?;

        let refs = state
            .refs
            .iter()
            .map(|(name, commit)| GitRef::new(name, commit))
            .collect::<Result<Vec<_>, Error>>()?;

        Ok(Self {
            refs,
            head: state.head,
            path: Some(path.to_path_buf()),
            mode: GitPushMode::default(),
            policy: GitPushPolicy::default(),
            force: false,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Reconciles the local repository with the grasp servers, fetching missing refs.
    pub async fn reconcile(
        &mut self,
        announcement: &Announcement,
        published_state: &[GitRef],
        auth: Option<&GitHttpAuth>,
        cx: &mut AsyncApp,
    ) -> Result<(), Error> {
        if self.policy == GitPushPolicy::ResetRemote || self.refs.is_empty() {
            return Ok(());
        }

        let Some(path) = self.path.clone() else {
            return Ok(());
        };

        let local: Vec<(String, String)> = self
            .refs
            .iter()
            .map(|git_ref| (git_ref.name.clone(), git_ref.commit.to_string()))
            .collect();

        let urls: Vec<String> = announcement
            .clone
            .iter()
            .map(|url| url.to_string())
            .collect();

        let published_state: Vec<(String, String)> = published_state
            .iter()
            .map(|git_ref| (git_ref.name.clone(), git_ref.commit.to_string()))
            .collect();

        let force = self.force;
        let auth = auth.cloned();
        let snapshot_path = path.clone();

        let missing = cx
            .background_spawn(async move {
                Self::reconcile_refs(&path, &local, &urls, &published_state, force, auth.as_ref())
            })
            .await?;

        if !missing.is_empty() {
            let (mode, policy, force) = (self.mode.clone(), self.policy, self.force);
            *self = cx
                .background_spawn(async move { Self::from_repo(&snapshot_path) })
                .await?;
            self.mode = mode;
            self.policy = policy;
            self.force = force;
        }

        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn reconcile_refs(
        path: &Path,
        local: &[(String, String)],
        urls: &[String],
        published_state: &[(String, String)],
        force: bool,
        auth: Option<&GitHttpAuth>,
    ) -> Result<Vec<String>, Error> {
        let repo = Repo::open(path)?;

        // Refs the servers advertise that the local repository lacks
        let mut missing: Vec<(String, Vec<String>)> = Vec::new();
        // Diverged server tips that exist only on the servers
        let mut backups: Vec<(String, String, Vec<String>)> = Vec::new();
        let mut rejections: Vec<RefRejection> = Vec::new();
        let mut rejected_names: HashSet<String> = HashSet::new();

        if !force {
            for (name, state_oid) in published_state {
                let Some((_, local_oid)) = local.iter().find(|(local_name, _)| local_name == name)
                else {
                    continue;
                };

                if let Some(rejection) = repo.check_fast_forward(name, state_oid, local_oid)?
                    && rejected_names.insert(name.clone())
                {
                    rejections.push(rejection);
                }
            }
        }

        for url in urls {
            let Ok(remote_refs) = repo.ls_remote(url, auth) else {
                continue;
            };

            for (name, oid) in remote_refs {
                let Some((_, local_oid)) = local.iter().find(|(local_name, _)| local_name == &name)
                else {
                    match missing.iter_mut().find(|(known, _)| known == &name) {
                        Some((_, sources)) => sources.push(url.clone()),
                        None => missing.push((name, vec![url.clone()])),
                    }
                    continue;
                };

                if local_oid == &oid {
                    continue;
                }

                if !force {
                    if let Some(rejection) = repo.check_fast_forward(&name, &oid, local_oid)?
                        && rejected_names.insert(name.clone())
                    {
                        rejections.push(rejection);
                    }
                } else if repo.merge_base(local_oid, &oid).is_err() {
                    match backups.iter_mut().find(|(known, _, _)| known == &name) {
                        Some((_, _, sources)) => sources.push(url.clone()),
                        None => backups.push((name.clone(), oid.clone(), vec![url.clone()])),
                    }
                }
            }
        }

        if !rejections.is_empty() {
            return Err(Error::new(NonFastForwardError { rejections }));
        }

        let mut failures = Vec::new();

        for (name, sources) in &missing {
            let refspec = format!("+{name}:{name}");
            if let Err(error) = repo.fetch_refs(sources, &refspec, auth) {
                log::warn!("failed to fetch {name} from grasp servers: {error}");
                failures.push(name.clone());
            }
        }

        for (name, oid, sources) in &backups {
            let refspec = format!("+{name}:refs/nostr/backup/{oid}");
            if let Err(error) = repo.fetch_refs(sources, &refspec, auth) {
                log::warn!("failed to back up {name} from grasp servers: {error}");
            }
        }

        match failures.is_empty() {
            true => Ok(missing
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>()),
            false => bail!(
                "could not fetch {} from any grasp server",
                failures.join(", ")
            ),
        }
    }

    /// State event for these refs; the caller signs it.
    pub fn state_event(&self, repo_id: &str) -> EventBuilder {
        Self::build(repo_id, &self.refs, self.head.as_deref())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(clippy::too_many_arguments, reason = "push target and auth inputs")]
    /// Push the state event and objects to the grasp servers, calling `on_step` for each step.
    pub async fn push_to_grasps<P>(
        &self,
        client: &Client,
        event: Event,
        announcement: &Announcement,
        auth: Option<&GitHttpAuth>,
        excluded_private: &HashSet<RelayUrl>,
        cx: &mut AsyncApp,
        on_step: &mut P,
    ) -> Result<PushOutcome, Error>
    where
        P: FnMut(PushStepStatus, &mut AsyncApp) -> Result<(), Error>,
    {
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| anyhow!("push requires a local repository"))?;

        let owner = announcement
            .owner
            .to_bech32()
            .map_err(|error| anyhow!("could not encode the repository owner: {error}"))?;

        let mut outcome = PushOutcome::default();

        let policy = self.policy;
        let force = self.force || policy == GitPushPolicy::ResetRemote;
        let mode = self.mode.clone();
        let refs = self.refs.clone();

        let declared: Vec<String> = self
            .refs
            .iter()
            .map(|git_ref| git_ref.name.clone())
            .collect();

        for relay in &announcement.relays {
            let step = PushStep::StageStateEvent(relay.clone());

            // The relay must accept the state event before the git push is allowed.
            on_step(PushStepStatus::Running(step.clone()), cx)?;

            // Get base URL for the git push
            let base = grasp_base_url(relay).unwrap_or_default();

            // Ensure the relay is connected before sending the event.
            if let Err(error) = client.add_relay(relay).and_connect().await {
                let reason = format!("{error:#}");
                on_step(PushStepStatus::Failed(step, reason.clone()), cx)?;
                outcome.servers.push(GraspServer::failed(relay, reason));
                continue;
            }

            let staged = stage_state_event(client, &event, relay).await;

            if let Err(error) = staged {
                let reason = format!("{error:#}");
                on_step(PushStepStatus::Failed(step, reason.clone()), cx)?;

                // Record the failure in the outcome and continue to the next relay
                outcome.servers.push(GraspServer::failed(relay, reason));
                continue;
            }

            on_step(PushStepStatus::Done(step), cx)?;

            // Run the git push in the background, reporting progress through the callback
            let step = PushStep::PushObjects(relay.clone());
            on_step(PushStepStatus::Running(step.clone()), cx)?;

            let pushed = cx.background_spawn({
                let path = path.to_path_buf();
                let base = base.clone();
                let owner = owner.clone();
                let repo_id = announcement.id.clone();
                let mode = mode.clone();
                let refs = refs.clone();
                let declared = declared.clone();
                let auth = auth.cloned();

                async move {
                    let repo = Repo::open(&path)?;
                    let prefix = if force { "+" } else { "" };

                    match mode {
                        GitPushMode::Main => {
                            if force {
                                repo.push_refspecs(
                                    &base,
                                    &owner,
                                    &repo_id,
                                    &["+refs/heads/main:refs/heads/main"],
                                    auth.as_ref(),
                                )
                            } else {
                                repo.push_main(&base, &owner, &repo_id, auth.as_ref())
                            }
                        }
                        GitPushMode::Ref(name) => {
                            let Some(git_ref) = refs.iter().find(|git_ref| git_ref.name == name)
                            else {
                                return Err(anyhow!("ref {name} is not declared for this push"));
                            };
                            let refspec = format!("{prefix}{}:{}", git_ref.commit, name);
                            repo.push_refspecs(
                                &base,
                                &owner,
                                &repo_id,
                                &[refspec.as_str()],
                                auth.as_ref(),
                            )
                        }
                        GitPushMode::All => {
                            let mut refspecs = vec![
                                format!("{prefix}refs/heads/*:refs/heads/*"),
                                format!("{prefix}refs/tags/*:refs/tags/*"),
                            ];

                            if policy == GitPushPolicy::ResetRemote {
                                let url = format!("{base}/{owner}/{repo_id}.git");
                                let server_refs = repo.ls_remote(&url, auth.as_ref())?;
                                refspecs.extend(
                                    server_refs
                                        .iter()
                                        .filter(|(name, _)| !declared.contains(name))
                                        .map(|(name, _)| format!(":{name}")),
                                );
                            }

                            let refspecs = refspecs.iter().map(String::as_str).collect::<Vec<_>>();
                            repo.push_refspecs(&base, &owner, &repo_id, &refspecs, auth.as_ref())
                        }
                    }
                }
            });

            match pushed.await {
                Ok(()) => {
                    // Run the callback to report the success
                    on_step(PushStepStatus::Done(step), cx)?;

                    outcome.state_event = Some(event.clone());
                    outcome.servers.push(GraspServer::ok(relay.clone()));
                }
                Err(e) => {
                    // Run the callback to report the failure
                    on_step(PushStepStatus::Failed(step, e.to_string()), cx)?;

                    outcome
                        .servers
                        .push(GraspServer::failed(relay, e.to_string()));
                }
            }
        }

        // GRASP-08 forbids broadcasting private state events outside the repository's relays.
        if outcome.state_event.is_some() && !announcement.private {
            let step = PushStep::BroadcastStateEvent;
            on_step(PushStepStatus::Running(step.clone()), cx)?;

            if let Err(e) = Backend::publish_public(client, &event, excluded_private).await {
                on_step(PushStepStatus::Failed(step, e.to_string()), cx)?;
                log::warn!("failed to broadcast repository state: {e}");
            } else {
                on_step(PushStepStatus::Done(step), cx)?;
            }
        }

        Ok(outcome)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[expect(clippy::too_many_arguments, reason = "announcement and auth inputs")]
    /// Announces the repository and pushes state and objects; the caller signs, so it can retract.
    pub async fn announce_and_push<P>(
        &self,
        client: &Client,
        announcement: Event,
        state_event: Event,
        auth: Option<&GitHttpAuth>,
        excluded_private: &HashSet<RelayUrl>,
        cx: &mut AsyncApp,
        on_step: &mut P,
    ) -> Result<Event, Error>
    where
        P: FnMut(PushStepStatus, &mut AsyncApp) -> Result<(), Error>,
    {
        let step = PushStep::AnnounceRepository;
        on_step(PushStepStatus::Running(step.clone()), cx)?;

        let published = Announcement::from_event(&announcement)?;

        let publish_result = if published.private {
            Backend::publish_to_relays(client, &announcement, &published.relays).await
        } else {
            for url in &published.relays {
                if let Err(e) = client.add_relay(url).and_connect().await {
                    log::warn!("failed to connect relay {url}: {e}");
                }
            }
            Backend::publish_public(client, &announcement, excluded_private).await
        };

        if let Err(error) = publish_result {
            on_step(PushStepStatus::Failed(step, error.to_string()), cx)?;
            return Err(error);
        }

        on_step(PushStepStatus::Done(step), cx)?;

        let outcome = if self.refs.is_empty() {
            PushOutcome::default()
        } else {
            self.push_to_grasps(
                client,
                state_event,
                &published,
                auth,
                excluded_private,
                cx,
                on_step,
            )
            .await?
        };

        if outcome.accepted() == 0 {
            bail!(
                "Repository was announced, but the push to grasp servers failed: {}",
                outcome.failure_summary()
            );
        }

        Ok(announcement)
    }
}
