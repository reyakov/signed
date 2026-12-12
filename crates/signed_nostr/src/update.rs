use nostr_sdk::prelude::*;

#[derive(Debug, Clone)]
pub struct Update {
    pub kind: Kind,
    pub coordinate: Option<Coordinate>,
    pub identifier: Option<String>,
    pub author: PublicKey,
    /// Ids of the `e` and `E` tags.
    pub references: Vec<EventId>,
}

impl Update {
    pub fn from_event(event: &Event) -> Self {
        Self {
            kind: event.kind,
            coordinate: event.tags.coordinates().nth(0),
            identifier: event.tags.identifier(),
            author: event.pubkey,
            references: Self::references(event),
        }
    }

    fn references(event: &Event) -> Vec<EventId> {
        event
            .tags
            .iter()
            .filter(|tag| matches!(tag.kind(), "e" | "E"))
            .filter_map(|tag| tag.content().and_then(|hex| EventId::from_hex(hex).ok()))
            .collect()
    }
}
