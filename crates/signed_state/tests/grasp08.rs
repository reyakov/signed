use std::collections::HashSet;
use std::pin::Pin;
use std::time::Duration;

use nostr::event::IntoEventBuilder;
use nostr::message::MachineReadablePrefix;
use nostr_memory::MemoryDatabase;
use nostr_sdk::authenticator::SignerAuthenticator;
use nostr_sdk::local_relay::{
    LocalRelay, LocalRelayBuilderNip42, LocalRelayBuilderNip42Mode, PolicyContext, QueryPolicy,
    QueryPolicyResult, WritePolicy, WritePolicyResult,
};
use nostr_sdk::prelude::*;
use signed_core::{
    Announcement, Filters, KIND_PRIVATE_GIT_RELAY_LIST, PrivateGitRelayList, RepoAddr,
};
use signed_git::GitCache;
use signed_nostr::UniversalSigner;
use signed_state::{Backend, SyncState, subscribe_relays_eose, user_private_git_relays};

#[derive(Debug)]
struct WhitelistedAuthPolicy {
    allowed: PublicKey,
}

impl WritePolicy for WhitelistedAuthPolicy {
    fn admit_event<'a>(
        &'a self,
        _event: &'a Event,
        context: PolicyContext<'a>,
    ) -> Pin<Box<dyn Future<Output = WritePolicyResult> + Send + 'a>> {
        let allowed = self.allowed;
        Box::pin(async move {
            match context.authenticated_public_key() {
                Some(pubkey) if *pubkey == allowed => WritePolicyResult::Accept,
                Some(_) => {
                    WritePolicyResult::reject(MachineReadablePrefix::Restricted, "not authorized")
                }
                None => WritePolicyResult::reject(
                    MachineReadablePrefix::AuthRequired,
                    "authentication required",
                ),
            }
        })
    }
}

impl QueryPolicy for WhitelistedAuthPolicy {
    fn admit_query<'a>(
        &'a self,
        _query: &'a mut Filter,
        context: PolicyContext<'a>,
    ) -> Pin<Box<dyn Future<Output = QueryPolicyResult> + Send + 'a>> {
        let allowed = self.allowed;
        Box::pin(async move {
            match context.authenticated_public_key() {
                Some(pubkey) if *pubkey == allowed => QueryPolicyResult::Accept,
                Some(_) => {
                    QueryPolicyResult::reject(MachineReadablePrefix::Restricted, "not authorized")
                }
                None => QueryPolicyResult::reject(
                    MachineReadablePrefix::AuthRequired,
                    "authentication required",
                ),
            }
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

/// Subscribes via `subscribe_relays_eose` and waits on `client.notifications()` for EOSE or CLOSED
/// without touching events manually (nostr-sdk saves all received events into `client.database()`).
async fn subscribe_and_await_eose(
    client: &Client,
    relay: &RelayUrl,
    filters: Vec<Filter>,
) -> Result<(), String> {
    let mut notifications = client.notifications();
    subscribe_relays_eose(client, std::slice::from_ref(relay), filters)
        .await
        .map_err(|error| error.to_string())?;

    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(notification) = notifications.next().await {
            let ClientNotification::Message {
                relay_url, message, ..
            } = notification
            else {
                continue;
            };
            if relay_url != *relay {
                continue;
            }
            match *message {
                RelayMessage::EndOfStoredEvents { .. } => return Ok(()),
                RelayMessage::Closed { message, .. } => {
                    match MachineReadablePrefix::parse(&message) {
                        Some(MachineReadablePrefix::AuthRequired) => {}
                        Some(_) => return Err(message.into_owned()),
                        None => return Ok(()),
                    }
                }
                _ => {}
            }
        }
        Err("notification stream closed".to_owned())
    })
    .await
    .map_err(|_| "timed out waiting for EOSE".to_owned())?
}

async fn start_private_nip42_relay(allowed: PublicKey) -> (LocalRelay, RelayUrl) {
    let relay = LocalRelay::builder()
        .database(MemoryDatabase::unbounded())
        .nip42(LocalRelayBuilderNip42 {
            mode: LocalRelayBuilderNip42Mode::ReadAndWrite,
            ..Default::default()
        })
        .write_policy(WhitelistedAuthPolicy { allowed })
        .query_policy(WhitelistedAuthPolicy { allowed })
        .build();
    relay.run().await.expect("start private local relay");
    let url = relay.url().await;
    (relay, url)
}

