use std::collections::HashSet;
use std::net::TcpListener;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nostr::event::IntoEventBuilder;
use nostr_memory::MemoryDatabase;
use nostr_sdk::authenticator::SignerAuthenticator;
use nostr_sdk::local_relay::{LocalRelay, PolicyContext, WritePolicy, WritePolicyResult};
use nostr_sdk::prelude::*;
use signed_core::RepoAddr;
use signed_nostr::UniversalSigner;
use signed_state::{
    AnnouncementFreshnessStatus, AnnouncementRelayResult, AnnouncementRelayStatus,
    AnnouncementSyncOutcome, Backend,
};

#[derive(Debug)]
struct CountingWritePolicy {
    writes: Arc<AtomicUsize>,
}

impl WritePolicy for CountingWritePolicy {
    fn admit_event<'a>(
        &'a self,
        _event: &'a Event,
        _context: PolicyContext<'a>,
    ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
        let writes = Arc::clone(&self.writes);
        Box::pin(async move {
            writes.fetch_add(1, Ordering::SeqCst);
            WritePolicyResult::Accept
        })
    }
}

async fn start_public_relay() -> (LocalRelay, RelayUrl) {
    let relay = LocalRelay::builder()
        .database(MemoryDatabase::unbounded())
        .build();
    relay.run().await.expect("start public local relay");
    let url = relay.url().await;
    (relay, url)
}

async fn start_counting_relay() -> (LocalRelay, RelayUrl, Arc<AtomicUsize>) {
    let writes = Arc::new(AtomicUsize::new(0));
    let relay = LocalRelay::builder()
        .database(MemoryDatabase::unbounded())
        .write_policy(CountingWritePolicy {
            writes: Arc::clone(&writes),
        })
        .build();
    relay.run().await.expect("start counting local relay");
    let url = relay.url().await;
    (relay, url, writes)
}

fn unused_relay_url() -> RelayUrl {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    RelayUrl::parse(&format!("ws://127.0.0.1:{port}")).expect("valid relay url")
}

async fn sign_announcement(
    signer: &UniversalSigner,
    repo_id: &str,
    name: &str,
    relays: &[RelayUrl],
    created_at: Timestamp,
) -> Event {
    let mut builder = EventBuilder::new(Kind::GitRepoAnnouncement)
        .custom_created_at(created_at)
        .tag(["d", repo_id])
        .tag(["name", name]);
    if !relays.is_empty() {
        let mut tag = vec!["relays".to_owned()];
        tag.extend(relays.iter().map(|url| url.as_str().to_owned()));
        builder = builder.tag(tag);
    }
    builder
        .finalize_async(signer)
        .await
        .expect("sign announcement")
}

async fn fetch_relay_events(url: &RelayUrl, filter: Filter) -> Vec<Event> {
    let client = ClientBuilder::default()
        .database(MemoryDatabase::unbounded())
        .build();
    client
        .add_relay(url)
        .and_connect()
        .await
        .expect("connect observer client");
    let relay = client
        .relay(url)
        .await
        .expect("relay lookup")
        .expect("relay present");
    let mut stream = relay
        .stream_events(filter)
        .timeout(Duration::from_secs(5))
        .await
        .expect("stream relay events");
    let mut events = Vec::new();
    while let Some(item) = stream.next().await {
        events.push(item.expect("stream item"));
    }
    events
}

fn client_with_signer(signer: UniversalSigner) -> Client {
    ClientBuilder::default()
        .database(MemoryDatabase::unbounded())
        .authenticator(SignerAuthenticator::new(signer))
        .build()
}

