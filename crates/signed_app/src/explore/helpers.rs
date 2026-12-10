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
}

impl RepoFilter {
    /// Indices into the store's `announcements` this filter includes, in display order.
    pub(super) fn visible(self, store: &RepoListStore, query: &str) -> Vec<usize> {
        let announcements = &store.announcements;
        let mut indices: Vec<usize> = (0..announcements.len()).collect();
        let query = query.trim().to_lowercase();

        if !query.is_empty() {
            indices.retain(|&ix| {
                let announcement = &announcements[ix];
                let name = announcement.name.as_deref().unwrap_or(&announcement.id);
                name.to_lowercase().contains(&query)
            });
        }

        match self {
            Self::All => {}
            Self::Recent => indices.truncate(RECENT_COUNT),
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr::prelude::{EventBuilder, FinalizeEvent as _, Keys, Kind, SecretKey, Tags};

    /// A repository announcement with the identifier `repo`.
    fn announcement(created_at: u64) -> Announcement {
        let secret = "0000000000000000000000000000000000000000000000000000000000000001";
        let keys = Keys::new(SecretKey::from_hex(secret).expect("valid secret key"));
        let tags = Tags::parse([["d", "repo"]]).expect("valid tags");
        let event = EventBuilder::new(Kind::GitRepoAnnouncement)
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .finalize(&keys)
            .expect("signed event");

        Announcement::from_event(&event).expect("repository announcement")
    }

    #[test]
    fn cards_of_announcements_sharing_an_identifier_have_distinct_ids() {
        let announcements = [announcement(100), announcement(200)];
        let cards: Vec<CardData> = announcements
            .iter()
            .enumerate()
            .map(|(ix, announcement)| CardData::new(ix, announcement, &announcements, None))
            .collect();

        assert_ne!(cards[0].id, cards[1].id);
    }
}