fn client_with_signer(signer: UniversalSigner) -> Client {
    ClientBuilder::default()
        .database(MemoryDatabase::unbounded())
        .authenticator(SignerAuthenticator::new(signer))
        .build()
}

fn private_announcement_builder(repo_id: &str, private_relay: &RelayUrl) -> EventBuilder {
    EventBuilder::new(Kind::GitRepoAnnouncement)
        .tag(["d", repo_id])
        .tag(["name", "Secret Project"])
        .tag(["relays", private_relay.as_str()])
        .tag(["private", "true"])
}

#[tokio::test]
async fn private_publish_isolates_events_from_public_relay_and_requires_nip42_auth() {
    let owner_keys = Keys::generate();
    let outsider_keys = Keys::generate();

    let (public_relay, public_url) = start_public_relay().await;
    let (_private_relay, private_url) = start_private_nip42_relay(owner_keys.public_key()).await;

    let owner_signer = UniversalSigner::new(owner_keys.clone());
    let writer = client_with_signer(owner_signer.clone());
    writer
        .add_relay(&public_url)
        .and_connect()
        .await
        .expect("connect public relay");
    writer
        .add_relay(&private_url)
        .and_connect()
        .await
        .expect("connect private relay");

    let addr = RepoAddr::new(owner_keys.public_key(), "secret-repo");
    let relays = [private_url.clone()];

    // Publish private announcement, state, issue, comment, and PR exclusively to the private relay.
    let announcement_event = Backend::publish_builder_to_relays(
        &writer,
        &owner_signer,
        private_announcement_builder("secret-repo", &private_url),
        &relays,
    )
    .await
    .expect("publish private announcement");
    let parsed_announcement = Announcement::from_event(&announcement_event).expect("parses");
    assert!(parsed_announcement.private);

    let state_event = Backend::publish_builder_to_relays(
        &writer,
        &owner_signer,
        SyncState::build("secret-repo", &[], Some("main")),
        &relays,
    )
    .await
    .expect("publish private state");

    let issue_event = Backend::publish_builder_to_relays(
        &writer,
        &owner_signer,
        GitIssue {
            repository: addr.clone().into(),
            content: "private bug".to_owned(),
            subject: Some("Secret bug".to_owned()),
            labels: Vec::new(),
        }
        .into_event_builder(),
        &relays,
    )
    .await
    .expect("publish private issue");

    let comment_event = Backend::publish_builder_to_relays(
        &writer,
        &owner_signer,
        EventBuilder::new(Kind::Comment)
            .content("private comment")
            .tag(["e", &issue_event.id.to_hex()])
            .tag(Nip01Tag::coordinate(addr.clone().into())),
        &relays,
    )
    .await
    .expect("publish private comment");

    let pr_event = Backend::publish_builder_to_relays(
        &writer,
        &owner_signer,
        GitPullRequest {
            repository: addr.clone().into(),
            content: "private fix".to_owned(),
            subject: Some("Secret PR".to_owned()),
            labels: Vec::new(),
            branch_name: Some("fix".to_owned()),
            clone: Vec::new(),
            current_commit: "0123456789abcdef0123456789abcdef01234567"
                .parse()
                .expect("sha1"),
            root_patch_event: None,
            merge_base: None,
        }
        .into_event_builder(),
        &relays,
    )
    .await
    .expect("publish private PR");

    // Verify zero private events leaked to the public relay.
    let public_observer = ClientBuilder::default()
        .database(MemoryDatabase::unbounded())
        .build();
    public_observer
        .add_relay(&public_url)
        .and_connect()
        .await
        .expect("connect public observer");
    subscribe_and_await_eose(&public_observer, &public_url, vec![Filter::new()])
        .await
        .expect("public relay subscription");
    let leaked = public_observer
        .database()
        .query(Filter::new())
        .await
        .expect("query public observer db");
    assert!(
        leaked.is_empty(),
        "public relay must receive 0 private events, found {}",
        leaked.len()
    );

    // Public publish must exclude tracked private relays so public notes do not leak to private relays.
    let excluded_private = HashSet::from([private_url.clone()]);
    let public_note = EventBuilder::new(Kind::TextNote)
        .content("public hello")
        .finalize(&owner_keys)
        .expect("sign public note");
    Backend::publish_public(&writer, &public_note, &excluded_private)
        .await
        .expect("publish public note");

    subscribe_and_await_eose(&public_observer, &public_url, vec![Filter::new()])
        .await
        .expect("public relay subscription after public publish");
    let public_events = public_observer
        .database()
        .query(Filter::new())
        .await
        .expect("query public observer db after publish");
    assert_eq!(public_events.len(), 1);
    assert!(public_events.iter().any(|event| event.id == public_note.id));

    // Authorized reader subscribes via NIP-42 AUTH; nostr-sdk saves all 5 private events into its DB automatically.
    let authorized_reader = client_with_signer(owner_signer.clone());
    subscribe_and_await_eose(&authorized_reader, &private_url, vec![Filter::new()])
        .await
        .expect("authorized private relay subscription");
    let stored_private = authorized_reader
        .database()
        .query(Filter::new())
        .await
        .expect("query authorized reader db");
    let fetched_ids: HashSet<EventId> = stored_private.iter().map(|event| event.id).collect();
    for expected in [
        announcement_event.id,
        state_event.id,
        issue_event.id,
        comment_event.id,
        pr_event.id,
    ] {
        assert!(
            fetched_ids.contains(&expected),
            "expected private event {expected} saved automatically in database"
        );
    }
    assert!(
        !fetched_ids.contains(&public_note.id),
        "public note must not have been sent to excluded private relay"
    );

    // Unauthorized reader is rejected by NIP-42 policy and saves 0 events.
    let unauthorized_reader = client_with_signer(UniversalSigner::new(outsider_keys));
    let unauthorized =
        subscribe_and_await_eose(&unauthorized_reader, &private_url, vec![Filter::new()]).await;
    assert!(unauthorized.is_err());
    let unauthorized_events = unauthorized_reader
        .database()
        .query(Filter::new())
        .await
        .expect("query unauthorized reader db");
    assert!(unauthorized_events.is_empty());

    drop(public_relay);
}

