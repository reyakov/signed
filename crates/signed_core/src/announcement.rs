use std::collections::HashSet;
use std::fmt;

use nostr::prelude::*;

use crate::RepoAddr;
use crate::upstream::Upstream;

/// Optional metadata included when publishing a repository announcement.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnnouncementOptions {
    pub web: Vec<Url>,
    pub hashtags: Vec<String>,
    pub upstream: Option<String>,
    pub maintainers: Vec<PublicKey>,
}

impl AnnouncementOptions {
    /// Returns deduplicated web URLs preserving insertion order.
    pub fn normalized_web(&self) -> Vec<Url> {
        let mut seen = HashSet::with_capacity(self.web.len());
        self.web
            .iter()
            .filter(|url| seen.insert(*url))
            .cloned()
            .collect()
    }

    /// Returns deduplicated maintainer public keys preserving insertion order.
    pub fn normalized_maintainers(&self) -> Vec<PublicKey> {
        let mut seen = HashSet::with_capacity(self.maintainers.len());
        self.maintainers
            .iter()
            .copied()
            .filter(|key| seen.insert(*key))
            .collect()
    }

    /// Trims whitespace and leading `#`, drops blanks, and deduplicates preserving order.
    pub fn normalized_hashtags(&self) -> Vec<String> {
        let mut seen = HashSet::with_capacity(self.hashtags.len());
        self.hashtags
            .iter()
            .map(|tag| tag.trim().trim_start_matches('#').trim())
            .filter(|tag| !tag.is_empty() && seen.insert(*tag))
            .map(str::to_owned)
            .collect()
    }

    /// Appends normalized `t` hashtag tags and an optional `u` upstream tag.
    pub fn apply_tags(&self, mut builder: EventBuilder) -> EventBuilder {
        for tag in self.normalized_hashtags() {
            builder = builder.tag(["t", tag.as_str()]);
        }

        if let Some(values) = self.upstream.as_deref().and_then(Upstream::to_tag_values) {
            builder = builder.tag(values);
        }

        builder
    }

    /// Parses comma- or whitespace-separated web URLs, deduplicating in order.
    pub fn parse_web_urls(input: &str) -> Result<Vec<Url>, String> {
        let mut urls = Vec::new();
        let mut seen = HashSet::new();

        for token in input
            .split(|character: char| character == ',' || character.is_whitespace())
            .filter(|token| !token.is_empty())
        {
            let url = Url::parse(token).map_err(|_| format!("`{token}` is not a valid web URL"))?;
            if seen.insert(url.clone()) {
                urls.push(url);
            }
        }

        Ok(urls)
    }

    /// Parses comma- or whitespace-separated hashtags, stripping leading `#` and deduplicating.
    pub fn parse_hashtags(input: &str) -> Vec<String> {
        let mut seen = HashSet::new();
        input
            .split(|character: char| character == ',' || character.is_whitespace())
            .map(|token| token.trim_start_matches('#'))
            .filter(|tag| !tag.is_empty() && seen.insert(*tag))
            .map(str::to_owned)
            .collect()
    }

    /// Parses comma- or whitespace-separated public keys, deduplicating in order.
    pub fn parse_maintainers(input: &str) -> Result<Vec<PublicKey>, String> {
        let mut keys = Vec::new();
        let mut seen = HashSet::new();

        for token in input
            .split(|character: char| character == ',' || character.is_whitespace())
            .filter(|token| !token.is_empty())
        {
            let key = PublicKey::parse(token)
                .map_err(|_| format!("`{token}` is not a valid public key"))?;

            if seen.insert(key) {
                keys.push(key);
            }
        }

        Ok(keys)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    pub event_id: EventId,
    pub id: String,
    pub owner: PublicKey,
    pub created_at: Timestamp,
    pub name: Option<String>,
    pub description: Option<String>,
    pub web: Vec<Url>,
    pub clone: Vec<Url>,
    pub relays: Vec<RelayUrl>,
    pub euc: Option<String>,
    pub maintainers: Vec<PublicKey>,
    pub upstream: Option<Upstream>,
    pub hashtags: Vec<String>,
    pub private: bool,
}

/// Why an event is not a repository announcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnouncementError {
    /// The event is not of kind 30617.
    UnexpectedKind(Kind),
    /// The event has no `d` tag.
    MissingIdentifier,
}

impl fmt::Display for AnnouncementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedKind(kind) => write!(f, "expected kind 30617, found {kind}"),
            Self::MissingIdentifier => write!(f, "repository announcement has no `d` tag"),
        }
    }
}

impl std::error::Error for AnnouncementError {}

