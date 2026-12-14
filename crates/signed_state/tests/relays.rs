use std::collections::HashSet;
use std::sync::Arc;

use nostr::event::IntoEventBuilder;
use nostr_memory::MemoryDatabase;
use nostr_sdk::local_relay::LocalRelay;
use nostr_sdk::prelude::*;
use signed_core::Filters;
use signed_nostr::UniversalSigner;
use signed_state::{
    Backend, RelayCapabilities, normalize_relay_list, user_grasp_list_event, user_relay_list,
};

async fn start_local_relay() -> (LocalRelay, RelayUrl, Arc<MemoryDatabase>) {
    let db = Arc::new(MemoryDatabase::unbounded());
    let relay = LocalRelay::builder().database(Arc::clone(&db)).build();
    relay.run().await.expect("start local relay");
    let url = relay.url().await;
    (relay, url, db)
}

fn memory_client() -> Client {
    ClientBuilder::default()
        .database(MemoryDatabase::unbounded())
        .build()
}

#[tokio::test]
async fn normalize_and_user_relay_list_apply_nip01_tiebreak() {
    let keys = Keys::generate();
    let user = keys.public_key();
    let client = memory_client();

    let r1 = RelayUrl::parse("wss://one.example").expect("valid url");
    let r2 = RelayUrl::parse("wss://two.example").expect("valid url");
    let r3 = RelayUrl::parse("wss://three.example").expect("valid url");

    let normalized = normalize_relay_list([
        (r1.clone(), Some(RelayMetadata::Read)),
        (r2.clone(), Some(RelayMetadata::Write)),
        (r1.clone(), Some(RelayMetadata::Write)),
        (r3.clone(), None),
        (r3.clone(), Some(RelayMetadata::Read)),
    ]);
    assert_eq!(
        normalized,
        vec![
            (r1.clone(), None),
            (r2.clone(), Some(RelayMetadata::Write)),
            (r3.clone(), None),
        ]
    );

    // Two kind 10002 events at the exact same timestamp; NIP-01 tiebreak picks the lower event id.
    let ts = Timestamp::from_secs(1_700_000_100);
    let event_a = RelayList::new(vec![(r1.clone(), Some(RelayMetadata::Read))])
        .into_event_builder()
        .custom_created_at(ts)
        .finalize(&keys)
        .expect("sign relay list a");
    let event_b = RelayList::new(vec![(r2.clone(), Some(RelayMetadata::Write))])
        .into_event_builder()
        .custom_created_at(ts)
        .finalize(&keys)
        .expect("sign relay list b");

    let expected_relays = if event_a.id < event_b.id {
        vec![(r1.clone(), Some(RelayMetadata::Read))]
    } else {
        vec![(r2.clone(), Some(RelayMetadata::Write))]
    };

    client
        .database()
        .save_event(&event_a)
        .await
        .expect("save event a");
    client
        .database()
        .save_event(&event_b)
        .await
        .expect("save event b");

    let (loaded_ts, loaded_relays) = user_relay_list(&client, user)
        .await
        .expect("query relay list")
        .expect("relay list present");
    assert_eq!(loaded_ts, ts);
    assert_eq!(loaded_relays, expected_relays);
}

