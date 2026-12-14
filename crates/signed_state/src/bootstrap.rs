use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use anyhow::Error;
use nostr_connect::prelude::*;
use nostr_sdk::client::SyncSummary;
use nostr_sdk::prelude::*;
use settings::{DEFAULT_BOOTSTRAP_RELAYS, DEFAULT_LOOKUP_RELAYS};
use signed_core::{Filters, PrivateGitRelayList, PrivateRelayListError};

pub(crate) fn parse_relay_urls(urls: &[String], fallback: &[&str]) -> Vec<RelayUrl> {
    let mut seen = HashSet::new();
    let mut parsed = Vec::new();
    for url in urls {
        if let Ok(relay) = RelayUrl::parse(url.trim())
            && seen.insert(relay.clone())
        {
            parsed.push(relay);
        }
    }
    if !parsed.is_empty() {
        return parsed;
    }

    for url in fallback {
        if let Ok(relay) = RelayUrl::parse(url)
            && seen.insert(relay.clone())
        {
            parsed.push(relay);
        }
    }
    parsed
}

pub(crate) fn default_bootstrap_relays() -> Vec<RelayUrl> {
    parse_relay_urls(&[], &DEFAULT_BOOTSTRAP_RELAYS)
}

pub(crate) fn default_lookup_relays() -> Vec<RelayUrl> {
    parse_relay_urls(&[], &DEFAULT_LOOKUP_RELAYS)
}

pub(crate) fn latest_event(events: impl IntoIterator<Item = Event>) -> Option<Event> {
    events.into_iter().fold(None, |best, candidate| match best {
        Some(current) => {
            let is_newer = match candidate.created_at.cmp(&current.created_at) {
                Ordering::Greater => true,
                Ordering::Equal => candidate.id < current.id,
                Ordering::Less => false,
            };
            if is_newer {
                Some(candidate)
            } else {
                Some(current)
            }
        }
        None => Some(candidate),
    })
}

pub(crate) fn next_replaceable_timestamp(previous: Option<Timestamp>) -> Timestamp {
    let now = Timestamp::now().as_secs();
    let min_next = previous.map_or(0, |timestamp| timestamp.as_secs().saturating_add(1));
    Timestamp::from_secs(now.max(min_next))
}

pub(crate) async fn ensure_bootstrap_relays(
    client: &Client,
    bootstrap: &[RelayUrl],
    lookup: &[RelayUrl],
) -> Result<(), Error> {
    for url in bootstrap {
        client.add_relay(url).and_connect().await?;
    }

    for url in lookup {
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
    bootstrap: &[RelayUrl],
    lookup: &[RelayUrl],
    filters: Vec<Filter>,
) -> Result<(), Error> {
    if bootstrap.is_empty() || filters.is_empty() {
        return Ok(());
    }

    ensure_bootstrap_relays(client, bootstrap, lookup).await?;

    let opts = SubscribeAutoCloseOptions::default()
        .exit_policy(ReqExitPolicy::ExitOnEOSE)
        .timeout(Some(Duration::from_secs(10)));

    let target: HashMap<RelayUrl, Vec<Filter>> = bootstrap
        .iter()
        .map(|relay| (relay.clone(), filters.clone()))
        .collect();

    client.subscribe(target).close_on(opts).await?;

    Ok(())
}

pub async fn sync_bootstrap_only(
    client: &Client,
    bootstrap: &[RelayUrl],
    lookup: &[RelayUrl],
    filter: Filter,
    opts: SyncOptions,
) -> Result<SyncSummary, Error> {
    ensure_bootstrap_relays(client, bootstrap, lookup).await?;

    let output = client
        .sync(filter)
        .with(bootstrap.iter().cloned())
        .opts(opts)
        .await?;

    Ok(output.value)
}

/// Deduplicates NIP-65 entries preserving first-seen order and merging conflicting directions to Both (`None`).
pub fn normalize_relay_list(
    entries: impl IntoIterator<Item = (RelayUrl, Option<RelayMetadata>)>,
) -> Vec<(RelayUrl, Option<RelayMetadata>)> {
    let mut indices: HashMap<RelayUrl, usize> = HashMap::new();
    let mut normalized: Vec<(RelayUrl, Option<RelayMetadata>)> = Vec::new();

    for (relay, metadata) in entries {
        if let Some(&index) = indices.get(&relay) {
            if let Some((_, existing)) = normalized.get_mut(index)
                && *existing != metadata
            {
                *existing = None;
            }
        } else {
            indices.insert(relay.clone(), normalized.len());
            normalized.push((relay, metadata));
        }
    }

    normalized
}

/// Reads `user`'s latest kind 10002 NIP-65 relay list from the local database using NIP-01 tiebreaking.
pub async fn user_relay_list(
    client: &Client,
    user: PublicKey,
) -> Result<Option<(Timestamp, Vec<(RelayUrl, Option<RelayMetadata>)>)>, Error> {
    let events = client.database().query(Filters::relay_list(user)).await?;
    let Some(event) = latest_event(events) else {
        return Ok(None);
    };

    let relays = normalize_relay_list(nostr::nips::nip65::extract_relay_list(&event));
    Ok(Some((event.created_at, relays)))
}

fn grasp_list_servers(event: &Event) -> Vec<RelayUrl> {
    let mut seen = HashSet::new();
    let mut servers = Vec::new();
    for url in event
        .tags
        .iter()
        .filter(|tag| tag.kind() == "g")
        .filter_map(|tag| tag.content())
        .filter_map(|url| RelayUrl::parse(url).ok())
    {
        if seen.insert(url.clone()) {
            servers.push(url);
        }
    }
    servers
}

/// Reads `user`'s latest kind 10317 grasp server list from the local database using NIP-01 tiebreaking.
pub async fn user_grasp_list_event(
    client: &Client,
    user: PublicKey,
) -> Result<Option<(Timestamp, Vec<RelayUrl>)>, Error> {
    let events = client.database().query(Filters::grasp_list(user)).await?;
    let Some(event) = latest_event(events) else {
        return Ok(None);
    };

    Ok(Some((event.created_at, grasp_list_servers(&event))))
}

pub async fn user_grasp_list_servers(
    client: &Client,
    user: PublicKey,
) -> Result<Vec<RelayUrl>, Error> {
    Ok(user_grasp_list_event(client, user)
        .await?
        .map(|(_, servers)| servers)
        .unwrap_or_default())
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
        // Avoid upgrading DISCOVERY-only relays to READ|WRITE when they can already read.
        let ready = match client.relay(relay).await {
            Ok(Some(existing)) if existing.capabilities().can_read() => {
                client.connect_relay(relay).await.map(|_| ())
            }
            _ => client.add_relay(relay).and_connect().await.map(|_| ()),
        };
        if let Err(error) = ready {
            log::warn!("failed to connect relay {relay}: {error}");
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
