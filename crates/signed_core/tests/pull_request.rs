use nostr::prelude::*;
use signed_core::{GitEvent, PullRequest};

fn keys() -> Keys {
    Keys::new(
        SecretKey::from_hex("0000000000000000000000000000000000000000000000000000000000000001")
            .expect("valid secret key"),
    )
}

fn pr_event(content: &str, tags: Vec<Tag>) -> Event {
    EventBuilder::new(Kind::GitPullRequest)
        .content(content)
        .tags(tags)
        .finalize(&keys())
        .expect("signed event")
}

fn patch_event(content: &str, tags: Vec<Tag>, created_at: u64) -> Event {
    EventBuilder::new(Kind::GitPatch)
        .content(content)
        .tags(tags)
        .custom_created_at(Timestamp::from(created_at))
        .finalize(&keys())
        .expect("signed event")
}

fn tag(fields: &[&str]) -> Tag {
    Tags::parse([fields])
        .expect("valid tag")
        .into_iter()
        .next()
        .expect("valid tag")
}

#[test]
fn pull_request_patch_joins_the_whole_patch_set() {
    let root = patch_event("patch-one", vec![], 100);
    let second = patch_event("patch-two", vec![tag(&["e", &root.id.to_hex()])], 200);
    let pr = pr_event("description", vec![tag(&["e", &root.id.to_hex()])]);

    assert_eq!(
        PullRequest::new(&pr).patch([&root, &second]),
        "patch-one\npatch-two"
    );
    assert_eq!(
        PullRequest::new(&pr).patches([&root, &second]),
        vec![&root, &second]
    );
}

#[test]
fn pull_request_patches_walks_the_reply_chain_in_order() {
    let root = patch_event("patch-one", vec![], 100);
    let second = patch_event("patch-two", vec![tag(&["e", &root.id.to_hex()])], 200);
    let third = patch_event("patch-three", vec![tag(&["e", &second.id.to_hex()])], 300);
    let pr = pr_event("description", vec![tag(&["e", &root.id.to_hex()])]);

    let series = PullRequest::new(&pr).patches([&third, &root, &second]);
    assert_eq!(
        series
            .iter()
            .map(|p| p.content.as_str())
            .collect::<Vec<_>>(),
        vec!["patch-one", "patch-two", "patch-three"]
    );
}

#[test]
fn pull_request_patches_finds_the_set_via_the_tip_commit() {
    let root = patch_event("patch-one", vec![], 100);
    let tip = "1111111111111111111111111111111111111111";
    let last = patch_event(
        "patch-two",
        vec![tag(&["e", &root.id.to_hex()]), tag(&["r", tip])],
        200,
    );
    let pr = pr_event("description", vec![tag(&["c", tip])]);

    let series = PullRequest::new(&pr).patches([&root, &last]);
    assert_eq!(
        series
            .iter()
            .map(|p| p.content.as_str())
            .collect::<Vec<_>>(),
        vec!["patch-one", "patch-two"]
    );
}

const COMMIT_HEX: &str = "1111111111111111111111111111111111111111";
const OTHER_ROOT_HEX: &str = "2222222222222222222222222222222222222222";

fn signed_at(kind: Kind, tags: Vec<Tag>, created_at: u64) -> Event {
    EventBuilder::new(kind)
        .tags(tags)
        .custom_created_at(Timestamp::from(created_at))
        .finalize(&keys())
        .expect("signed event")
}

fn pr_root() -> Event {
    signed_at(
        Kind::GitPullRequest,
        vec![tag(&["c", COMMIT_HEX]), tag(&["branch-name", "feature/x"])],
        100,
    )
}

#[test]
fn latest_update_picks_newest_revision_of_the_root() {
    let root = pr_root();
    let root_hex = root.id.to_hex();

    let revision = |created_at: u64| {
        signed_at(
            Kind::GitPullRequestUpdate,
            vec![tag(&["E", &root_hex])],
            created_at,
        )
    };
    let unrelated = signed_at(
        Kind::GitPullRequestUpdate,
        vec![tag(&["E", OTHER_ROOT_HEX])],
        999,
    );

    let events = [unrelated, revision(200), root.clone(), revision(300)];
    let latest = PullRequest::latest_update(events.iter(), &root).expect("an update");

    assert_eq!(latest.created_at.as_secs(), 300);
    assert_eq!(latest.kind, Kind::GitPullRequestUpdate);
}

#[test]
fn latest_update_ignores_other_authors() {
    let root = pr_root();
    let root_hex = root.id.to_hex();
    let other = Keys::new(
        SecretKey::from_hex("0000000000000000000000000000000000000000000000000000000000000002")
            .expect("valid secret key"),
    );
    let stranger = EventBuilder::new(Kind::GitPullRequestUpdate)
        .tags([tag(&["E", &root_hex])])
        .custom_created_at(Timestamp::from(999))
        .finalize(&other)
        .expect("signed event");

    assert!(PullRequest::latest_update([&stranger, &root].into_iter(), &root).is_none());
}

