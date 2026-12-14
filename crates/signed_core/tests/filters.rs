mod common;

use common::{keys, kind_tag, signed};
use nostr::prelude::*;
use signed_core::{Filters, GitEvent};

#[test]
fn comment_activity_depends_on_the_uppercase_k_tag() {
    let on_git = signed(&keys(1), Kind::Comment, vec![kind_tag("K", Kind::GitIssue)]);
    let on_repo = signed(
        &keys(1),
        Kind::Comment,
        vec![kind_tag("K", Kind::GitRepoAnnouncement)],
    );
    let on_note = signed(&keys(1), Kind::Comment, vec![kind_tag("K", Kind::TextNote)]);

    assert!(on_git.is_git_activity());
    assert!(on_repo.is_git_activity());
    assert!(!on_note.is_git_activity());
    assert!(!signed(&keys(1), Kind::Comment, Vec::new()).is_git_activity());
}

#[test]
fn status_activity_depends_on_the_lowercase_k_tag() {
    let status = signed(
        &keys(1),
        Kind::GitStatusClosed,
        vec![kind_tag("k", Kind::GitPullRequest)],
    );
    let unrelated = signed(
        &keys(1),
        Kind::GitStatusClosed,
        vec![kind_tag("k", Kind::Metadata)],
    );

    assert!(status.is_git_activity());
    assert!(!unrelated.is_git_activity());
    assert!(!signed(&keys(1), Kind::GitStatusClosed, Vec::new()).is_git_activity());
}

#[test]
fn relay_list_filter_targets_author_and_kind() {
    let public_key = keys(1).public_key();
    let filter = Filters::relay_list(public_key);

    assert_eq!(filter.kinds, Some([Kind::RelayList].into()));
    assert_eq!(filter.authors, Some([public_key].into()));
}

#[test]
fn user_metadata_includes_relay_list_filter() {
    let public_key = keys(1).public_key();
    let filters = Filters::user_metadata(public_key);

    assert!(filters.iter().any(|filter| {
        filter
            .kinds
            .as_ref()
            .is_some_and(|kinds| kinds.contains(&Kind::RelayList))
            && filter
                .authors
                .as_ref()
                .is_some_and(|authors| authors.contains(&public_key))
            && filter.limit == Some(1)
    }));
}