impl Announcement {
    /// Lists forks of the base, the user's own first.
    pub fn forks_in<'a>(
        announcements: &'a [Announcement],
        base: &RepoAddr,
        base_euc: Option<&str>,
        user: Option<PublicKey>,
    ) -> Vec<&'a Announcement> {
        let (mut own, mut others) = (Vec::new(), Vec::new());
        for announcement in announcements {
            if announcement.clone.is_empty() || !announcement.is_fork_of(base, base_euc) {
                continue;
            }
            if Some(announcement.owner) == user {
                own.push(announcement);
            } else {
                others.push(announcement);
            }
        }
        own.into_iter().chain(others).collect()
    }

    /// Parses a kind 30617 event, rejecting other kinds and missing `d` tags.
    pub fn from_event(event: &Event) -> Result<Self, AnnouncementError> {
        if event.kind != Kind::GitRepoAnnouncement {
            return Err(AnnouncementError::UnexpectedKind(event.kind));
        }

        let id = event
            .tags
            .identifier()
            .ok_or(AnnouncementError::MissingIdentifier)?;

        let mut hashtags: Vec<String> = Vec::new();
        hashtags.extend(event.tags.hashtags().map(|t| t.to_string()));

        let mut name: Option<String> = None;
        let mut description: Option<String> = None;
        let mut web: Vec<Url> = Vec::new();
        let mut clone: Vec<Url> = Vec::new();
        let mut relays: Vec<RelayUrl> = Vec::new();
        let mut euc: Option<String> = None;
        let mut maintainers: Vec<PublicKey> = Vec::new();
        let mut upstream: Option<Upstream> = None;
        let mut private = false;

        for tag in event.tags.iter() {
            match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::Name(value)) => name = Some(value),
                Ok(Nip34Tag::Description(value)) => description = Some(value),
                Ok(Nip34Tag::Web(urls)) => web.extend(urls),
                Ok(Nip34Tag::Clone(urls)) => clone.extend(urls),
                Ok(Nip34Tag::Relays(urls)) => relays.extend(urls),
                Ok(Nip34Tag::EarliestUniqueCommitId(commit)) => euc = Some(commit.to_string()),
                Ok(Nip34Tag::Maintainers(keys)) => maintainers.extend(keys),
                _ => {}
            }

            if upstream.is_none() && tag.kind() == "u" {
                let raw = tag.content().unwrap_or_default();
                if !raw.is_empty() {
                    upstream = Some(Upstream::parse(raw));
                }
            }

            if tag.len() == 2 && tag.kind() == "private" && tag.content() == Some("true") {
                private = true;
            }
        }

        Ok(Self {
            event_id: event.id,
            owner: event.pubkey,
            created_at: event.created_at,
            id,
            name,
            description,
            web,
            clone,
            relays,
            euc,
            maintainers,
            upstream,
            hashtags,
            private,
        })
    }

    /// Returns the owner and identifier as a repository address.
    pub fn addr(&self) -> RepoAddr {
        RepoAddr::new(self.owner, self.id.clone())
    }

    /// Matches a `u` tag pointing at the base or a shared earliest unique commit.
    pub fn is_fork_of(&self, base: &RepoAddr, base_euc: Option<&str>) -> bool {
        if self.addr() == *base {
            return false;
        }

        if self.upstream.as_ref().and_then(|u| u.addr.as_ref()) == Some(base) {
            return true;
        }

        base_euc.is_some_and(|euc| self.euc.as_deref() == Some(euc))
    }

    /// Returns the trimmed description, defaulting to "No description" when blank.
    pub fn description(&self) -> &str {
        self.description
            .as_deref()
            .map(str::trim)
            .filter(|description| !description.is_empty())
            .unwrap_or("No description")
    }

    /// Adds the owner to the maintainers unless a `u` tag marks this a subordinate fork.
    pub fn effective_maintainers(&self) -> Vec<PublicKey> {
        let mut maintainers = self.maintainers.clone();
        if self.upstream.is_none() && !maintainers.contains(&self.owner) {
            maintainers.push(self.owner);
        }
        maintainers
    }

    /// Whether `user` is the owner or a listed NIP-34 maintainer and may push or author state events.
    pub fn can_push(&self, user: &PublicKey) -> bool {
        self.owner == *user || self.maintainers.contains(user)
    }

    /// Public keys authorized to author `Kind::RepoState` events: the owner plus listed maintainers, deduplicated.
    pub fn push_authors(&self) -> Vec<PublicKey> {
        let mut authors = vec![self.owner];
        for maintainer in &self.maintainers {
            if !authors.contains(maintainer) {
                authors.push(*maintainer);
            }
        }
        authors
    }

    /// Matches `Kind::RepoState` events authored by the owner or any listed maintainer.
    pub fn state_filter(&self) -> Filter {
        self.addr().state_filter_for(self.push_authors())
    }

    /// Returns whether this announcement or any recursive same-id maintainer announcement is private.
    pub fn is_effectively_private(&self, announcements: &[Announcement]) -> bool {
        if self.private {
            return true;
        }

        let mut visited = HashSet::from([self.owner]);
        let mut stack = self.maintainers.clone();

        while let Some(maintainer) = stack.pop() {
            if !visited.insert(maintainer) {
                continue;
            }

            for candidate in announcements.iter().filter(|announcement| {
                announcement.id == self.id && announcement.owner == maintainer
            }) {
                if candidate.private {
                    return true;
                }
                stack.extend(candidate.maintainers.iter().copied());
            }
        }

        false
    }

    /// Propagates `private = true` across announcements whose recursive maintainer set marks them private.
    pub fn apply_recursive_privacy(announcements: &mut [Announcement]) {
        let effective: Vec<bool> = announcements
            .iter()
            .map(|announcement| announcement.is_effectively_private(announcements))
            .collect();

        for (announcement, is_private) in announcements.iter_mut().zip(effective) {
            if is_private {
                announcement.private = true;
            }
        }
    }

    /// Returns deduplicated `git clone` commands for the advertised URLs.
    pub fn clone_urls(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        self.clone
            .iter()
            .map(|url| format!("git clone {url}"))
            .filter(|command| seen.insert(command.clone()))
            .collect()
    }
}