#[test]
fn pull_request_patches_uses_latest_root_revision_without_superseded_root() {
    let p1 = patch_event("orig-1", vec![tag(&["t", "root"])], 100);
    let p2 = patch_event(
        "orig-2",
        vec![tag(&["e", &p1.id.to_hex(), "", "reply"])],
        110,
    );
    let pr = pr_event("description", vec![tag(&["e", &p1.id.to_hex()])]);

    let r1 = patch_event(
        "rev1-1",
        vec![
            tag(&["t", "root-revision"]),
            tag(&["e", &p1.id.to_hex(), "", "reply"]),
        ],
        200,
    );
    let r2 = patch_event(
        "rev1-2",
        vec![tag(&["e", &r1.id.to_hex(), "", "reply"])],
        210,
    );

    let r3 = patch_event(
        "rev2-1",
        vec![
            tag(&["t", "root-revision"]),
            tag(&["e", &r1.id.to_hex(), "", "reply"]),
        ],
        300,
    );
    let r4 = patch_event(
        "rev2-2",
        vec![tag(&["e", &r3.id.to_hex(), "", "reply"])],
        310,
    );

    let stranger_keys = Keys::new(
        SecretKey::from_hex("0000000000000000000000000000000000000000000000000000000000000002")
            .expect("valid secret key"),
    );
    let s1 = EventBuilder::new(Kind::GitPatch)
        .content("stranger-rev")
        .tags([
            tag(&["t", "root-revision"]),
            tag(&["e", &p1.id.to_hex(), "", "reply"]),
        ])
        .custom_created_at(Timestamp::from(999))
        .finalize(&stranger_keys)
        .expect("signed event");

    let series = PullRequest::new(&pr).patches([&p1, &p2, &r1, &r2, &r3, &r4, &s1]);
    assert_eq!(
        series
            .iter()
            .map(|patch| patch.content.as_str())
            .collect::<Vec<_>>(),
        vec!["rev2-1", "rev2-2"]
    );
}

#[test]
fn pull_request_patches_for_tip_stops_at_root_revision() {
    let original_tip = "1111111111111111111111111111111111111111";
    let updated_tip = "3333333333333333333333333333333333333333";

    let p1 = patch_event(
        "orig-1",
        vec![tag(&["t", "root"]), tag(&["commit", original_tip])],
        100,
    );
    let r1 = patch_event(
        "rev-1",
        vec![
            tag(&["t", "root-revision"]),
            tag(&["e", &p1.id.to_hex(), "", "reply"]),
        ],
        200,
    );
    let r2 = patch_event(
        "rev-2",
        vec![
            tag(&["e", &r1.id.to_hex(), "", "reply"]),
            tag(&["commit", updated_tip]),
        ],
        210,
    );
    let pr = pr_event("description", vec![tag(&["c", original_tip])]);

    let series = PullRequest::new(&pr).patches_for_tip(Some(updated_tip), [&p1, &r1, &r2]);
    assert_eq!(
        series
            .iter()
            .map(|patch| patch.content.as_str())
            .collect::<Vec<_>>(),
        vec!["rev-1", "rev-2"]
    );
}

#[test]
fn parse_labels_normalizes_and_deduplicates() {
    assert!(PullRequest::parse_labels("").is_empty());
    assert!(PullRequest::parse_labels("  , , # , ## ").is_empty());
    assert_eq!(
        PullRequest::parse_labels(" #bug , good first issue , bug , , #UI , ## bug "),
        vec![
            "bug".to_owned(),
            "good first issue".to_owned(),
            "UI".to_owned(),
        ]
    );
}

#[test]
fn pull_request_labels_round_trip_and_patch_skips_markers() {
    let keys = keys();
    let repo_addr =
        Coordinate::new(Kind::GitRepoAnnouncement, keys.public_key()).identifier("demo");
    let commit = Sha1Hash::from_hex(COMMIT_HEX).expect("valid commit hash");

    let with_labels = GitPullRequest {
        repository: repo_addr.clone(),
        content: "Body".to_owned(),
        subject: Some("Add labels".to_owned()),
        labels: PullRequest::normalize_labels(["#bug", "good first issue", "bug", "UI"]),
        current_commit: commit,
        clone: vec![Url::parse("https://example.com/demo.git").expect("valid url")],
        branch_name: Some("feat/labels".to_owned()),
        merge_base: None,
        root_patch_event: None,
    }
    .into_event_builder()
    .finalize(&keys)
    .expect("sign pull request");

    let t_tags: Vec<&str> = with_labels.tags.hashtags().collect();
    assert_eq!(t_tags, vec!["bug", "good first issue", "ui"]);
    assert_eq!(
        with_labels.labels(),
        vec![
            "bug".to_owned(),
            "good first issue".to_owned(),
            "ui".to_owned(),
        ]
    );

    let without_labels = GitPullRequest {
        repository: repo_addr,
        content: "Body".to_owned(),
        subject: Some("No labels".to_owned()),
        labels: PullRequest::normalize_labels(Vec::<String>::new()),
        current_commit: commit,
        clone: vec![Url::parse("https://example.com/demo.git").expect("valid url")],
        branch_name: None,
        merge_base: None,
        root_patch_event: None,
    }
    .into_event_builder()
    .finalize(&keys)
    .expect("sign pull request");

    assert_eq!(without_labels.tags.hashtags().count(), 0);
    assert!(without_labels.labels().is_empty());

    let patch = patch_event(
        "patch body",
        vec![
            tag(&["t", "root"]),
            tag(&["t", "root-revision"]),
            tag(&["t", "bug"]),
            tag(&["t", "bug"]),
        ],
        100,
    );
    assert_eq!(patch.labels(), vec!["bug".to_owned()]);

    let pr_with_root_label = pr_event("pr body", vec![tag(&["t", "root"]), tag(&["t", "ui"])]);
    assert_eq!(
        pr_with_root_label.labels(),
        vec!["root".to_owned(), "ui".to_owned()]
    );
}
