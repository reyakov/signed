use gpui::SharedString;
use signed_core::Announcement;
use signed_state::{RepoListStore, Timestamp};
use utils::relative_time;

use crate::shared::labels::{AnnouncementExt as _, AnnouncementsExt as _};

const RECENT_COUNT: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum RepoFilter {
    #[default]
    All,
    Recent,
    Private,
}

impl RepoFilter {
    /// Indices into the store's `announcements` this filter includes, in display order.
    pub(super) fn visible(self, store: &RepoListStore, query: &str) -> Vec<usize> {
        Self::visible_in(&store.announcements, self, query)
    }

    pub(super) fn visible_in(
        announcements: &[Announcement],
        filter: Self,
        query: &str,
    ) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        let mut indices: Vec<usize> = announcements
            .iter()
            .enumerate()
            .filter(|(_, announcement)| match filter {
                Self::All | Self::Recent => !announcement.private,
                Self::Private => announcement.private,
            })
            .filter(|(_, announcement)| {
                if query.is_empty() {
                    return true;
                }
                let name = announcement.name.as_deref().unwrap_or(&announcement.id);
                name.to_lowercase().contains(&query)
            })
            .map(|(ix, _)| ix)
            .collect();

        if filter == Self::Recent {
            indices.truncate(RECENT_COUNT);
        }

        indices
    }
}

/// One explore card's display strings, built when the row list is rebuilt.
#[derive(Clone)]
pub(super) struct CardData {
    /// Index into the store's `announcements`.
    pub(super) ix: usize,
    /// The announcement's element id.
    pub(super) id: SharedString,
    pub(super) name: SharedString,
    pub(super) description: SharedString,
    pub(super) activity: SharedString,
    pub(super) fork_label: Option<SharedString>,
    pub(super) private: bool,
}

impl CardData {
    pub(super) fn new(
        ix: usize,
        announcement: &Announcement,
        announcements: &[Announcement],
        last_activity: Option<Timestamp>,
    ) -> Self {
        let activity = last_activity
            .map(relative_time)
            .map(|label| SharedString::from(format!("Updated {label}")))
            .unwrap_or_default();

        let fork_label = announcement.upstream.as_ref().and_then(|upstream| {
            let addr = upstream.addr.as_ref()?;
            let name = announcements.upstream_display_name(addr);
            Some(SharedString::from(format!("forked from {name}")))
        });

        Self {
            ix,
            id: SharedString::from(format!("repo-card:{}", announcement.event_id)),
            name: announcement.display_name(),
            description: SharedString::from(announcement.description()),
            activity,
            fork_label,
            private: announcement.private,
        }
    }
}