#[tokio::test]
async fn republishes_latest_announcement_to_missing_and_stale_relays() {
    let (relay_a, url_a) = start_public_relay().await;
    let (relay_b, url_b) = start_public_relay().await;
    let (relay_c, url_c) = start_public_relay().await;

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let viewer_signer = UniversalSigner::new(Keys::generate());

    let relays = vec![url_a.clone(), url_b.clone(), url_c.clone()];
    let v1 = sign_announcement(
        &owner_signer,
        "demo",
        "Demo v1",
        &relays,
        Timestamp::from(100),
    )
    .await;
    let v2 = sign_announcement(
        &owner_signer,
        "demo",
        "Demo v2",
        &relays,
        Timestamp::from(200),
    )
    .await;

    relay_a.add_event(v2.clone()).await.expect("seed relay a");
    relay_b.add_event(v1).await.expect("seed relay b");

    let addr = RepoAddr::new(owner_keys.public_key(), "demo");
    let client = client_with_signer(viewer_signer);

    let outcome = Backend::reconcile_announcement_with_sources(
        &client,
        &addr,
        &relays,
        &[],
        false,
        &HashSet::new(),
    )
    .await
    .expect("reconcile announcement");

    assert_eq!(outcome.announcement.event_id, v2.id);
    assert_eq!(outcome.up_to_date_count(), 1);
    assert_eq!(outcome.republished_count(), 2);
    assert_eq!(outcome.failed_count(), 0);
    assert_eq!(outcome.relays[0].status, AnnouncementRelayStatus::UpToDate);
    assert_eq!(
        outcome.relays[1].status,
        AnnouncementRelayStatus::Republished
    );
    assert_eq!(
        outcome.relays[2].status,
        AnnouncementRelayStatus::Republished
    );

    let events_b = fetch_relay_events(&url_b, addr.announcement_filter()).await;
    assert_eq!(events_b.len(), 1);
    assert_eq!(events_b[0].id, v2.id);

    let events_c = fetch_relay_events(&url_c, addr.announcement_filter()).await;
    assert_eq!(events_c.len(), 1);
    assert_eq!(events_c[0].id, v2.id);

    drop((relay_a, relay_b, relay_c));
}

#[tokio::test]
async fn discovers_newer_announcement_from_outbox_without_republishing_to_outbox() {
    let (relay_a, url_a) = start_public_relay().await;
    let (relay_b, url_b) = start_public_relay().await;

    let outbox_writes = Arc::new(AtomicUsize::new(0));
    let outbox_relay = LocalRelay::builder()
        .database(MemoryDatabase::unbounded())
        .write_policy(CountingWritePolicy {
            writes: Arc::clone(&outbox_writes),
        })
        .build();
    outbox_relay.run().await.expect("start outbox relay");
    let outbox_url = outbox_relay.url().await;

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let viewer_signer = UniversalSigner::new(Keys::generate());

    let v1 = sign_announcement(
        &owner_signer,
        "outbox-demo",
        "Demo v1",
        std::slice::from_ref(&url_a),
        Timestamp::from(100),
    )
    .await;
    let v2 = sign_announcement(
        &owner_signer,
        "outbox-demo",
        "Demo v2",
        &[url_a.clone(), url_b.clone()],
        Timestamp::from(200),
    )
    .await;

    relay_a.add_event(v1).await.expect("seed relay a");
    outbox_relay
        .add_event(v2.clone())
        .await
        .expect("seed outbox");

    let writes_before = outbox_writes.load(Ordering::SeqCst);
    let addr = RepoAddr::new(owner_keys.public_key(), "outbox-demo");
    let client = client_with_signer(viewer_signer);

    let outcome = Backend::reconcile_announcement_with_sources(
        &client,
        &addr,
        std::slice::from_ref(&url_a),
        std::slice::from_ref(&outbox_url),
        false,
        &HashSet::new(),
    )
    .await
    .expect("reconcile announcement");

    assert_eq!(outcome.announcement.event_id, v2.id);
    assert_eq!(outcome.relays.len(), 2);
    assert_eq!(outcome.relays[0].relay, url_a);
    assert_eq!(
        outcome.relays[0].status,
        AnnouncementRelayStatus::Republished
    );
    assert_eq!(outcome.relays[1].relay, url_b);
    assert_eq!(
        outcome.relays[1].status,
        AnnouncementRelayStatus::Republished
    );
    assert_eq!(
        outbox_writes.load(Ordering::SeqCst),
        writes_before,
        "outbox relay must not receive republished events"
    );
    assert!(
        client
            .relay(&outbox_url)
            .await
            .expect("query client pool")
            .is_none(),
        "ephemeral discovery relay should be removed from the pool after reconciliation"
    );

    let events_a = fetch_relay_events(&url_a, addr.announcement_filter()).await;
    assert_eq!(events_a.len(), 1);
    assert_eq!(events_a[0].id, v2.id);

    let events_b = fetch_relay_events(&url_b, addr.announcement_filter()).await;
    assert_eq!(events_b.len(), 1);
    assert_eq!(events_b[0].id, v2.id);

    drop((relay_a, relay_b, outbox_relay));
}

