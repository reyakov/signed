use futures::executor::block_on;
use nostr::prelude::*;
use signed_core::{
    KIND_PRIVATE_GIT_RELAY_LIST, PrivateGitRelayList, PrivateRelayListError,
    canonical_repository_url, git_http_authorization, nip11_supports_grasp08,
};

fn test_keys(seed_byte: u8) -> Keys {
    let mut bytes = [0u8; 32];
    bytes[31] = seed_byte;
    Keys::new(SecretKey::from_slice(&bytes).expect("valid secret key"))
}

#[test]
fn private_git_relay_list_roundtrips_and_deduplicates() {
    block_on(async {
        let keys = test_keys(1);
        let relay_a = RelayUrl::parse("wss://priv-a.example").expect("relay A");
        let relay_b = RelayUrl::parse("wss://priv-b.example").expect("relay B");
        let list =
            PrivateGitRelayList::new(vec![relay_a.clone(), relay_b.clone(), relay_a.clone()]);

        assert_eq!(list.relays, vec![relay_a.clone(), relay_b.clone()]);

        let future_previous = Timestamp::from_secs(Timestamp::now().as_secs() + 120);
        let event = list
            .to_event(&keys, Some(future_previous))
            .await
            .expect("builds kind 10318 event");

        assert_eq!(event.kind, KIND_PRIVATE_GIT_RELAY_LIST);
        assert!(event.tags.is_empty());
        assert!(event.created_at > future_previous);

        let decoded = PrivateGitRelayList::from_event(&event, &keys)
            .await
            .expect("decrypts kind 10318 event");

        assert_eq!(decoded.relays, vec![relay_a, relay_b]);
        assert_eq!(decoded.created_at, event.created_at);
    });
}

#[test]
fn private_git_relay_list_rejects_public_tags_and_wrong_author() {
    block_on(async {
        let keys = test_keys(1);
        let other_keys = test_keys(2);

        let public_tag_event = EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST)
            .tag(["g", "wss://priv.example"])
            .finalize(&keys)
            .expect("signed event");
        let public_tag_error = PrivateGitRelayList::from_event(&public_tag_event, &keys)
            .await
            .expect_err("must reject public tags");
        assert!(matches!(
            public_tag_error,
            PrivateRelayListError::Invalid(_)
        ));

        let other_list =
            PrivateGitRelayList::new(vec![RelayUrl::parse("wss://priv.example").expect("relay")]);
        let other_event = other_list
            .to_event(&other_keys, None)
            .await
            .expect("other signed event");
        let wrong_author_error = PrivateGitRelayList::from_event(&other_event, &keys)
            .await
            .expect_err("must reject wrong author");
        assert!(matches!(
            wrong_author_error,
            PrivateRelayListError::Invalid(_)
        ));

        let empty_event = EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST)
            .content("")
            .finalize(&keys)
            .expect("empty signed event");
        let empty_decoded = PrivateGitRelayList::from_event(&empty_event, &keys)
            .await
            .expect("empty content decodes to empty list");
        assert!(empty_decoded.relays.is_empty());
    });
}

#[test]
fn canonical_repository_url_normalizes_and_filters_schemes() {
    assert_eq!(
        canonical_repository_url("https://user:pass@priv.example/npub1abc/repo.git/?foo=bar#baz")
            .as_ref()
            .map(Url::as_str),
        Some("https://priv.example/npub1abc/repo.git")
    );
    assert_eq!(
        canonical_repository_url("grasp://priv.example/npub1abc/repo.git///")
            .as_ref()
            .map(Url::as_str),
        Some("https://priv.example/npub1abc/repo.git")
    );
    assert_eq!(
        canonical_repository_url("http://127.0.0.1:8080/npub1abc/repo.git")
            .as_ref()
            .map(Url::as_str),
        Some("http://127.0.0.1:8080/npub1abc/repo.git")
    );
    assert!(canonical_repository_url("ssh://git@example.com/repo.git").is_none());
    assert!(canonical_repository_url("file:///tmp/repo.git").is_none());
}

#[test]
fn git_http_authorization_signs_verified_get_nip98_event_without_payload() {
    block_on(async {
        let keys = test_keys(3);
        let raw_url = "https://user:pass@priv.example/npub1abc/repo.git/?foo=bar#baz";
        let header = git_http_authorization(raw_url, &keys)
            .await
            .expect("signs header")
            .expect("HTTP URL produces header");

        let canonical =
            Url::parse("https://priv.example/npub1abc/repo.git").expect("canonical URL");
        let signer_pubkey = nostr::nips::nip98::verify_auth_header(
            &header,
            &canonical,
            nostr::nips::nip98::HttpMethod::GET,
            Timestamp::now(),
            None,
        )
        .expect("verifies NIP-98 header");
        assert_eq!(signer_pubkey, keys.public_key());

        let encoded = header
            .strip_prefix("Nostr ")
            .expect("Nostr authorization prefix");
        let raw_bytes = decode_base64(encoded);
        let event = Event::from_json(&raw_bytes).expect("valid Nostr event JSON");
        assert_eq!(event.kind, Kind::HttpAuth);
        assert!(event.tags.iter().all(|tag| tag.kind() != "payload"));
        assert!(event.tags.iter().any(|tag| tag.len() == 2
            && tag.kind() == "u"
            && tag.content() == Some(canonical.as_str())));
        assert!(
            event.tags.iter().any(|tag| tag.len() == 2
                && tag.kind() == "method"
                && tag.content() == Some("GET"))
        );

        assert!(
            git_http_authorization("ssh://git@example.com/repo.git", &keys)
                .await
                .expect("non-HTTP succeeds with None")
                .is_none()
        );
    });
}

#[test]
fn nip11_supports_grasp08_matches_case_insensitively() {
    assert!(nip11_supports_grasp08(
        r#"{"name":"priv","supported_grasps":["GRASP-01","GRASP-08"]}"#
    ));
    assert!(nip11_supports_grasp08(
        r#"{"supported_grasps":["grasp-08"]}"#
    ));
    assert!(!nip11_supports_grasp08(
        r#"{"supported_grasps":["GRASP-01","GRASP-05"]}"#
    ));
    assert!(!nip11_supports_grasp08(r#"{"name":"plain relay"}"#));
    assert!(!nip11_supports_grasp08("not json"));
}

fn decode_base64(encoded: &str) -> Vec<u8> {
    let mut output = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;

    for byte in encoded.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((buffer >> bits) as u8);
        }
    }

    output
}
