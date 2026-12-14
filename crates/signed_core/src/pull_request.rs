use std::collections::HashSet;

use nostr::prelude::*;

use crate::git_event::GitEvent;

pub struct PullRequest<'a>(pub &'a Event);

impl<'a> PullRequest<'a> {
    /// Wraps a pull request root event.
    pub fn new(event: &'a Event) -> Self {
        Self(event)
    }

    /// Trims whitespace and leading `#`, drops blanks, and deduplicates preserving order and case.
    pub fn normalize_labels<I, S>(labels: I) -> Vec<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut seen = HashSet::new();
        let mut normalized = Vec::new();

        for item in labels {
            let label = item.as_ref().trim().trim_start_matches('#').trim();

            if label.is_empty() {
                continue;
            }

            if seen.insert(label.to_owned()) {
                normalized.push(label.to_owned());
            }
        }

        normalized
    }

    /// Parses comma-separated PR labels, stripping optional leading `#` and deduplicating.
    pub fn parse_labels(input: &str) -> Vec<String> {
        Self::normalize_labels(input.split(','))
    }

    fn is_root_revision(event: &Event) -> bool {
        event
            .tags
            .iter()
            .any(|tag| tag.kind() == "t" && tag.content() == Some("root-revision"))
    }

    /// Returns the ordered patch series for `tip`, found via the root reference or the tip commit.
    pub fn patches_for_tip(
        &self,
        tip: Option<&str>,
        patches: impl IntoIterator<Item = &'a Event>,
    ) -> Vec<&'a Event> {
        let pr = self.0;
        let patches: Vec<&'a Event> = patches.into_iter().collect();

        if let Some(root_id) = pr.tags.event_ids().next()
            && let Some(root) = patches.iter().find(|patch| patch.id == root_id)
        {
            let root = *root;
            let mut known_roots = vec![root.id];
            let mut revisions: Vec<&'a Event> = Vec::new();

            loop {
                let mut added = false;
                for &patch in &patches {
                    if patch.pubkey == pr.pubkey
                        && Self::is_root_revision(patch)
                        && !known_roots.contains(&patch.id)
                        && patch.tags.event_ids().any(|id| known_roots.contains(&id))
                    {
                        known_roots.push(patch.id);
                        revisions.push(patch);
                        added = true;
                    }
                }
                if !added {
                    break;
                }
            }

            let start = revisions
                .into_iter()
                .max_by_key(|patch| (patch.created_at, patch.id))
                .unwrap_or(root);

            let mut series = vec![start];
            let mut tail = start;

            loop {
                let next = patches
                    .iter()
                    .filter(|patch| !series.contains(patch))
                    .filter(|patch| !Self::is_root_revision(patch))
                    .filter(|patch| patch.tags.event_ids().any(|id| id == tail.id))
                    .max_by_key(|patch| patch.created_at)
                    .copied();

                let Some(next) = next else {
                    break;
                };

                series.push(next);
                tail = next;
            }

            return series;
        }

        let Some(tip) = tip else {
            return Vec::new();
        };

        let Some(last) = patches
            .iter()
            .filter(|patch| {
                patch
                    .tags
                    .iter()
                    .any(|tag| match Nip34Tag::parse(tag.iter()) {
                        Ok(Nip34Tag::Commit(c) | Nip34Tag::Reference(c)) => c.to_string() == tip,
                        _ => false,
                    })
            })
            .max_by_key(|patch| patch.created_at)
            .copied()
        else {
            return Vec::new();
        };

        let mut series = vec![last];
        let mut tail = last;

        loop {
            if Self::is_root_revision(tail) {
                break;
            }

            let Some(prev_id) = tail.tags.event_ids().next() else {
                break;
            };

            let Some(prev) = patches
                .iter()
                .find(|patch| patch.id == prev_id && !series.contains(patch))
                .copied()
            else {
                break;
            };

            series.push(prev);
            tail = prev;
        }

        series.reverse();
        series
    }

    /// Returns the ordered patch series, found via the root reference or the tip commit.
    pub fn patches(&self, patches: impl IntoIterator<Item = &'a Event>) -> Vec<&'a Event> {
        self.patches_for_tip(self.0.current_commit().as_deref(), patches)
    }

    /// Joins the patch series for `tip` with newlines, falling back to the event content.
    pub fn patch_for_tip(
        &self,
        tip: Option<&str>,
        patches: impl IntoIterator<Item = &'a Event>,
    ) -> String {
        let series = self.patches_for_tip(tip, patches);

        if series.is_empty() {
            return self.0.content.clone();
        }

        series
            .iter()
            .map(|patch| patch.content.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Joins the patch series with newlines, falling back to the event content.
    pub fn patch(&self, patches: impl IntoIterator<Item = &'a Event>) -> String {
        self.patch_for_tip(self.0.current_commit().as_deref(), patches)
    }

    /// Returns the root author's newest update, since only the author may move the tip.
    pub fn latest_update(
        events: impl Iterator<Item = &'a Event>,
        root: &Event,
    ) -> Option<&'a Event> {
        let root_hex = root.id.to_hex();
        events
            .filter(|e| e.kind == Kind::GitPullRequestUpdate)
            .filter(|e| e.pubkey == root.pubkey)
            .filter(|e| {
                e.tags
                    .iter()
                    .any(|t| t.kind() == "E" && t.content() == Some(root_hex.as_str()))
            })
            .max_by_key(|e| e.created_at)
    }
}
