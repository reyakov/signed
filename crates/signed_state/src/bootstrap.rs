use std::collections::HashMap;
use std::time::Duration;

use anyhow::Error;
use nostr_connect::prelude::*;
use nostr_sdk::client::SyncSummary;
use nostr_sdk::prelude::*;
use signed_core::{Filters, PrivateGitRelayList, PrivateRelayListError};

pub const BOOTSTRAP_RELAYS: [&str; 2] = ["wss://relay.ditto.pub", "wss://index.ngit.dev"];
pub const INDEXER_RELAYS: [&str; 2] = ["wss://indexer.coracle.social", "wss://user.kindpag.es"];

pub(crate) async fn ensure_bootstrap_relays(client: &Client) -> Result<(), Error> {
    for url in BOOTSTRAP_RELAYS {
        client.add_relay(url).and_connect().await?;
    }

    for url in INDEXER_RELAYS {
        client
            .add_relay(url)
            .capabilities(RelayCapabilities::DISCOVERY)
            .and_connect()
            .await?;
    }

    Ok(())
}

pub(crate) async fn subscribe_bootstrap_only(
    client: &Client,
    filters: Vec<Filter>,
) -> Result<(), Error> {
    ensure_bootstrap_relays(client).await?;

    let opts = SubscribeAutoCloseOptions::default()
        .exit_policy(ReqExitPolicy::ExitOnEOSE)
        .timeout(Some(Duration::from_secs(10)));

    let target: HashMap<&str, Vec<Filter>> = BOOTSTRAP_RELAYS
        .iter()
        .map(|relay| (*relay, filters.clone()))
        .collect();

    client.subscribe(target).close_on(opts).await?;

    Ok(())
}

pub async fn sync_bootstrap_only(
    client: &Client,
    filter: Filter,
    opts: SyncOptions,
) -> Result<SyncSummary, Error> {
    ensure_bootstrap_relays(client).await?;

    let output = client
        .sync(filter)
        .with(BOOTSTRAP_RELAYS)
        .opts(opts)
        .await?;

    Ok(output.value)
}

fn grasp_list_servers(event: &Event) -> Vec<RelayUrl> {
    event
        .tags
        .iter()
        .filter(|tag| tag.kind() == "g")
        .filter_map(|tag| tag.content())
        .filter_map(|url| RelayUrl::parse(url).ok())
        .collect()
}

pub async fn user_grasp_list_servers(
    client: &Client,
    user: PublicKey,
) -> Result<Vec<RelayUrl>, Error> {
    let events: Vec<Event> = client
        .database()
        .query(Filters::grasp_list(user).limit(1))
        .await?
        .into_iter()
        .collect();

    Ok(events.first().map(grasp_list_servers).unwrap_or_default())
}

/// Subscribes to `relays` with NIP-42-safe `REQ` and closes automatically on EOSE.
pub async fn subscribe_relays_eose(
    client: &Client,
    relays: &[RelayUrl],
    filters: Vec<Filter>,
) -> Result<(), Error> {
    if relays.is_empty() || filters.is_empty() {
        return Ok(());
    }

    let mut target: HashMap<RelayUrl, Vec<Filter>> = HashMap::new();
    for relay in relays {
        if let Err(error) = client.add_relay(relay).and_connect().await {
            log::warn!("failed to connect private relay {relay}: {error}");
            continue;
        }
        target.insert(relay.clone(), filters.clone());
    }

    if target.is_empty() {
        return Ok(());
    }

    let opts = SubscribeAutoCloseOptions::default()
        .exit_policy(ReqExitPolicy::ExitOnEOSE)
        .timeout(Some(Duration::from_secs(10)));

    client.subscribe(target).close_on(opts).await?;

    Ok(())
}

/// Reads and decrypts `user`'s latest valid kind 10318 private Git relay list from the local database.
pub async fn user_private_git_relays<S>(
    client: &Client,
    signer: &S,
    user: PublicKey,
) -> Result<Option<PrivateGitRelayList>, PrivateRelayListError>
where
    S: AsyncGetPublicKey + AsyncNip44 + ?Sized,
{
    let mut events: Vec<Event> = client
        .database()
        .query(Filters::private_git_relay_list(user))
        .await
        .map_err(|error| PrivateRelayListError::Invalid(error.to_string()))?
        .into_iter()
        .collect();

    events.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });

    for event in &events {
        match PrivateGitRelayList::from_event(event, signer).await {
            Ok(list) => return Ok(Some(list)),
            Err(PrivateRelayListError::Invalid(reason)) => {
                log::warn!(
                    "skipping invalid kind 10318 event {} for {}: {reason}",
                    event.id,
                    user
                );
            }
            Err(error @ PrivateRelayListError::Signer(_)) => return Err(error),
        }
    }

    Ok(None)
}