#[tokio::test]
async fn tiebreaks_equal_timestamp_by_lowest_event_id() {
    let (relay_a, url_a) = start_public_relay().await;
    let (relay_b, url_b) = start_public_relay().await;

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let viewer_signer = UniversalSigner::new(Keys::generate());

    let relays = vec![url_a.clone(), url_b.clone()];
    let timestamp = Timestamp::from(500);
    let first = sign_announcement(&owner_signer, "tie", "Alpha", &relays, timestamp).await;
    let second = sign_announcement(&owner_signer, "tie", "Beta", &relays, timestamp).await;
    let (winner, loser) = if first.id < second.id {
        (first, second)
    } else {
        (second, first)
    };

    relay_a.add_event(loser).await.expect("seed relay a");
    relay_b
        .add_event(winner.clone())
        .await
        .expect("seed relay b");

    let addr = RepoAddr::new(owner_keys.public_key(), "tie");
    let client = client_with_signer(viewer_signer);

    let outcome = Backend::reconcile_announcement_with_sources(
        &client,
        &addr,
        &relays,
        &[],
        false,
        &HashSet::new(),
    )
    .await
    .expect("reconcile announcement");

    assert_eq!(outcome.announcement.event_id, winner.id);
    assert_eq!(
        outcome.relays[0].status,
        AnnouncementRelayStatus::Republished
    );
    assert_eq!(outcome.relays[1].status, AnnouncementRelayStatus::UpToDate);

    let events_a = fetch_relay_events(&url_a, addr.announcement_filter()).await;
    assert_eq!(events_a.len(), 1);
    assert_eq!(events_a[0].id, winner.id);

    drop((relay_a, relay_b));
}

#[tokio::test]
async fn already_up_to_date_and_partial_unreachable_relay() {
    let (relay_a, url_a) = start_public_relay().await;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let closed_port = listener.local_addr().expect("local addr").port();
    drop(listener);
    let unreachable_url =
        RelayUrl::parse(&format!("ws://127.0.0.1:{closed_port}")).expect("unreachable url");

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let viewer_signer = UniversalSigner::new(Keys::generate());

    let partial_relays = vec![url_a.clone(), unreachable_url.clone()];
    let v1 = sign_announcement(
        &owner_signer,
        "partial",
        "Partial v1",
        &partial_relays,
        Timestamp::from(100),
    )
    .await;
    relay_a.add_event(v1).await.expect("seed relay a");

    let addr = RepoAddr::new(owner_keys.public_key(), "partial");
    let client = client_with_signer(viewer_signer.clone());

    let partial_outcome = Backend::reconcile_announcement_with_sources(
        &client,
        &addr,
        &partial_relays,
        &[],
        false,
        &HashSet::new(),
    )
    .await
    .expect("reconcile partial");

    assert_eq!(partial_outcome.up_to_date_count(), 1);
    assert_eq!(partial_outcome.republished_count(), 0);
    assert_eq!(partial_outcome.failed_count(), 1);
    assert_eq!(
        partial_outcome.relays[0].status,
        AnnouncementRelayStatus::UpToDate
    );
    assert!(matches!(
        partial_outcome.relays[1].status,
        AnnouncementRelayStatus::Failed(_)
    ));
    assert!(partial_outcome.warning().is_some());

    let v2 = sign_announcement(
        &owner_signer,
        "partial",
        "Partial v2",
        std::slice::from_ref(&url_a),
        Timestamp::from(200),
    )
    .await;
    relay_a.add_event(v2).await.expect("seed v2 on relay a");

    let clean_client = client_with_signer(viewer_signer);
    let clean_outcome = Backend::reconcile_announcement_with_sources(
        &clean_client,
        &addr,
        std::slice::from_ref(&url_a),
        &[],
        false,
        &HashSet::new(),
    )
    .await
    .expect("reconcile clean");

    assert_eq!(clean_outcome.up_to_date_count(), 1);
    assert_eq!(clean_outcome.republished_count(), 0);
    assert_eq!(clean_outcome.failed_count(), 0);
    assert!(clean_outcome.warning().is_none());
    assert_eq!(
        clean_outcome.summary(),
        "All relays have the latest announcement"
    );

    drop(relay_a);
}