#[tokio::test]
async fn kind_10318_discovery_persists_events_automatically_via_subscribe() {
    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());

    let (_public_relay, public_url) = start_public_relay().await;
    let (_private_relay, private_url) = start_private_nip42_relay(owner_keys.public_key()).await;

    // Publish encrypted kind 10318 list to the public relay with empty public tags.
    let list = PrivateGitRelayList::new(vec![private_url.clone()]);
    let list_event = list
        .to_event(&owner_signer, None)
        .await
        .expect("encrypt kind 10318");
    assert_eq!(list_event.kind, KIND_PRIVATE_GIT_RELAY_LIST);
    assert!(list_event.tags.is_empty());

    let publisher = client_with_signer(owner_signer.clone());
    publisher
        .add_relay(&public_url)
        .and_connect()
        .await
        .expect("connect public");
    Backend::publish_public(
        &publisher,
        &list_event,
        &HashSet::from([private_url.clone()]),
    )
    .await
    .expect("publish kind 10318 to public relay");

    // Publish private announcement strictly to the NIP-42 private relay.
    let repo_id = "vault";
    let addr = RepoAddr::new(owner_keys.public_key(), repo_id);
    Backend::publish_builder_to_relays(
        &publisher,
        &owner_signer,
        private_announcement_builder(repo_id, &private_url),
        std::slice::from_ref(&private_url),
    )
    .await
    .expect("publish private announcement");

    // Fresh client subscribes to kind 10318 on public relay, decrypts from DB, then subscribes to private relay.
    let discoverer = client_with_signer(owner_signer.clone());
    subscribe_and_await_eose(
        &discoverer,
        &public_url,
        vec![Filters::private_git_relay_list(owner_keys.public_key()).limit(1)],
    )
    .await
    .expect("subscribe kind 10318");

    let stored_lists = discoverer
        .database()
        .query(Filters::private_git_relay_list(owner_keys.public_key()))
        .await
        .expect("query kind 10318 from db");
    assert_eq!(stored_lists.len(), 1);
    assert!(stored_lists.iter().all(|event| event.tags.is_empty()));

    let decrypted = user_private_git_relays(&discoverer, &owner_signer, owner_keys.public_key())
        .await
        .expect("decrypts kind 10318")
        .expect("list present");
    assert_eq!(decrypted.relays, vec![private_url.clone()]);

    subscribe_and_await_eose(
        &discoverer,
        &decrypted.relays[0],
        vec![Filters::all_announcements()],
    )
    .await
    .expect("subscribe private relay with NIP-42 AUTH");

    let stored_announcements = discoverer
        .database()
        .query(addr.announcement_filter())
        .await
        .expect("query private announcement from db");
    assert_eq!(stored_announcements.len(), 1);
    let parsed = Announcement::from_event(
        stored_announcements
            .first()
            .expect("private announcement in db"),
    )
    .expect("parses announcement");
    assert_eq!(parsed.id, repo_id);
    assert!(parsed.private);
}

