mod common;

use common::{keys, tag};
use nostr::prelude::*;
use signed_core::Deletions;

fn deletion(author: &Keys, created_at: u64) -> Event {
    let coordinate = Coordinate::new(Kind::GitRepoAnnouncement, author.public_key())
        .identifier("repo")
        .to_string();

    EventBuilder::new(Kind::EventDeletion)
        .tags(vec![tag(&["a", &coordinate])])
        .custom_created_at(Timestamp::from(created_at))
        .finalize(author)
        .expect("signed event")
}

fn announcement(author: &Keys, created_at: u64) -> Event {
    EventBuilder::new(Kind::GitRepoAnnouncement)
        .tags(vec![tag(&["d", "repo"])])
        .custom_created_at(Timestamp::from(created_at))
        .finalize(author)
        .expect("signed event")
}

#[test]
fn the_newest_deletion_of_a_coordinate_decides() {
    let author = keys(1);
    let now = Timestamp::now().as_secs();

    let deletions = Deletions::from_events(vec![
        deletion(&author, now - 100),
        deletion(&author, now - 200),
    ]);

    assert!(deletions.is_deleted(&announcement(&author, now - 150)));
    assert!(!deletions.is_deleted(&announcement(&author, now - 50)));
}

#[test]
fn a_deletion_by_another_author_does_not_count() {
    let author = keys(1);
    let now = Timestamp::now().as_secs();

    let deletions = Deletions::from_events(vec![deletion(&keys(2), now - 10)]);

    assert!(!deletions.is_deleted(&announcement(&author, now - 50)));
}