#[tokio::test]
async fn does_not_republish_deleted_announcement() {
    let (relay_b, url_b) = start_public_relay().await;

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());

    let v1 = sign_announcement(
        &owner_signer,
        "deleted-repo",
        "Deleted",
        std::slice::from_ref(&url_b),
        Timestamp::from(100),
    )
    .await;
    let deletion = EventDeletionRequest::new()
        .id(v1.id)
        .into_event_builder()
        .finalize_async(&owner_signer)
        .await
        .expect("sign deletion");

    let client = client_with_signer(owner_signer);
    client
        .database()
        .save_event(&v1)
        .await
        .expect("store announcement");
    client
        .database()
        .save_event(&deletion)
        .await
        .expect("store deletion");

    let addr = RepoAddr::new(owner_keys.public_key(), "deleted-repo");
    let result = Backend::reconcile_announcement_with_sources(
        &client,
        &addr,
        std::slice::from_ref(&url_b),
        &[],
        false,
        &HashSet::new(),
    )
    .await;
    assert!(
        result.is_err(),
        "deleted announcement must not be resurrected"
    );

    let events_b = fetch_relay_events(&url_b, addr.announcement_filter()).await;
    assert!(
        events_b.is_empty(),
        "deleted announcement must not be republished to relays"
    );

    drop(relay_b);
}

#[tokio::test]
async fn inspects_per_relay_freshness_without_republishing() {
    let (relay_a, url_a) = start_public_relay().await;
    let (relay_b, url_b, writes_b) = start_counting_relay().await;
    let (relay_c, url_c, writes_c) = start_counting_relay().await;
    let unreachable_url = unused_relay_url();

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let viewer_signer = UniversalSigner::new(Keys::generate());

    let relays = vec![
        url_a.clone(),
        url_b.clone(),
        url_c.clone(),
        unreachable_url.clone(),
    ];
    let v1 = sign_announcement(
        &owner_signer,
        "freshness-repo",
        "Freshness v1",
        &relays,
        Timestamp::from(100),
    )
    .await;
    let v2 = sign_announcement(
        &owner_signer,
        "freshness-repo",
        "Freshness v2",
        &relays,
        Timestamp::from(200),
    )
    .await;

    relay_a.add_event(v2.clone()).await.expect("seed relay a");
    relay_b.add_event(v1.clone()).await.expect("seed relay b");

    let addr = RepoAddr::new(owner_keys.public_key(), "freshness-repo");
    let client = client_with_signer(viewer_signer);

    let freshness = Backend::inspect_announcement_freshness_with_sources(
        &client,
        &addr,
        &relays,
        &[],
        false,
        &HashSet::new(),
    )
    .await
    .expect("inspect freshness");

    assert_eq!(freshness.announcement.event_id, v2.id);
    assert_eq!(freshness.up_to_date_count(), 1);
    assert_eq!(freshness.stale_count(), 1);
    assert_eq!(freshness.missing_count(), 1);
    assert_eq!(freshness.unreachable_count(), 1);
    assert_eq!(freshness.outdated_count(), 2);
    assert!(freshness.needs_sync());
    assert!(!freshness.is_all_up_to_date());
    assert_eq!(
        freshness.summary(),
        "1 up to date, 1 stale, 1 missing, 1 unreachable"
    );

    assert_eq!(
        freshness.relays[0].status,
        AnnouncementFreshnessStatus::UpToDate {
            event_id: v2.id,
            created_at: v2.created_at,
        }
    );
    assert_eq!(
        freshness.relays[1].status,
        AnnouncementFreshnessStatus::Stale {
            event_id: v1.id,
            created_at: v1.created_at,
        }
    );
    assert_eq!(
        freshness.relays[2].status,
        AnnouncementFreshnessStatus::Missing
    );
    assert!(matches!(
        freshness.relays[3].status,
        AnnouncementFreshnessStatus::Unreachable(_)
    ));

    assert_eq!(writes_b.load(Ordering::SeqCst), 0);
    assert_eq!(writes_c.load(Ordering::SeqCst), 0);
    assert!(client.relay(&url_a).await.expect("relay lookup").is_none());

    drop(relay_a);
    drop(relay_b);
    drop(relay_c);
}

