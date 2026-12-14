use std::time::Duration;

use nostr::prelude::*;

use crate::KIND_PRIVATE_GIT_RELAY_LIST;

pub const ACTIVITY_KINDS: [Kind; 9] = [
    Kind::Comment,
    Kind::GitPatch,
    Kind::GitPullRequest,
    Kind::GitPullRequestUpdate,
    Kind::GitIssue,
    Kind::GitStatusOpen,
    Kind::GitStatusApplied,
    Kind::GitStatusClosed,
    Kind::GitStatusDraft,
];

const NOTIFICATION_KINDS: [Kind; 8] = [
    Kind::GitIssue,
    Kind::GitPullRequest,
    Kind::GitPatch,
    Kind::GitPullRequestUpdate,
    Kind::GitStatusOpen,
    Kind::GitStatusApplied,
    Kind::GitStatusClosed,
    Kind::GitStatusDraft,
];

const GIT_ROOT_KINDS: [Kind; 4] = [
    Kind::GitIssue,
    Kind::GitPatch,
    Kind::GitPullRequest,
    Kind::GitRepoAnnouncement,
];

pub struct Filters;

impl Filters {
    const DELETIONS_LOOKBACK: Duration = Duration::from_secs(3 * 365 * 86_400);

    pub fn is_repo_kind(kind: Kind) -> bool {
        kind == Kind::GitRepoAnnouncement
            || kind == Kind::RepoState
            || kind == Kind::EventDeletion
            || kind == Kind::RequestToVanish
            || ACTIVITY_KINDS.contains(&kind)
    }

    pub(crate) fn is_git_comment(event: &Event) -> bool {
        event.kind == Kind::Comment
            && event
                .tags
                .iter()
                .find(|tag| tag.kind() == "K")
                .and_then(|tag| tag.content())
                .and_then(|value| value.parse::<Kind>().ok())
                .is_some_and(|kind| GIT_ROOT_KINDS.contains(&kind))
    }

    pub(crate) fn is_git_status(event: &Event) -> bool {
        event
            .tags
            .iter()
            .find(|tag| tag.kind() == "k")
            .and_then(|tag| tag.content())
            .and_then(|value| value.parse::<Kind>().ok())
            .is_some_and(|kind| GIT_ROOT_KINDS.contains(&kind))
    }

    pub fn statuses_for(roots: impl IntoIterator<Item = EventId>) -> Filter {
        Filter::new()
            .kinds([
                Kind::GitStatusOpen,
                Kind::GitStatusApplied,
                Kind::GitStatusClosed,
                Kind::GitStatusDraft,
            ])
            .events(roots)
    }

    pub fn grasp_list(public_key: PublicKey) -> Filter {
        Filter::new()
            .kind(Kind::GitUserGraspList)
            .author(public_key)
    }

    pub fn relay_list(public_key: PublicKey) -> Filter {
        Filter::new().kind(Kind::RelayList).author(public_key)
    }

    pub fn private_git_relay_list(public_key: PublicKey) -> Filter {
        Filter::new()
            .kind(KIND_PRIVATE_GIT_RELAY_LIST)
            .author(public_key)
    }

    /// Replaceable events, so the latest of each kind is all we need.
    pub fn user_metadata(public_key: PublicKey) -> Vec<Filter> {
        vec![
            Self::relay_list(public_key).limit(1),
            Self::grasp_list(public_key).limit(1),
            Self::private_git_relay_list(public_key).limit(1),
            // NIP-51: code (people who produce NIP-34 events) follow list
            Filter::new()
                .kind(Kind::Custom(10017))
                .author(public_key)
                .limit(1),
            // NIP-51: NIP-34 followed repositories
            Filter::new()
                .kind(Kind::Custom(10018))
                .author(public_key)
                .limit(1),
            Filter::new()
                .kind(Kind::ContactList)
                .author(public_key)
                .limit(1),
            Filter::new()
                .kind(Kind::Metadata)
                .author(public_key)
                .limit(1),
            Filter::new()
                .kind(Kind::MuteList)
                .author(public_key)
                .limit(1),
            Filter::new()
                .kind(Kind::BlossomServerList)
                .author(public_key)
                .limit(1),
        ]
    }

    pub fn comments_for(roots: impl IntoIterator<Item = EventId>) -> Vec<Filter> {
        let roots: Vec<String> = roots.into_iter().map(|id| id.to_hex()).collect();

        if roots.is_empty() {
            return Vec::new();
        }

        vec![
            Filter::new()
                .kind(Kind::Comment)
                .custom_tags(SingleLetterTag::UPPERCASE_E, roots.clone()),
            Filter::new()
                .kind(Kind::Comment)
                .custom_tags(SingleLetterTag::LOWERCASE_E, roots),
        ]
    }

    pub fn notifications(me: PublicKey) -> Vec<Filter> {
        vec![
            Filter::new()
                .kind(Kind::Comment)
                .custom_tags(SingleLetterTag::UPPERCASE_P, [me.to_hex()])
                .custom_tags(SingleLetterTag::UPPERCASE_K, ["1621", "1617", "1618"]),
            Filter::new().kinds(NOTIFICATION_KINDS).pubkey(me),
        ]
    }

    pub fn authored_activity(me: PublicKey) -> Filter {
        Filter::new().kinds(ACTIVITY_KINDS).author(me)
    }

    pub fn all_announcements() -> Filter {
        Filter::new().kind(Kind::GitRepoAnnouncement)
    }

    pub fn all_states() -> Filter {
        Filter::new().kind(Kind::RepoState)
    }

    pub fn deletions() -> Filter {
        Filter::new()
            .kinds([Kind::EventDeletion, Kind::RequestToVanish])
            .since({
                let now = Timestamp::now().as_secs();
                Timestamp::from_secs(now - now % 86_400) - Self::DELETIONS_LOOKBACK
            })
    }
}
