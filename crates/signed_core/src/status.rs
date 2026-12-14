use nostr::prelude::*;

use crate::RepoAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RepoStatus {
    Open,
    Applied,
    Closed,
    Draft,
}

impl RepoStatus {
    pub fn from_kind(kind: Kind) -> Option<Self> {
        match kind {
            Kind::GitStatusOpen => Some(Self::Open),
            Kind::GitStatusApplied => Some(Self::Applied),
            Kind::GitStatusClosed => Some(Self::Closed),
            Kind::GitStatusDraft => Some(Self::Draft),
            _ => None,
        }
    }

    pub fn kind(self) -> Kind {
        match self {
            Self::Open => Kind::GitStatusOpen,
            Self::Applied => Kind::GitStatusApplied,
            Self::Closed => Kind::GitStatusClosed,
            Self::Draft => Kind::GitStatusDraft,
        }
    }

    /// Returns the newest status event from the root author or a maintainer, which sets the root's status.
    pub fn latest<'a, I>(
        status_events: I,
        root_author: &PublicKey,
        maintainers: &[PublicKey],
    ) -> Option<&'a Event>
    where
        I: IntoIterator<Item = &'a Event>,
    {
        status_events
            .into_iter()
            .filter(|e| Self::from_kind(e.kind).is_some())
            .filter(|e| &e.pubkey == root_author || maintainers.contains(&e.pubkey))
            .max_by(|left, right| {
                left.created_at
                    .cmp(&right.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            })
    }

    /// Returns the status event for `root`; an Applied status names `applied_commits`, oldest first.
    pub fn event_builder(
        self,
        root: &Event,
        repository: &RepoAddr,
        applied_commits: &[Sha1Hash],
    ) -> EventBuilder {
        let mut builder = EventBuilder::new(self.kind())
            .tag(["e", &root.id.to_hex(), "", "root"])
            .tag(Nip01Tag::public_key(repository.public_key()))
            .tag(Nip01Tag::public_key(root.pubkey))
            .tag(Nip01Tag::coordinate(repository.clone().into()));

        if self == Self::Applied && !applied_commits.is_empty() {
            builder = builder.tag(Nip34Tag::AppliedAsCommits(applied_commits.to_vec()));
        }

        builder
    }
}