#[tokio::test]
async fn inspect_discovers_newer_announcement_from_outbox_without_mutating_relays() {
    let (relay_a, url_a, writes_a) = start_counting_relay().await;
    let (relay_b, url_b, writes_b) = start_counting_relay().await;
    let (outbox_relay, outbox_url, writes_outbox) = start_counting_relay().await;

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let viewer_signer = UniversalSigner::new(Keys::generate());

    let v1 = sign_announcement(
        &owner_signer,
        "outbox-inspect",
        "Outbox v1",
        std::slice::from_ref(&url_a),
        Timestamp::from(100),
    )
    .await;
    let v2 = sign_announcement(
        &owner_signer,
        "outbox-inspect",
        "Outbox v2",
        &[url_a.clone(), url_b.clone()],
        Timestamp::from(200),
    )
    .await;

    relay_a.add_event(v1.clone()).await.expect("seed relay a");
    outbox_relay
        .add_event(v2.clone())
        .await
        .expect("seed outbox relay");

    let addr = RepoAddr::new(owner_keys.public_key(), "outbox-inspect");
    let client = client_with_signer(viewer_signer);

    let freshness = Backend::inspect_announcement_freshness_with_sources(
        &client,
        &addr,
        std::slice::from_ref(&url_a),
        std::slice::from_ref(&outbox_url),
        false,
        &HashSet::new(),
    )
    .await
    .expect("inspect via outbox");

    assert_eq!(freshness.announcement.event_id, v2.id);
    assert_eq!(freshness.relays.len(), 2);
    assert_eq!(
        freshness.relays[0].status,
        AnnouncementFreshnessStatus::Stale {
            event_id: v1.id,
            created_at: v1.created_at,
        }
    );
    assert_eq!(
        freshness.relays[1].status,
        AnnouncementFreshnessStatus::Missing
    );

    assert_eq!(writes_a.load(Ordering::SeqCst), 0);
    assert_eq!(writes_b.load(Ordering::SeqCst), 0);
    assert_eq!(writes_outbox.load(Ordering::SeqCst), 0);
    assert!(
        client
            .relay(&outbox_url)
            .await
            .expect("relay lookup")
            .is_none()
    );

    drop(relay_a);
    drop(relay_b);
    drop(outbox_relay);
}

