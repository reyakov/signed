use std::collections::{HashMap, HashSet};

use nostr::prelude::*;

pub struct Deletions {
    ids: HashSet<(EventId, PublicKey)>,
    /// The newest cutoff among the deletions of each coordinate.
    coords: HashMap<(Coordinate, PublicKey), Timestamp>,
    /// The newest cutoff among each author's vanish requests.
    vanished: HashMap<PublicKey, Timestamp>,
}

impl Deletions {
    /// Builds a [`Deletions`] instance from a collection of events.
    pub fn from_events<E>(events: E) -> Self
    where
        E: IntoIterator<Item = Event>,
    {
        let mut ids = HashSet::new();
        let mut coords: HashMap<(Coordinate, PublicKey), Timestamp> = HashMap::new();
        let mut vanished: HashMap<PublicKey, Timestamp> = HashMap::new();

        for event in events {
            if event.kind == Kind::EventDeletion {
                ids.extend(event.tags.event_ids().map(|id| (id, event.pubkey)));
                for coordinate in event.tags.coordinates() {
                    coords
                        .entry((coordinate, event.pubkey))
                        .and_modify(|cutoff| *cutoff = (*cutoff).max(event.created_at))
                        .or_insert(event.created_at);
                }
            } else if event.kind == Kind::RequestToVanish {
                vanished
                    .entry(event.pubkey)
                    .and_modify(|cutoff| *cutoff = (*cutoff).max(event.created_at))
                    .or_insert(event.created_at);
            }
        }

        Self {
            ids,
            coords,
            vanished,
        }
    }

    /// Returns whether the given event is deleted.
    pub fn is_deleted(&self, event: &Event) -> bool {
        if self
            .vanished
            .get(&event.pubkey)
            .is_some_and(|cutoff| event.created_at <= *cutoff)
        {
            return true;
        }

        if self.ids.contains(&(event.id, event.pubkey)) {
            return true;
        }

        if event.kind.is_addressable()
            && let Some(identifier) = event.tags.identifier()
        {
            let coordinate = Coordinate::new(event.kind, event.pubkey).identifier(identifier);
            return self
                .coords
                .get(&(coordinate, event.pubkey))
                .is_some_and(|cutoff| event.created_at <= *cutoff);
        }

        false
    }
}