#[tokio::test]
async fn publish_relay_list_roundtrips_bumps_timestamp_and_isolates_private_relays() {
    let keys = Keys::generate();
    let user = keys.public_key();
    let signer = UniversalSigner::new(keys);

    let (_bootstrap_relay, bootstrap_url, bootstrap_db) = start_local_relay().await;
    let (_lookup_relay, lookup_url, lookup_db) = start_local_relay().await;
    let (_outbox_relay, outbox_url, outbox_db) = start_local_relay().await;
    let (_inbox_relay, inbox_url, inbox_db) = start_local_relay().await;
    let (_private_relay, private_url, private_db) = start_local_relay().await;

    let client = memory_client();
    client
        .add_relay(&private_url)
        .and_connect()
        .await
        .expect("connect private relay");

    let excluded_private: HashSet<RelayUrl> = [private_url.clone()].into_iter().collect();
    let first_list = vec![
        (outbox_url.clone(), Some(RelayMetadata::Write)),
        (inbox_url.clone(), Some(RelayMetadata::Read)),
    ];

    let first_event = Backend::publish_relay_list(
        &client,
        &signer,
        user,
        &first_list,
        &excluded_private,
        std::slice::from_ref(&bootstrap_url),
        std::slice::from_ref(&lookup_url),
    )
    .await
    .expect("publish first relay list");

    let second_list = vec![(outbox_url.clone(), None)];
    let second_event = Backend::publish_relay_list(
        &client,
        &signer,
        user,
        &second_list,
        &excluded_private,
        std::slice::from_ref(&bootstrap_url),
        std::slice::from_ref(&lookup_url),
    )
    .await
    .expect("publish second relay list");

    assert!(second_event.created_at > first_event.created_at);

    let (stored_ts, stored_list) = user_relay_list(&client, user)
        .await
        .expect("read local relay list")
        .expect("relay list stored");
    assert_eq!(stored_ts, second_event.created_at);
    assert_eq!(stored_list, second_list);

    // Published to bootstrap and outbox, never to DISCOVERY-only lookup or excluded private relay.
    let filter = Filters::relay_list(user);
    assert_eq!(
        bootstrap_db
            .query(filter.clone())
            .await
            .expect("query bootstrap")
            .first()
            .map(|event| event.id),
        Some(second_event.id)
    );
    assert_eq!(
        outbox_db
            .query(filter.clone())
            .await
            .expect("query outbox")
            .first()
            .map(|event| event.id),
        Some(second_event.id)
    );
    assert!(
        lookup_db
            .query(filter.clone())
            .await
            .expect("query lookup")
            .is_empty()
    );
    assert!(
        inbox_db
            .query(filter.clone())
            .await
            .expect("query inbox")
            .is_empty()
    );
    assert!(
        private_db
            .query(filter)
            .await
            .expect("query private")
            .is_empty()
    );
}

#[tokio::test]
async fn publish_grasp_servers_roundtrips_bumps_timestamp_dedups_and_isolates_private_relays() {
    let keys = Keys::generate();
    let user = keys.public_key();
    let signer = UniversalSigner::new(keys);

    let (_bootstrap_relay, bootstrap_url, bootstrap_db) = start_local_relay().await;
    let (_lookup_relay, lookup_url, _lookup_db) = start_local_relay().await;
    let (_private_relay, private_url, private_db) = start_local_relay().await;

    let grasp_one = RelayUrl::parse("wss://grasp-one.example").expect("valid url");
    let grasp_two = RelayUrl::parse("wss://grasp-two.example").expect("valid url");

    let client = memory_client();
    client
        .add_relay(&private_url)
        .and_connect()
        .await
        .expect("connect private relay");

    let excluded_private: HashSet<RelayUrl> = [private_url.clone()].into_iter().collect();

    let first_event = Backend::publish_grasp_servers(
        &client,
        &signer,
        user,
        std::slice::from_ref(&grasp_one),
        &excluded_private,
        std::slice::from_ref(&bootstrap_url),
        std::slice::from_ref(&lookup_url),
    )
    .await
    .expect("publish first grasp list");

    let second_event = Backend::publish_grasp_servers(
        &client,
        &signer,
        user,
        &[grasp_one.clone(), grasp_two.clone(), grasp_one.clone()],
        &excluded_private,
        std::slice::from_ref(&bootstrap_url),
        std::slice::from_ref(&lookup_url),
    )
    .await
    .expect("publish second grasp list");

    assert!(second_event.created_at > first_event.created_at);

    let (stored_ts, stored_servers) = user_grasp_list_event(&client, user)
        .await
        .expect("read grasp list")
        .expect("grasp list stored");
    assert_eq!(stored_ts, second_event.created_at);
    assert_eq!(stored_servers, vec![grasp_one, grasp_two]);

    let filter = Filters::grasp_list(user);
    assert_eq!(
        bootstrap_db
            .query(filter.clone())
            .await
            .expect("query bootstrap")
            .first()
            .map(|event| event.id),
        Some(second_event.id)
    );
    assert!(
        private_db
            .query(filter)
            .await
            .expect("query private")
            .is_empty()
    );
}

