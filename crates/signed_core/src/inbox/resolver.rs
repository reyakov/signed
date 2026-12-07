use std::collections::HashSet;

use nostr::prelude::*;

pub struct ThreadResolver<'a, L: ?Sized> {
    lookup: &'a L,
}

impl<'a, L> ThreadResolver<'a, L>
where
    L: Fn(EventId) -> Option<Event> + ?Sized,
{
    /// Creates a resolver over the given event lookup.
    pub fn new(lookup: &'a L) -> Self {
        Self { lookup }
    }

    /// Maps a git event kind to the thread root it notifies about.
    pub fn notification_root(&self, event: &Event) -> Option<EventId> {
        match event.kind {
            Kind::GitIssue | Kind::GitPullRequest => Some(event.id),
            Kind::GitPatch => Some(match self.first_tag_id(event, "e") {
                Some(parent) => self.resolve_thread_root(parent),
                None => event.id,
            }),
            Kind::Comment => match nip22::extract_root(event) {
                Some(CommentTarget::Event { id, .. }) => Some(self.resolve_thread_root(id)),
                _ => None,
            },
            Kind::GitPullRequestUpdate => self
                .first_tag_id(event, "E")
                .map(|root| self.resolve_thread_root(root)),
            Kind::GitStatusOpen
            | Kind::GitStatusApplied
            | Kind::GitStatusClosed
            | Kind::GitStatusDraft => event
                .tags
                .iter()
                .find_map(|tag| self.e_tag_with_marker(tag, "root"))
                .or_else(|| self.first_tag_id(event, "e"))
                .map(|root| self.resolve_thread_root(root)),
            _ => None,
        }
    }

    /// Follows parent pointers until a git issue or pull request root is reached.
    pub fn resolve_thread_root(&self, id: EventId) -> EventId {
        let mut seen = HashSet::new();
        let mut root = id;

        loop {
            if !seen.insert(root) {
                return id;
            }

            let Some(event) = (self.lookup)(root) else {
                return root;
            };

            if matches!(event.kind, Kind::GitIssue | Kind::GitPullRequest) {
                return root;
            }

            match self.parent_id(&event) {
                Some(parent) => root = parent,
                None => return root,
            }
        }
    }

    /// Mirrors gitworkshop's `getParentId` parent resolution.
    fn parent_id(&self, event: &Event) -> Option<EventId> {
        for marker in ["reply", "root"] {
            if let Some(id) = event
                .tags
                .iter()
                .find_map(|tag| self.e_tag_with_marker(tag, marker))
            {
                return Some(id);
            }
        }

        if let Some(id) = event.tags.iter().find_map(|tag| {
            if tag.kind() != "e" {
                return None;
            }

            let is_mention = tag.len() == 4 && tag.get(3) == Some("mention");

            if is_mention {
                return None;
            }

            tag.content()
                .and_then(|content| EventId::from_hex(content).ok())
        }) {
            return Some(id);
        }

        self.first_tag_id(event, "E")
    }

    /// Reads the first event id from tags of the given kind.
    fn first_tag_id(&self, event: &Event, name: &str) -> Option<EventId> {
        event.tags.iter().find_map(|tag| {
            if tag.kind() != name {
                return None;
            }
            tag.content()
                .and_then(|content| EventId::from_hex(content).ok())
        })
    }

    /// Parses a four-value `e` tag carrying the given marker.
    fn e_tag_with_marker(&self, tag: TagRef<'_>, marker: &str) -> Option<EventId> {
        if tag.kind() != "e" || tag.len() != 4 || tag.get(3) != Some(marker) {
            return None;
        }

        tag.content()
            .and_then(|content| EventId::from_hex(content).ok())
    }
}
