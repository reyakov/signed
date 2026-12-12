use nostr::nips::nip19::Nip19Coordinate;
use nostr::prelude::*;

use crate::RepoAddr;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    pub raw: String,
    pub addr: Option<RepoAddr>,
}

impl Upstream {
    /// Parses a raw `u` tag value, extracting the coordinate when present.
    pub(crate) fn parse(raw: &str) -> Self {
        let coordinate = raw.split('|').next().unwrap_or(raw);
        let addr = coordinate
            .parse::<Coordinate>()
            .ok()
            .filter(|coordinate| coordinate.kind == Kind::GitRepoAnnouncement)
            .map(RepoAddr::from);

        Self {
            raw: raw.to_owned(),
            addr,
        }
    }

    /// Formats a user-supplied upstream reference into a `u` tag value list.
    pub fn to_tag_values(input: &str) -> Option<Vec<String>> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return None;
        }

        let stripped = trimmed.strip_prefix("nostr:").unwrap_or(trimmed);

        if let Ok(Nip19Coordinate { coordinate, relays }) = Nip19Coordinate::from_bech32(stripped)
            && coordinate.kind == Kind::GitRepoAnnouncement
        {
            let mut values = vec!["u".to_owned(), RepoAddr::from(coordinate).to_string()];
            if let Some(relay) = relays.first() {
                values.push(relay.to_string());
            }
            return Some(values);
        }

        if let Ok(coordinate) = stripped.parse::<Coordinate>()
            && coordinate.kind == Kind::GitRepoAnnouncement
        {
            return Some(vec!["u".to_owned(), RepoAddr::from(coordinate).to_string()]);
        }

        Some(vec!["u".to_owned(), trimmed.to_owned()])
    }

    /// Shows the coordinate when parsed, otherwise the raw value.
    pub fn display(&self) -> String {
        match &self.addr {
            Some(addr) => addr.to_string(),
            None => self.raw.clone(),
        }
    }
}
