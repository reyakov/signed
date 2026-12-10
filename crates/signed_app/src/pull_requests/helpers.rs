#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use gpui::{SharedString, WeakEntity};
#[cfg(not(target_arch = "wasm32"))]
use nostr::prelude::PublicKey;
#[cfg(not(target_arch = "wasm32"))]
use signed_core::Announcement;
#[cfg(not(target_arch = "wasm32"))]
use signed_core::RepoAddr;
use signed_core::RepoStatus;
#[cfg(not(target_arch = "wasm32"))]
use ui::menu::MenuItem;
#[cfg(not(target_arch = "wasm32"))]
use utils::middle_truncate;

#[cfg(not(target_arch = "wasm32"))]
use super::NewPullRequestView;
#[cfg(not(target_arch = "wasm32"))]
use crate::shared::labels::AnnouncementExt as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullRequestFilter {
    All,
    Open,
    Closed,
    Draft,
    Merged,
}

impl PullRequestFilter {
    pub fn matches(self, status: RepoStatus) -> bool {
        match self {
            Self::All => true,
            Self::Open => status == RepoStatus::Open,
            Self::Closed => status == RepoStatus::Closed,
            Self::Draft => status == RepoStatus::Draft,
            Self::Merged => status == RepoStatus::Applied,
        }
    }

    pub fn empty_message(self) -> &'static str {
        match self {
            Self::All => "No pull requests",
            Self::Open => "No open pull requests",
            Self::Closed => "No closed pull requests",
            Self::Draft => "No draft pull requests",
            Self::Merged => "No merged pull requests",
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub struct ForkCompare {
    pub announcement: Announcement,
    pub namespace: String,
    pub mirror_path: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl ForkCompare {
    pub fn base_ref(name: &str) -> String {
        format!("refs/remotes/origin/{name}")
    }

    pub fn compare_ref(&self, name: &str) -> String {
        format!("refs/fork/{}/{}", self.namespace, name)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn shorten_owner(owner: &PublicKey) -> String {
    owner.to_hex().chars().take(10).collect()
}

#[cfg(not(target_arch = "wasm32"))]
pub fn truncate_label(label: &str) -> SharedString {
    SharedString::from(middle_truncate(label, 18, 0))
}

#[cfg(not(target_arch = "wasm32"))]
pub fn source_menu_items(
    view: WeakEntity<NewPullRequestView>,
    associated: Arc<Vec<PathBuf>>,
    active_path: Option<PathBuf>,
    candidates: Arc<Vec<Announcement>>,
    user: Option<PublicKey>,
    active_fork: Option<RepoAddr>,
) -> Vec<MenuItem> {
    let mut items = Vec::new();
    for (index, path) in associated.iter().enumerate() {
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());

        let target = view.clone();
        let associated = Arc::clone(&associated);

        items.push(
            MenuItem::new(truncate_label(&label))
                .checked(active_path.as_ref() == Some(path))
                .handler(move |window, cx| {
                    let Some(path) = associated.get(index).cloned() else {
                        return;
                    };
                    if let Err(error) = target.update(cx, |this, cx| {
                        this.apply_folder_path(path, window, cx);
                    }) {
                        log::warn!("failed to apply checkout: {error}");
                    }
                }),
        );
    }

    let folder_view = view.clone();
    items.push(
        MenuItem::new("Choose another folder…").handler(move |window, cx| {
            if let Err(error) = folder_view.update(cx, |this, cx| {
                this.choose_checkout(window, cx);
            }) {
                log::warn!("failed to choose checkout: {error}");
            }
        }),
    );
    items.push(MenuItem::separator());

    if candidates.is_empty() {
        items.push(MenuItem::new("No announced forks of this repository").disabled(true));
    } else {
        for (index, candidate) in candidates.iter().enumerate() {
            let subtitle = if Some(candidate.owner) == user {
                SharedString::from("Your fork")
            } else {
                SharedString::from(format!("by {}", shorten_owner(&candidate.owner)))
            };

            let title = format!("{} — {}", candidate.display_name(), subtitle);
            let target = view.clone();
            let candidates = Arc::clone(&candidates);
            let checked = active_fork == Some(candidate.addr());

            items.push(
                MenuItem::new(truncate_label(&title))
                    .checked(checked)
                    .handler(move |window, cx| {
                        let Some(announcement) = candidates.get(index).cloned() else {
                            return;
                        };
                        if let Err(error) = target.update(cx, |this, cx| {
                            this.choose_fork(announcement, window, cx);
                        }) {
                            log::warn!("failed to choose fork: {error}");
                        }
                    }),
            );
        }
    }

    items
}