#[tokio::test]
async fn purge_private_data_disconnects_private_relay_evicts_cache_and_clears_db() {
    let owner_keys = Keys::generate();
    let owner_signer = UniversalSigner::new(owner_keys.clone());

    let (_public_relay, public_url) = start_public_relay().await;
    let (_private_relay, private_url) = start_private_nip42_relay(owner_keys.public_key()).await;

    let cache_dir = tempfile::tempdir().expect("cache dir");
    GitCache::install_global(cache_dir.path().to_path_buf());

    let client = client_with_signer(owner_signer.clone());
    client
        .add_relay(&public_url)
        .and_connect()
        .await
        .expect("connect public");
    client
        .add_relay(&private_url)
        .and_connect()
        .await
        .expect("connect private");

    let private_addr = RepoAddr::new(owner_keys.public_key(), "private-cleanup");
    let public_addr = RepoAddr::new(owner_keys.public_key(), "public-keep");

    // Seed a dummy mirror path inside GitCache for the private repo.
    let private_mirror_path = GitCache::global().repo_path(&private_addr);
    std::fs::create_dir_all(&private_mirror_path).expect("create dummy private mirror");
    assert!(private_mirror_path.exists());

    // Store private announcement, state, issue, kind 10318, and a public announcement in DB.
    let db = client.database();
    let private_announcement = private_announcement_builder("private-cleanup", &private_url)
        .finalize(&owner_keys)
        .expect("sign private announcement");
    let private_state = SyncState::build("private-cleanup", &[], Some("main"))
        .finalize(&owner_keys)
        .expect("sign private state");
    let private_issue = GitIssue {
        repository: private_addr.clone().into(),
        content: "secret issue".to_owned(),
        subject: Some("secret".to_owned()),
        labels: Vec::new(),
    }
    .into_event_builder()
    .finalize(&owner_keys)
    .expect("sign private issue");
    let relay_list_event = PrivateGitRelayList::new(vec![private_url.clone()])
        .to_event(&owner_signer, None)
        .await
        .expect("sign kind 10318");
    let public_announcement = EventBuilder::new(Kind::GitRepoAnnouncement)
        .tag(["d", "public-keep"])
        .tag(["name", "Public Keep"])
        .finalize(&owner_keys)
        .expect("sign public announcement");

    for event in [
        private_announcement,
        private_state,
        private_issue,
        relay_list_event,
        public_announcement,
    ] {
        db.save_event(&event).await.expect("save event");
    }

    Backend::purge_private_data(
        client.clone(),
        vec![private_url.clone()],
        Some(owner_keys.public_key()),
        &HashSet::new(),
    )
    .await
    .expect("purge private data");

    // Private relay is disconnected and removed; public relay remains connected.
    let remaining_relays = client.relays().all().await;
    assert!(!remaining_relays.contains_key(&private_url));
    assert!(remaining_relays.contains_key(&public_url));

    // Private mirror path is evicted from GitCache.
    assert!(!private_mirror_path.exists());

    // Private announcement, state, issue, and kind 10318 are deleted; public announcement remains.
    assert!(
        db.query(private_addr.announcement_filter())
            .await
            .expect("query private announcement")
            .is_empty()
    );
    assert!(
        db.query(private_addr.state_filter())
            .await
            .expect("query private state")
            .is_empty()
    );
    assert!(
        db.query(private_addr.activity_filter())
            .await
            .expect("query private activity")
            .is_empty()
    );
    assert!(
        db.query(Filters::private_git_relay_list(owner_keys.public_key()))
            .await
            .expect("query kind 10318")
            .is_empty()
    );
    assert_eq!(
        db.query(public_addr.announcement_filter())
            .await
            .expect("query public announcement")
            .len(),
        1
    );
}