#[tokio::test]
async fn inspect_tiebreaks_equal_timestamp_and_rejects_deleted_announcement() {
    let (relay_a, url_a) = start_public_relay().await;
    let (relay_b, url_b) = start_public_relay().await;

    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let viewer_signer = UniversalSigner::new(Keys::generate());

    let relays = vec![url_a.clone(), url_b.clone()];
    let first = sign_announcement(
        &owner_signer,
        "tie-inspect",
        "Candidate A",
        &relays,
        Timestamp::from(300),
    )
    .await;
    let second = sign_announcement(
        &owner_signer,
        "tie-inspect",
        "Candidate B",
        &relays,
        Timestamp::from(300),
    )
    .await;
    let (winner, loser) = if first.id < second.id {
        (first, second)
    } else {
        (second, first)
    };

    relay_a
        .add_event(winner.clone())
        .await
        .expect("seed winner on relay a");
    relay_b
        .add_event(loser.clone())
        .await
        .expect("seed loser on relay b");

    let addr = RepoAddr::new(owner_keys.public_key(), "tie-inspect");
    let client = client_with_signer(viewer_signer.clone());

    let freshness = Backend::inspect_announcement_freshness_with_sources(
        &client,
        &addr,
        &relays,
        &[],
        false,
        &HashSet::new(),
    )
    .await
    .expect("inspect tiebreak");

    assert_eq!(freshness.announcement.event_id, winner.id);
    assert_eq!(
        freshness.relays[0].status,
        AnnouncementFreshnessStatus::UpToDate {
            event_id: winner.id,
            created_at: winner.created_at,
        }
    );
    assert_eq!(
        freshness.relays[1].status,
        AnnouncementFreshnessStatus::Stale {
            event_id: loser.id,
            created_at: loser.created_at,
        }
    );

    let deletion = EventDeletionRequest::new()
        .coordinate(addr.clone().into())
        .into_event_builder()
        .finalize_async(&owner_signer)
        .await
        .expect("sign deletion");
    let client_deleted = client_with_signer(viewer_signer);
    client_deleted
        .database()
        .save_event(&deletion)
        .await
        .expect("store deletion");

    let deleted_result = Backend::inspect_announcement_freshness_with_sources(
        &client_deleted,
        &addr,
        &relays,
        &[],
        false,
        &HashSet::new(),
    )
    .await;
    assert!(deleted_result.is_err());

    drop(relay_a);
    drop(relay_b);
}

#[tokio::test]
async fn reconcile_outcome_freshness_maps_republished_and_failed_relays() {
    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let url_a = RelayUrl::parse("ws://127.0.0.1:40001").expect("valid url");
    let url_b = RelayUrl::parse("ws://127.0.0.1:40002").expect("valid url");
    let url_c = RelayUrl::parse("ws://127.0.0.1:40003").expect("valid url");

    let event = sign_announcement(
        &owner_signer,
        "map-freshness",
        "Mapped",
        &[url_a.clone(), url_b.clone(), url_c.clone()],
        Timestamp::from(500),
    )
    .await;
    let announcement = signed_core::Announcement::from_event(&event).expect("parse announcement");

    let outcome = AnnouncementSyncOutcome {
        announcement: announcement.clone(),
        relays: vec![
            AnnouncementRelayResult {
                relay: url_a.clone(),
                status: AnnouncementRelayStatus::UpToDate,
            },
            AnnouncementRelayResult {
                relay: url_b.clone(),
                status: AnnouncementRelayStatus::Republished,
            },
            AnnouncementRelayResult {
                relay: url_c.clone(),
                status: AnnouncementRelayStatus::Failed("rejected".to_owned()),
            },
        ],
    };

    let freshness = outcome.freshness();
    assert_eq!(freshness.announcement, announcement);
    assert_eq!(freshness.up_to_date_count(), 2);
    assert_eq!(freshness.unreachable_count(), 1);
    assert_eq!(
        freshness.relays[0].status,
        AnnouncementFreshnessStatus::UpToDate {
            event_id: event.id,
            created_at: event.created_at,
        }
    );
    assert_eq!(
        freshness.relays[1].status,
        AnnouncementFreshnessStatus::UpToDate {
            event_id: event.id,
            created_at: event.created_at,
        }
    );
    assert_eq!(
        freshness.relays[2].status,
        AnnouncementFreshnessStatus::Unreachable("rejected".to_owned())
    );
}
