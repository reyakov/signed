use std::fmt;

use anyhow::{Error, anyhow};
use nostr::prelude::Url;
use nostr_sdk::prelude::*;
use signed_git::RefRejection;

use crate::backend::AnnouncementSyncOutcome;

/// One or more refs were rejected because updating them requires `--force`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonFastForwardError {
    pub rejections: Vec<RefRejection>,
}

impl fmt::Display for NonFastForwardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.rejections.as_slice() {
            [RefRejection::NonFastForward { name, .. }] => {
                write!(
                    f,
                    "non-fast-forward update rejected for {name}; use --force to override"
                )
            }
            [RefRejection::TagExists { name, .. }] => {
                write!(
                    f,
                    "tag {name} already exists on remote; use --force to overwrite"
                )
            }
            rejections => {
                let joined = rejections
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "non-fast-forward push rejected ({joined}); use --force to override"
                )
            }
        }
    }
}

impl std::error::Error for NonFastForwardError {}

#[derive(Debug, Clone)]
pub struct GraspServer {
    relay: RelayUrl,
    reason: Option<String>,
}

#[cfg(not(target_arch = "wasm32"))]
impl GraspServer {
    pub(crate) fn ok(relay: RelayUrl) -> Self {
        Self {
            relay,
            reason: None,
        }
    }

    pub(crate) fn failed(relay: &RelayUrl, reason: impl Into<String>) -> Self {
        Self {
            relay: relay.to_owned(),
            reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PushOutcome {
    pub servers: Vec<GraspServer>,
    /// The newest state event a grasp relay accepted for this push.
    pub state_event: Option<Event>,
    /// Outcome of reconciling the kind `30617` announcement before pushing.
    pub announcement_sync: Option<AnnouncementSyncOutcome>,
}

impl PushOutcome {
    pub fn accepted(&self) -> usize {
        self.servers
            .iter()
            .filter(|server| server.reason.is_none())
            .count()
    }

    pub fn failure_summary(&self) -> String {
        self.servers
            .iter()
            .filter(|server| server.reason.is_some())
            .map(|server| {
                let reason =
                    utils::flatten_whitespace(server.reason.as_deref().unwrap_or("unknown error"));
                format!("{}: {reason}", server.relay)
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// `None` when pre-push announcement reconciliation was skipped or succeeded on every relay.
    pub fn announcement_warning(&self) -> Option<String> {
        self.announcement_sync
            .as_ref()
            .and_then(AnnouncementSyncOutcome::warning)
    }

    /// `None` when every server accepted the push or nothing was pushed.
    pub fn partial_warning(&self) -> Option<String> {
        let accepted = self.accepted();
        if self.servers.is_empty() || accepted == self.servers.len() {
            return None;
        }
        Some(format!(
            "Pushed to {accepted} of {} grasp servers: {}. Republish to sync.",
            self.servers.len(),
            self.failure_summary()
        ))
    }
}

/// `ws://` grasp servers, like ngit, use `http(s)://<host>`.
pub(crate) fn grasp_base_url(relay: &RelayUrl) -> Option<String> {
    let parsed = Url::parse(relay.as_str()).ok()?;
    let host = parsed.host_str()?;
    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();

    let scheme = if relay.scheme().is_secure() {
        "https"
    } else {
        "http"
    };

    Some(format!("{scheme}://{host}{port}"))
}

/// The smart HTTP URL of `repo_id` on a grasp relay.
#[cfg(not(target_arch = "wasm32"))]
pub fn grasp_clone_url(relay: &RelayUrl, owner: &str, repo_id: &str) -> Option<Url> {
    let base = grasp_base_url(relay)?;
    Url::parse(&format!("{base}/{owner}/{repo_id}.git")).ok()
}

/// Sends the state event of a push to a connected `relay`, returning why it was refused.
pub async fn stage_state_event(
    client: &Client,
    event: &Event,
    relay: &RelayUrl,
) -> Result<(), Error> {
    let staging = client.send_event(event).to([relay.clone()]).await;

    match &staging {
        Ok(output) if output.success.contains_key(relay) => Ok(()),
        Ok(output) => {
            Err(anyhow!(output.failed.get(relay).cloned().unwrap_or_else(
                || "relay did not confirm the event".to_owned()
            )))
        }
        Err(error) => Err(anyhow!(
            "could not send the state event to {relay}: {error}"
        )),
    }
}

/// GRASP-06 contributor namespace URL of a pull request tip.
pub(crate) fn grasp06_prs_url(base_url: &str, npub: &str, repo_id: &str) -> String {
    format!("{base_url}/prs/{npub}/{repo_id}.git")
}

/// The author's GRASP-06 `/prs/` URLs come first.
pub(crate) fn pr_clone_urls(prs_urls: Vec<Url>, base_clone_urls: Vec<Url>) -> Vec<Url> {
    let mut seen = std::collections::HashSet::new();
    let mut urls = Vec::new();
    for url in prs_urls.into_iter().chain(base_clone_urls) {
        if seen.insert(url.to_string()) {
            urls.push(url);
        }
    }
    urls
}
