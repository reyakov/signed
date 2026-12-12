use std::collections::HashSet;
use std::fmt;

use nostr::prelude::*;
use serde::Deserialize;

/// NIP-51 replaceable event kind storing an encrypted list of private Git relays.
pub const KIND_PRIVATE_GIT_RELAY_LIST: Kind = Kind::Custom(10318);

/// Failure while encoding or decoding a kind 10318 private Git relay list.
#[derive(Debug)]
pub enum PrivateRelayListError {
    /// Event structure, signature, authorship, or decrypted payload is malformed.
    Invalid(String),
    /// Signer failed while reading the key, encrypting, decrypting, or signing.
    Signer(String),
}

impl fmt::Display for PrivateRelayListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => {
                write!(formatter, "invalid private Git relay list: {message}")
            }
            Self::Signer(message) => write!(
                formatter,
                "signer failed for private Git relay list: {message}"
            ),
        }
    }
}

impl std::error::Error for PrivateRelayListError {}

/// Decrypted contents of a user's kind 10318 private Git relay list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateGitRelayList {
    pub relays: Vec<RelayUrl>,
    pub created_at: Timestamp,
}

impl PrivateGitRelayList {
    /// Builds a deduplicated private Git relay list preserving insertion order.
    pub fn new(relays: Vec<RelayUrl>) -> Self {
        Self {
            relays: deduplicate_relays(relays),
            created_at: Timestamp::now(),
        }
    }

    /// Encrypts the relay list to the signer's own key and signs a kind 10318 event with empty public tags.
    pub async fn to_event<S>(
        &self,
        signer: &S,
        previous: Option<Timestamp>,
    ) -> Result<Event, PrivateRelayListError>
    where
        S: AsyncGetPublicKey + AsyncSignEvent + AsyncNip44 + ?Sized,
    {
        let relays = deduplicate_relays(self.relays.clone());
        let encoded_tags: Vec<[&str; 2]> =
            relays.iter().map(|relay| ["g", relay.as_str()]).collect();

        let plaintext = serde_json::to_string(&encoded_tags)
            .map_err(|error| PrivateRelayListError::Invalid(error.to_string()))?;

        let public_key = signer
            .get_public_key_async()
            .await
            .map_err(|error| PrivateRelayListError::Signer(error.to_string()))?;

        let ciphertext = signer
            .nip44_encrypt_async(&public_key, &plaintext)
            .await
            .map_err(|error| PrivateRelayListError::Signer(error.to_string()))?;

        let now = Timestamp::now();
        let created_at = previous.map_or(now, |previous_timestamp| {
            Timestamp::from_secs(
                now.as_secs()
                    .max(previous_timestamp.as_secs().saturating_add(1)),
            )
        });

        EventBuilder::new(KIND_PRIVATE_GIT_RELAY_LIST)
            .content(ciphertext)
            .custom_created_at(created_at)
            .finalize_async(signer)
            .await
            .map_err(|error| PrivateRelayListError::Signer(error.to_string()))
    }

    /// Verifies and decrypts a kind 10318 event belonging to the active signer.
    pub async fn from_event<S>(event: &Event, signer: &S) -> Result<Self, PrivateRelayListError>
    where
        S: AsyncGetPublicKey + AsyncNip44 + ?Sized,
    {
        if event.kind != KIND_PRIVATE_GIT_RELAY_LIST {
            return Err(PrivateRelayListError::Invalid(format!(
                "expected kind {}, found {}",
                KIND_PRIVATE_GIT_RELAY_LIST.as_u16(),
                event.kind.as_u16()
            )));
        }

        event
            .verify()
            .map_err(|error| PrivateRelayListError::Invalid(error.to_string()))?;

        let public_key = signer
            .get_public_key_async()
            .await
            .map_err(|error| PrivateRelayListError::Signer(error.to_string()))?;

        if event.pubkey != public_key {
            return Err(PrivateRelayListError::Invalid(
                "event author does not match active signer".to_owned(),
            ));
        }

        // GRASP-08 forbids placing private relay URLs in public tags.
        if !event.tags.is_empty() {
            return Err(PrivateRelayListError::Invalid(
                "kind 10318 event must have empty public tags".to_owned(),
            ));
        }

        if event.content.trim().is_empty() {
            return Ok(Self {
                relays: Vec::new(),
                created_at: event.created_at,
            });
        }

        let plaintext = signer
            .nip44_decrypt_async(&event.pubkey, &event.content)
            .await
            .map_err(|error| PrivateRelayListError::Signer(error.to_string()))?;

        let entries: Vec<Vec<String>> = serde_json::from_str(&plaintext)
            .map_err(|error| PrivateRelayListError::Invalid(error.to_string()))?;

        let mut relays = Vec::with_capacity(entries.len());

        for entry in entries {
            let [tag_name, raw_url] = entry.as_slice() else {
                return Err(PrivateRelayListError::Invalid(
                    "expected [\"g\", url] tag entries".to_owned(),
                ));
            };

            if tag_name != "g" {
                return Err(PrivateRelayListError::Invalid(format!(
                    "unexpected private relay tag `{tag_name}`"
                )));
            }

            let relay = RelayUrl::parse(raw_url).map_err(|error| {
                PrivateRelayListError::Invalid(format!("invalid relay URL `{raw_url}`: {error}"))
            })?;

            relays.push(relay);
        }

        Ok(Self {
            relays: deduplicate_relays(relays),
            created_at: event.created_at,
        })
    }
}

/// Normalizes a Git repository HTTP(S)/GRASP URL for GRASP-08 NIP-98 authorization scoping.
pub fn canonical_repository_url(url: &str) -> Option<Url> {
    let rewritten = match url.get(..8) {
        Some(prefix) if prefix.eq_ignore_ascii_case("grasp://") => {
            format!("https://{}", &url[8..])
        }
        _ => url.to_owned(),
    };

    let mut parsed = Url::parse(&rewritten).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }

    parsed.set_username("").ok()?;
    parsed.set_password(None).ok()?;
    parsed.set_query(None);
    parsed.set_fragment(None);

    let trimmed_path = parsed.path().trim_end_matches('/').to_owned();
    parsed.set_path(&trimmed_path);

    Url::parse(parsed.as_str().trim_end_matches('/')).ok()
}

/// Signs a GRASP-08 repository-scoped NIP-98 `Authorization` header value (`Nostr <base64>`).
pub async fn git_http_authorization<S>(
    url: &str,
    signer: &S,
) -> Result<Option<String>, nostr::error::Error>
where
    S: AsyncGetPublicKey + AsyncSignEvent,
{
    let Some(canonical) = canonical_repository_url(url) else {
        return Ok(None);
    };

    nostr::nips::nip98::HttpData::new(canonical, nostr::nips::nip98::HttpMethod::GET)
        .to_authorization(signer)
        .await
        .map(Some)
}

#[derive(Deserialize)]
struct Nip11GraspCapabilities {
    #[serde(default)]
    supported_grasps: Vec<String>,
}

/// Reports whether a NIP-11 relay information document advertises GRASP-08 support.
pub fn nip11_supports_grasp08(document_json: &str) -> bool {
    serde_json::from_str::<Nip11GraspCapabilities>(document_json)
        .map(|document| {
            document
                .supported_grasps
                .iter()
                .any(|grasp| grasp.eq_ignore_ascii_case("GRASP-08"))
        })
        .unwrap_or(false)
}

fn deduplicate_relays(relays: Vec<RelayUrl>) -> Vec<RelayUrl> {
    let mut seen = HashSet::new();
    relays
        .into_iter()
        .filter(|relay| seen.insert(relay.clone()))
        .collect()
}
