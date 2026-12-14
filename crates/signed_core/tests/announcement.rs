use nostr::event::IntoEventBuilder;
use nostr::nips::nip19::Nip19Coordinate;
use nostr::prelude::*;
use signed_core::{Announcement, AnnouncementOptions, RepoAddr, Upstream};

const MAINTAINER_HEX: &str = "68d81165918100b7da43fc28f7d1fc12554466e1115886b9e7bb326f65ec4272";

fn keys() -> Keys {
    Keys::new(
        SecretKey::from_hex("0000000000000000000000000000000000000000000000000000000000000001")
            .expect("valid secret key"),
    )
}

fn announcement_event(tags: &[&[&str]]) -> Event {
    EventBuilder::new(Kind::GitRepoAnnouncement)
        .tags(tags.iter().map(|tag| tag.to_vec()))
        .finalize(&keys())
        .expect("signed event")
}

#[test]
fn parses_full_announcement() {
    let event = announcement_event(&[
        &["d", "my-repo"],
        &["name", "My Repo"],
        &["description", "A test repository"],
        &["web", "https://example.com/repo"],
        &["clone", "https://example.com/repo.git"],
        &["relays", "wss://relay.example.com"],
        &["r", "aa231c4c6a5777dc89b42207b499891a344add5c", "euc"],
        &["maintainers", MAINTAINER_HEX],
        &["t", "rust"],
        &["t", "nostr"],
    ]);

    let announcement = Announcement::from_event(&event).expect("parses");

    assert_eq!(announcement.owner, keys().public_key());
    assert_eq!(announcement.id, "my-repo");
    assert_eq!(announcement.name.as_deref(), Some("My Repo"));
    assert_eq!(
        announcement.description.as_deref(),
        Some("A test repository")
    );
    assert_eq!(
        announcement.web,
        vec![Url::parse("https://example.com/repo").unwrap()]
    );
    assert_eq!(
        announcement.clone,
        vec![Url::parse("https://example.com/repo.git").unwrap()]
    );
    assert_eq!(
        announcement.relays,
        vec![RelayUrl::parse("wss://relay.example.com").unwrap()]
    );
    assert_eq!(
        announcement.euc.as_deref(),
        Some("aa231c4c6a5777dc89b42207b499891a344add5c")
    );
    assert_eq!(
        announcement.maintainers,
        vec![PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey")]
    );
    assert_eq!(announcement.hashtags, vec!["rust", "nostr"]);
}

#[test]
fn drops_malformed_values() {
    let event = announcement_event(&[
        &["d", "my-repo"],
        &["clone", "not a url"],
        &["relays", "wss://good.example.com"],
        &["maintainers", "not-a-pubkey"],
    ]);

    let announcement = Announcement::from_event(&event).expect("parses");

    assert!(announcement.clone.is_empty());
    assert_eq!(
        announcement.relays,
        vec![RelayUrl::parse("wss://good.example.com").unwrap()]
    );
    assert!(announcement.maintainers.is_empty());
}

#[test]
fn description_defaults_when_blank() {
    let tags: [&[&[&str]]; 3] = [
        &[&["d", "my-repo"]],
        &[&["d", "my-repo"], &["description", ""]],
        &[&["d", "my-repo"], &["description", "  "]],
    ];

    for tags in tags {
        let event = announcement_event(tags);
        let announcement = Announcement::from_event(&event).expect("parses");

        assert_eq!(announcement.description(), "No description");
    }
}

#[test]
fn parses_upstream_tag() {
    let event = announcement_event(&[
        &["d", "my-fork"],
        &[
            "u",
            "30617:68d81165918100b7da43fc28f7d1fc12554466e1115886b9e7bb326f65ec4272:upstream|https://example.com/upstream.git",
            "wss://relay.example.com",
        ],
    ]);

    let announcement = Announcement::from_event(&event).expect("parses");
    let upstream = announcement.upstream.expect("parses the u tag");

    assert_eq!(
        upstream.addr,
        Some(RepoAddr::new(
            PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey"),
            "upstream"
        ))
    );
    assert_eq!(
        upstream.raw,
        "30617:68d81165918100b7da43fc28f7d1fc12554466e1115886b9e7bb326f65ec4272:upstream|https://example.com/upstream.git"
    );
    assert_eq!(
        upstream.display().to_string(),
        "30617:68d81165918100b7da43fc28f7d1fc12554466e1115886b9e7bb326f65ec4272:upstream"
    );
}

#[test]
fn is_fork_of_matches_the_u_tag_coordinate() {
    let base = RepoAddr::new(
        PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey"),
        "upstream",
    );
    let event = announcement_event(&[&["d", "my-fork"], &["u", &base.to_string()]]);
    let fork = Announcement::from_event(&event).expect("parses");

    assert!(fork.is_fork_of(&base, None));
}

#[test]
fn is_fork_of_matches_a_shared_euc() {
    let euc = "aa231c4c6a5777dc89b42207b499891a344add5c";
    let base_event = announcement_event(&[&["d", "upstream"], &["r", euc, "euc"]]);
    let base = Announcement::from_event(&base_event).expect("parses");
    let base_addr = base.addr();

    let fork_event = announcement_event(&[&["d", "mirror"], &["r", euc, "euc"]]);
    let fork = Announcement::from_event(&fork_event).expect("parses");
    assert!(fork.is_fork_of(&base_addr, base.euc.as_deref()));

    let other_event = announcement_event(&[
        &["d", "other"],
        &["r", "bb231c4c6a5777dc89b42207b499891a344add5c", "euc"],
    ]);
    let other = Announcement::from_event(&other_event).expect("parses");
    assert!(!other.is_fork_of(&base_addr, base.euc.as_deref()));

    assert!(!fork.is_fork_of(&base_addr, None));
}

#[test]
fn is_fork_of_matches_permanent_forks_with_a_diverged_euc() {
    let base = RepoAddr::new(
        PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey"),
        "upstream",
    );
    let base_euc = "aa231c4c6a5777dc89b42207b499891a344add5c";
    let event = announcement_event(&[
        &["d", "my-fork"],
        &["u", &base.to_string()],
        &["r", "cc231c4c6a5777dc89b42207b499891a344add5c", "euc"],
    ]);
    let fork = Announcement::from_event(&event).expect("parses");

    assert!(fork.is_fork_of(&base, Some(base_euc)));
}

#[test]
fn effective_maintainers_include_owner_for_primary_repos() {
    let event = announcement_event(&[&["d", "my-repo"], &["maintainers", MAINTAINER_HEX]]);

    let announcement = Announcement::from_event(&event).expect("parses");
    let maintainers = announcement.effective_maintainers();

    assert_eq!(maintainers.len(), 2);
    assert!(maintainers.contains(&announcement.owner));
    assert!(maintainers.contains(&PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey")));
}

#[test]
fn effective_maintainers_exclude_owner_for_subordinate_forks() {
    let event = announcement_event(&[
        &["d", "my-fork"],
        &["u", "30617:abc:upstream|https://example.com/upstream.git"],
        &["maintainers", MAINTAINER_HEX],
    ]);

    let announcement = Announcement::from_event(&event).expect("parses");
    let maintainers = announcement.effective_maintainers();

    assert!(!maintainers.contains(&announcement.owner));
    assert_eq!(
        maintainers,
        vec![PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey")]
    );
}

const OWNER_KEYS: [&str; 3] = [
    "0000000000000000000000000000000000000000000000000000000000000001",
    "0000000000000000000000000000000000000000000000000000000000000002",
    "0000000000000000000000000000000000000000000000000000000000000003",
];

fn owned_announcement_event(owner: &str, tags: &[&[&str]]) -> Event {
    let keys = Keys::new(SecretKey::from_hex(owner).expect("valid secret key"));
    EventBuilder::new(Kind::GitRepoAnnouncement)
        .tags(tags.iter().map(|tag| tag.to_vec()))
        .finalize(&keys)
        .expect("signed event")
}

fn owned_announcements(owner_ix: usize, tags: &[&[&str]]) -> Vec<Announcement> {
    vec![
        Announcement::from_event(&owned_announcement_event(OWNER_KEYS[owner_ix], tags))
            .expect("parses"),
    ]
}

#[test]
fn fork_candidates_orders_own_forks_first() {
    let euc = "aa231c4c6a5777dc89b42207b499891a344add5c";
    let clone = "https://grasp.example/npub1x/my-fork.git";

    let base_addr = RepoAddr::new(
        PublicKey::from_hex(OWNER_KEYS[0]).expect("pubkey"),
        "upstream",
    );
    let all = vec![
        owned_announcements(
            2,
            &[
                &["d", "other-project"],
                &["r", "bb231c4c6a5777dc89b42207b499891a344add5c", "euc"],
            ],
        )
        .pop()
        .unwrap(),
        owned_announcements(
            1,
            &[&["d", "my-fork"], &["r", euc, "euc"], &["clone", clone]],
        )
        .pop()
        .unwrap(),
        owned_announcements(
            2,
            &[
                &["d", "their-fork"],
                &["u", &base_addr.to_string()],
                &["clone", clone],
            ],
        )
        .pop()
        .unwrap(),
    ];

    let user = PublicKey::from_hex(OWNER_KEYS[1]).expect("pubkey");
    let forks = Announcement::forks_in(&all, &base_addr, Some(euc), Some(user));

    let ids: Vec<&str> = forks.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, vec!["my-fork", "their-fork"]);
}

#[test]
fn fork_candidates_excludes_base_unrelated_and_unfetchable() {
    let euc = "aa231c4c6a5777dc89b42207b499891a344add5c";
    let base_owner = PublicKey::from_hex(OWNER_KEYS[0]).expect("pubkey");
    let base_addr = RepoAddr::new(base_owner, "upstream");

    let mut all = vec![
        owned_announcements(0, &[&["d", "upstream"], &["r", euc, "euc"]])
            .pop()
            .unwrap(),
        owned_announcements(1, &[&["d", "no-clone-fork"], &["r", euc, "euc"]])
            .pop()
            .unwrap(),
        owned_announcements(
            2,
            &[
                &["d", "other"],
                &["r", "cc231c4c6a5777dc89b42207b499891a344add5c", "euc"],
            ],
        )
        .pop()
        .unwrap(),
        owned_announcements(
            2,
            &[
                &["d", "mirror"],
                &["r", euc, "euc"],
                &["clone", "https://grasp.example/x/mirror.git"],
            ],
        )
        .pop()
        .unwrap(),
    ];

    let forks = Announcement::forks_in(&all, &base_addr, Some(euc), Some(base_owner));
    assert_eq!(forks.len(), 1);
    assert_eq!(forks[0].id, "mirror");

    all.push(
        owned_announcements(
            2,
            &[
                &["d", "u-fork"],
                &["u", &base_addr.to_string()],
                &["clone", "https://grasp.example/x/u-fork.git"],
            ],
        )
        .pop()
        .unwrap(),
    );
    let forks = Announcement::forks_in(&all, &base_addr, None, Some(base_owner));
    let ids: Vec<&str> = forks.iter().map(|a| a.id.as_str()).collect();
    assert_eq!(ids, vec!["u-fork"]);
}

#[test]
fn can_push_and_push_authors_cover_owner_and_deduplicated_maintainers() {
    let owner = keys().public_key();
    let owner_hex = owner.to_hex();
    let maintainer = PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey");
    let outsider = PublicKey::from_hex(OWNER_KEYS[1]).expect("valid pubkey");

    let event = announcement_event(&[
        &["d", "my-repo"],
        &["maintainers", &owner_hex, MAINTAINER_HEX, MAINTAINER_HEX],
    ]);
    let announcement = Announcement::from_event(&event).expect("parses");

    assert!(announcement.can_push(&owner));
    assert!(announcement.can_push(&maintainer));
    assert!(!announcement.can_push(&outsider));
    assert_eq!(announcement.push_authors(), vec![owner, maintainer]);
}

#[test]
fn can_push_and_push_authors_include_owner_for_subordinate_forks() {
    let owner = keys().public_key();
    let maintainer = PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey");
    let outsider = PublicKey::from_hex(OWNER_KEYS[2]).expect("valid pubkey");

    let event = announcement_event(&[
        &["d", "my-fork"],
        &["u", "30617:abc:upstream|https://example.com/upstream.git"],
        &["maintainers", MAINTAINER_HEX],
    ]);
    let announcement = Announcement::from_event(&event).expect("parses");

    assert!(announcement.can_push(&owner));
    assert!(announcement.can_push(&maintainer));
    assert!(!announcement.can_push(&outsider));
    assert_eq!(announcement.push_authors(), vec![owner, maintainer]);
}

#[test]
fn parses_exact_private_tag_and_ignores_malformed_values() {
    let private_event = announcement_event(&[&["d", "secret"], &["private", "true"]]);
    assert!(
        Announcement::from_event(&private_event)
            .expect("parses")
            .private
    );

    let non_private_cases: [&[&[&str]]; 5] = [
        &[&["d", "repo"]],
        &[&["d", "repo"], &["private"]],
        &[&["d", "repo"], &["private", "false"]],
        &[&["d", "repo"], &["private", "1"]],
        &[&["d", "repo"], &["private", "true", "extra"]],
    ];

    for tags in non_private_cases {
        let event = announcement_event(tags);
        assert!(
            !Announcement::from_event(&event).expect("parses").private,
            "unexpected private flag for tags: {tags:?}"
        );
    }
}

#[test]
fn apply_recursive_privacy_propagates_through_maintainers_and_handles_cycles() {
    let key_a = Keys::new(SecretKey::from_hex(OWNER_KEYS[0]).expect("secret A")).public_key();
    let key_b = Keys::new(SecretKey::from_hex(OWNER_KEYS[1]).expect("secret B")).public_key();
    let key_c = Keys::new(SecretKey::from_hex(OWNER_KEYS[2]).expect("secret C")).public_key();
    let hex_a = key_a.to_hex();
    let hex_b = key_b.to_hex();
    let hex_c = key_c.to_hex();

    let mut chain = vec![
        owned_announcements(0, &[&["d", "shared"], &["maintainers", &hex_b]])
            .pop()
            .expect("A"),
        owned_announcements(1, &[&["d", "shared"], &["maintainers", &hex_c, &hex_a]])
            .pop()
            .expect("B"),
        owned_announcements(
            2,
            &[
                &["d", "shared"],
                &["maintainers", &hex_a],
                &["private", "true"],
            ],
        )
        .pop()
        .expect("C"),
        owned_announcements(0, &[&["d", "other"], &["maintainers", &hex_c]])
            .pop()
            .expect("other"),
    ];

    Announcement::apply_recursive_privacy(&mut chain);

    assert!(chain[0].private);
    assert!(chain[1].private);
    assert!(chain[2].private);
    assert!(!chain[3].private);

    let mut cycle = vec![
        owned_announcements(0, &[&["d", "cycle"], &["maintainers", &hex_b]])
            .pop()
            .expect("cycle A"),
        owned_announcements(1, &[&["d", "cycle"], &["maintainers", &hex_a]])
            .pop()
            .expect("cycle B"),
    ];
    Announcement::apply_recursive_privacy(&mut cycle);
    assert!(!cycle[0].private);
    assert!(!cycle[1].private);
}

#[test]
fn announcement_options_round_trip_web_hashtags_and_naddr_upstream() {
    let upstream_owner = PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey");
    let upstream_addr = RepoAddr::new(upstream_owner, "upstream");
    let relay = RelayUrl::parse("wss://relay.example.com").expect("valid relay");
    let naddr = Nip19Coordinate::new(upstream_addr.clone().into(), [relay.clone()])
        .to_bech32()
        .expect("valid naddr");

    let web_one = Url::parse("https://example.com").expect("valid url");
    let web_two = Url::parse("https://docs.example.com").expect("valid url");

    let options = AnnouncementOptions {
        web: vec![web_one.clone(), web_two.clone(), web_one.clone()],
        hashtags: vec![
            " #rust ".to_owned(),
            "##Nostr".to_owned(),
            "rust".to_owned(),
            "  #  ".to_owned(),
            String::new(),
        ],
        upstream: Some(naddr),
        maintainers: Vec::new(),
    };

    let builder = GitRepositoryAnnouncement {
        id: "my-fork".to_owned(),
        name: Some("My Fork".to_owned()),
        description: None,
        web: options.normalized_web(),
        clone: Vec::new(),
        relays: Vec::new(),
        euc: None,
        maintainers: options.normalized_maintainers(),
    }
    .into_event_builder();

    let event = options
        .apply_tags(builder)
        .finalize(&keys())
        .expect("signed event");

    let upstream_tag: Vec<&str> = event
        .tags
        .iter()
        .find(|tag| tag.kind() == "u")
        .expect("u tag emitted")
        .iter()
        .collect();
    assert_eq!(
        upstream_tag,
        vec!["u", &upstream_addr.to_string(), relay.as_str()]
    );

    assert!(
        !event.tags.iter().any(|tag| tag.kind() == "maintainers"),
        "empty maintainers should omit the maintainers tag"
    );

    let announcement = Announcement::from_event(&event).expect("parses");
    assert_eq!(announcement.web, vec![web_one, web_two]);
    assert_eq!(announcement.hashtags, vec!["rust", "Nostr"]);
    let upstream = announcement.upstream.expect("upstream parsed");
    assert_eq!(upstream.addr, Some(upstream_addr));
}

#[test]
fn announcement_options_round_trip_maintainers() {
    let maintainer_one = PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey");
    let maintainer_two = Keys::generate().public_key();
    let owner = keys().public_key();

    let options = AnnouncementOptions {
        maintainers: vec![maintainer_one, maintainer_two, maintainer_one],
        ..Default::default()
    };

    let builder = GitRepositoryAnnouncement {
        id: "team-repo".to_owned(),
        name: Some("Team Repo".to_owned()),
        description: None,
        web: options.normalized_web(),
        clone: Vec::new(),
        relays: Vec::new(),
        euc: None,
        maintainers: options.normalized_maintainers(),
    }
    .into_event_builder();

    let event = options
        .apply_tags(builder)
        .finalize(&keys())
        .expect("signed event");

    let maintainer_tags: Vec<Vec<&str>> = event
        .tags
        .iter()
        .filter(|tag| tag.kind() == "maintainers")
        .map(|tag| tag.iter().collect())
        .collect();
    let one_hex = maintainer_one.to_hex();
    let two_hex = maintainer_two.to_hex();
    assert_eq!(
        maintainer_tags,
        vec![vec!["maintainers", one_hex.as_str(), two_hex.as_str()]]
    );

    let announcement = Announcement::from_event(&event).expect("parses");
    assert_eq!(
        announcement.maintainers,
        vec![maintainer_one, maintainer_two]
    );
    assert!(announcement.can_push(&owner));
    assert!(announcement.can_push(&maintainer_one));
    assert!(announcement.can_push(&maintainer_two));
    assert_eq!(
        announcement.push_authors(),
        vec![owner, maintainer_one, maintainer_two]
    );
    assert_eq!(
        announcement.effective_maintainers(),
        vec![maintainer_one, maintainer_two, owner]
    );

    let owner_options = AnnouncementOptions {
        maintainers: vec![owner, maintainer_one],
        ..Default::default()
    };
    let owner_event = GitRepositoryAnnouncement {
        id: "team-repo".to_owned(),
        name: None,
        description: None,
        web: Vec::new(),
        clone: Vec::new(),
        relays: Vec::new(),
        euc: None,
        maintainers: owner_options.normalized_maintainers(),
    }
    .into_event_builder()
    .finalize(&keys())
    .expect("signed event");

    let owner_announcement = Announcement::from_event(&owner_event).expect("parses");
    assert_eq!(owner_announcement.maintainers, vec![owner, maintainer_one]);
    assert_eq!(
        owner_announcement.push_authors(),
        vec![owner, maintainer_one]
    );
    assert_eq!(
        owner_announcement.effective_maintainers(),
        vec![owner, maintainer_one]
    );
}

#[test]
fn announcement_options_upstream_handles_nostr_uri_coordinate_pipe_and_url() {
    let upstream_owner = PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey");
    let upstream_addr = RepoAddr::new(upstream_owner, "upstream");
    let relay = RelayUrl::parse("wss://relay.example.com").expect("valid relay");
    let naddr = Nip19Coordinate::new(upstream_addr.clone().into(), [relay.clone()])
        .to_bech32()
        .expect("valid naddr");

    let cases = [
        (
            format!("nostr:{naddr}"),
            vec!["u".to_owned(), upstream_addr.to_string(), relay.to_string()],
            Some(upstream_addr.clone()),
        ),
        (
            upstream_addr.to_string(),
            vec!["u".to_owned(), upstream_addr.to_string()],
            Some(upstream_addr.clone()),
        ),
        (
            format!("{upstream_addr}|https://example.com/upstream.git"),
            vec![
                "u".to_owned(),
                format!("{upstream_addr}|https://example.com/upstream.git"),
            ],
            Some(upstream_addr.clone()),
        ),
        (
            "https://example.com/upstream.git".to_owned(),
            vec![
                "u".to_owned(),
                "https://example.com/upstream.git".to_owned(),
            ],
            None,
        ),
    ];

    for (input, expected_tag, expected_addr) in cases {
        let options = AnnouncementOptions {
            upstream: Some(input),
            ..Default::default()
        };
        let builder = GitRepositoryAnnouncement {
            id: "my-fork".to_owned(),
            name: None,
            description: None,
            web: Vec::new(),
            clone: Vec::new(),
            relays: Vec::new(),
            euc: None,
            maintainers: Vec::new(),
        }
        .into_event_builder();

        let event = options
            .apply_tags(builder)
            .finalize(&keys())
            .expect("signed event");

        let tag_values: Vec<String> = event
            .tags
            .iter()
            .find(|tag| tag.kind() == "u")
            .expect("u tag emitted")
            .iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(tag_values, expected_tag);

        let announcement = Announcement::from_event(&event).expect("parses");
        let upstream = announcement.upstream.expect("upstream parsed");
        assert_eq!(upstream.addr, expected_addr);
    }

    assert_eq!(Upstream::to_tag_values("   "), None);

    let non_repo_naddr = Nip19Coordinate::new(
        Coordinate::new(Kind::LongFormTextNote, upstream_owner).identifier("article"),
        Vec::<RelayUrl>::new(),
    )
    .to_bech32()
    .expect("valid naddr");
    assert_eq!(
        Upstream::to_tag_values(&non_repo_naddr),
        Some(vec!["u".to_owned(), non_repo_naddr])
    );
}

#[test]
fn parse_web_urls_parses_deduplicates_and_rejects_invalid() {
    let parsed = AnnouncementOptions::parse_web_urls(
        "https://example.com, https://docs.example.com\nhttps://example.com  ",
    )
    .expect("valid urls");
    assert_eq!(
        parsed,
        vec![
            Url::parse("https://example.com").expect("valid url"),
            Url::parse("https://docs.example.com").expect("valid url"),
        ]
    );

    assert_eq!(
        AnnouncementOptions::parse_web_urls("  , \n ").expect("empty ok"),
        Vec::<Url>::new()
    );

    let error = AnnouncementOptions::parse_web_urls("https://example.com, not-a-url")
        .expect_err("malformed url rejected");
    assert!(
        error.contains("not-a-url"),
        "expected error to name invalid URL, got: {error}"
    );
}

#[test]
fn parse_hashtags_splits_strips_and_deduplicates() {
    assert_eq!(
        AnnouncementOptions::parse_hashtags("#rust, nostr  ##rust, #, , #Git"),
        vec!["rust", "nostr", "Git"]
    );
}

#[test]
fn parse_maintainers_parses_formats_deduplicates_and_rejects_invalid() {
    let key_one = PublicKey::from_hex(MAINTAINER_HEX).expect("valid pubkey");
    let key_two = Keys::generate().public_key();
    let key_three = Keys::generate().public_key();

    let npub_one = key_one.to_bech32().expect("valid npub");
    let nprofile_two = Nip19Profile::new(
        key_two,
        [RelayUrl::parse("wss://relay.example.com").expect("valid relay")],
    )
    .to_bech32()
    .expect("valid nprofile");
    let nostr_npub_one = format!("nostr:{npub_one}");
    let nostr_nprofile_two = format!("nostr:{nprofile_two}");
    let hex_three = key_three.to_hex();

    let input =
        format!("{npub_one}, {nprofile_two}\n{nostr_npub_one} {hex_three}, {nostr_nprofile_two}  ");
    let parsed = AnnouncementOptions::parse_maintainers(&input).expect("valid maintainers");
    assert_eq!(parsed, vec![key_one, key_two, key_three]);

    assert_eq!(
        AnnouncementOptions::parse_maintainers("  , \n ").expect("empty ok"),
        Vec::<PublicKey>::new()
    );

    let invalid = AnnouncementOptions::parse_maintainers(&format!("{npub_one}, not-a-key"))
        .expect_err("malformed key rejected");
    assert!(
        invalid.contains("not-a-key"),
        "expected error to name invalid key, got: {invalid}"
    );

    let nsec = keys().secret_key().to_bech32().expect("valid nsec");
    let secret_rejected =
        AnnouncementOptions::parse_maintainers(&nsec).expect_err("secret key rejected");
    assert!(
        secret_rejected.contains(&nsec),
        "expected error to name nsec, got: {secret_rejected}"
    );
}
