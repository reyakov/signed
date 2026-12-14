use nostr::prelude::*;
use signed_core::{GitEvent, RepoAddr, RepoStatus};

const ROOT_ID_HEX: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";
const MERGE: &str = "3333333333333333333333333333333333333333";

fn keys_from_hex(hex: &str) -> Keys {
    Keys::new(SecretKey::from_hex(hex).expect("valid secret key"))
}

fn root_event_id() -> EventId {
    EventId::from_hex(ROOT_ID_HEX).expect("valid event id")
}

fn status_event(author: &Keys, kind: Kind, root: EventId, created_at: u64) -> Event {
    EventBuilder::new(kind)
        .tags([Nip01Tag::event(root)])
        .custom_created_at(Timestamp::from(created_at))
        .finalize(author)
        .expect("signed event")
}

fn tag(fields: &[&str]) -> Tag {
    Tags::parse([fields])
        .expect("valid tag")
        .into_iter()
        .next()
        .expect("valid tag")
}

fn pull_request(author: &Keys) -> Event {
    EventBuilder::new(Kind::GitPullRequest)
        .content("description")
        .finalize(author)
        .expect("signed event")
}

#[test]
fn latest_status_wins() {
    let owner = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let maintainer =
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000002");
    let root = root_event_id();

    let closed = status_event(&maintainer, Kind::GitStatusClosed, root, 100);
    let open = status_event(&owner, Kind::GitStatusOpen, root, 200);

    assert_eq!(
        RepoStatus::latest(
            [&closed, &open],
            &owner.public_key(),
            &[maintainer.public_key()]
        )
        .map(|event| event.id),
        Some(open.id)
    );
}

#[test]
fn ignores_statuses_from_others() {
    let owner = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let maintainer =
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000002");
    let stranger =
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000003");
    let root = root_event_id();

    let closed = status_event(&stranger, Kind::GitStatusClosed, root, 300);
    let draft = status_event(&maintainer, Kind::GitStatusDraft, root, 100);

    assert_eq!(
        RepoStatus::latest(
            [&closed, &draft],
            &owner.public_key(),
            &[maintainer.public_key()]
        )
        .map(|event| event.id),
        Some(draft.id)
    );
}

#[test]
fn applied_status_names_the_commits_it_landed_as() {
    let author = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let repository = RepoAddr::new(
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000002")
            .public_key(),
        "demo",
    );
    let maintainer =
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000003");
    let root = pull_request(&author);
    let commits = [
        Sha1Hash::from_hex(FIRST).expect("sha1"),
        Sha1Hash::from_hex(SECOND).expect("sha1"),
    ];

    let event = RepoStatus::Applied
        .event_builder(&root, &repository, &commits)
        .finalize(&maintainer)
        .expect("signed event");

    assert_eq!(
        event
            .tags
            .iter()
            .map(|tag| tag.into_owned().to_vec())
            .collect::<Vec<_>>(),
        vec![
            vec!["e", &root.id.to_hex(), "", "root"],
            vec!["p", &repository.public_key().to_hex()],
            vec!["p", &author.public_key().to_hex()],
            vec![
                "a",
                &format!(
                    "30617:{}:{}",
                    repository.public_key().to_hex(),
                    repository.identifier()
                ),
            ],
            vec!["applied-as-commits", FIRST, SECOND],
        ]
    );
}

#[test]
fn status_without_commits_has_no_applied_commits_tag() {
    let author = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let repository = RepoAddr::new(author.public_key(), "demo");
    let root = pull_request(&author);

    let event = RepoStatus::Draft
        .event_builder(&root, &repository, &[])
        .finalize(&author)
        .expect("signed event");

    assert_eq!(event.kind, Kind::GitStatusDraft);
    assert!(
        event
            .tags
            .iter()
            .all(|tag| tag.kind() != "applied-as-commits")
    );
}

#[test]
fn applied_commits_lists_the_merge_commit_first() {
    let keys = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let event = EventBuilder::new(Kind::GitStatusApplied)
        .tags([
            tag(&["applied-as-commits", FIRST, SECOND]),
            tag(&["merge-commit", MERGE]),
        ])
        .finalize(&keys)
        .expect("signed event");

    assert_eq!(event.applied_commits(), [MERGE, FIRST, SECOND]);
}

#[test]
fn latest_status_breaks_equal_timestamp_ties_by_event_id() {
    let owner = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let maintainer =
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000002");
    let root = root_event_id();

    let closed = status_event(&maintainer, Kind::GitStatusClosed, root, 200);
    let open = status_event(&owner, Kind::GitStatusOpen, root, 200);
    let expected = closed.id.max(open.id);

    assert_eq!(
        RepoStatus::latest(
            [&closed, &open],
            &owner.public_key(),
            &[maintainer.public_key()]
        )
        .map(|event| event.id),
        Some(expected)
    );
    assert_eq!(
        RepoStatus::latest(
            [&open, &closed],
            &owner.public_key(),
            &[maintainer.public_key()]
        )
        .map(|event| event.id),
        Some(expected)
    );
}

#[test]
fn non_applied_status_ignores_applied_commits() {
    let author = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let repository = RepoAddr::new(author.public_key(), "demo");
    let root = pull_request(&author);
    let commits = [
        Sha1Hash::from_hex(FIRST).expect("sha1"),
        Sha1Hash::from_hex(SECOND).expect("sha1"),
    ];

    let event = RepoStatus::Closed
        .event_builder(&root, &repository, &commits)
        .finalize(&author)
        .expect("signed event");

    assert_eq!(event.kind, Kind::GitStatusClosed);
    assert!(
        event
            .tags
            .iter()
            .all(|tag| tag.kind() != "applied-as-commits")
    );
}

#[test]
fn issue_status_event_builder_targets_issue_root() {
    let author = keys_from_hex("0000000000000000000000000000000000000000000000000000000000000001");
    let repository = RepoAddr::new(
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000002")
            .public_key(),
        "demo",
    );
    let maintainer =
        keys_from_hex("0000000000000000000000000000000000000000000000000000000000000003");
    let root = EventBuilder::new(Kind::GitIssue)
        .content("bug report")
        .finalize(&author)
        .expect("signed event");

    for (status, expected_kind) in [
        (RepoStatus::Closed, Kind::GitStatusClosed),
        (RepoStatus::Applied, Kind::GitStatusApplied),
        (RepoStatus::Open, Kind::GitStatusOpen),
    ] {
        let event = status
            .event_builder(&root, &repository, &[])
            .finalize(&maintainer)
            .expect("signed event");

        assert_eq!(event.kind, expected_kind);
        assert_eq!(
            event
                .tags
                .iter()
                .map(|tag| tag.into_owned().to_vec())
                .collect::<Vec<_>>(),
            vec![
                vec!["e", &root.id.to_hex(), "", "root"],
                vec!["p", &repository.public_key().to_hex()],
                vec!["p", &author.public_key().to_hex()],
                vec![
                    "a",
                    &format!(
                        "30617:{}:{}",
                        repository.public_key().to_hex(),
                        repository.identifier()
                    ),
                ],
            ]
        );
    }
}