#[tokio::test]
async fn reconcile_pool_capabilities_handles_shared_roles_downgrades_and_removals() {
    let (_lookup_relay, lookup_url, _) = start_local_relay().await;
    let (_bootstrap_relay, bootstrap_url, _) = start_local_relay().await;
    let (_nip65_relay, nip65_url, _) = start_local_relay().await;

    let client = memory_client();

    // 1. Lookup only -> DISCOVERY; bootstrap + lookup shared -> READ | WRITE | DISCOVERY; nip65 Both -> READ | WRITE.
    let initial_bootstrap = vec![bootstrap_url.clone()];
    let initial_lookup = vec![lookup_url.clone(), bootstrap_url.clone()];
    let initial_nip65 = vec![(nip65_url.clone(), None)];

    let plan = vec![
        (
            lookup_url.clone(),
            Backend::desired_relay_capabilities(
                &lookup_url,
                &initial_bootstrap,
                &initial_lookup,
                &initial_nip65,
                &[],
                &[],
            ),
        ),
        (
            bootstrap_url.clone(),
            Backend::desired_relay_capabilities(
                &bootstrap_url,
                &initial_bootstrap,
                &initial_lookup,
                &initial_nip65,
                &[],
                &[],
            ),
        ),
        (
            nip65_url.clone(),
            Backend::desired_relay_capabilities(
                &nip65_url,
                &initial_bootstrap,
                &initial_lookup,
                &initial_nip65,
                &[],
                &[],
            ),
        ),
    ];
    Backend::reconcile_pool_capabilities(&client, &plan).await;

    let lookup_caps = client
        .relay(&lookup_url)
        .await
        .expect("lookup relay")
        .expect("lookup present")
        .capabilities()
        .load();
    assert_eq!(lookup_caps, RelayCapabilities::DISCOVERY);

    let shared_caps = client
        .relay(&bootstrap_url)
        .await
        .expect("bootstrap relay")
        .expect("bootstrap present")
        .capabilities()
        .load();
    assert_eq!(
        shared_caps,
        RelayCapabilities::READ | RelayCapabilities::WRITE | RelayCapabilities::DISCOVERY
    );

    let nip65_caps = client
        .relay(&nip65_url)
        .await
        .expect("nip65 relay")
        .expect("nip65 present")
        .capabilities()
        .load();
    assert_eq!(
        nip65_caps,
        RelayCapabilities::READ | RelayCapabilities::WRITE
    );

    // 2. Strip DISCOVERY from shared bootstrap relay (keeps READ | WRITE), downgrade nip65 Both -> Inbox (READ only), remove lookup.
    let updated_lookup: Vec<RelayUrl> = Vec::new();
    let updated_nip65 = vec![(nip65_url.clone(), Some(RelayMetadata::Read))];
    let update_plan = vec![
        (
            lookup_url.clone(),
            Backend::desired_relay_capabilities(
                &lookup_url,
                &initial_bootstrap,
                &updated_lookup,
                &updated_nip65,
                &[],
                &[],
            ),
        ),
        (
            bootstrap_url.clone(),
            Backend::desired_relay_capabilities(
                &bootstrap_url,
                &initial_bootstrap,
                &updated_lookup,
                &updated_nip65,
                &[],
                &[],
            ),
        ),
        (
            nip65_url.clone(),
            Backend::desired_relay_capabilities(
                &nip65_url,
                &initial_bootstrap,
                &updated_lookup,
                &updated_nip65,
                &[],
                &[],
            ),
        ),
    ];
    Backend::reconcile_pool_capabilities(&client, &update_plan).await;

    assert!(
        client
            .relay(&lookup_url)
            .await
            .expect("lookup relay")
            .is_none()
    );
    assert_eq!(
        client
            .relay(&bootstrap_url)
            .await
            .expect("bootstrap relay")
            .expect("bootstrap remains connected")
            .capabilities()
            .load(),
        RelayCapabilities::READ | RelayCapabilities::WRITE
    );
    assert_eq!(
        client
            .relay(&nip65_url)
            .await
            .expect("nip65 relay")
            .expect("nip65 remains")
            .capabilities()
            .load(),
        RelayCapabilities::READ
    );
}
