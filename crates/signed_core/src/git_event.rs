use std::collections::HashSet;

use nostr::prelude::*;

pub trait GitEvent {
    /// Returns the NIP-34 subject or the first non-empty content line.
    fn activity_subject(&self) -> String;

    /// Returns the current commit id.
    fn current_commit(&self) -> Option<String>;

    /// Returns the merge base commit id.
    fn merge_base(&self) -> Option<String>;

    /// Returns the advertised clone URLs.
    fn clone_urls(&self) -> Option<Vec<Url>>;

    /// Returns the branch name.
    fn branch_name(&self) -> Option<String>;

    /// Returns whether the event is git activity.
    fn is_git_activity(&self) -> bool;

    /// Reads the `merge-commit` tag, then every `applied-as-commits` tag.
    fn applied_commits(&self) -> Vec<String>;

    /// Returns deduplicated NIP-34 labels (`t` tags), excluding patch revision markers on patches.
    fn labels(&self) -> Vec<String>;
}

impl GitEvent for Event {
    /// Reads the subject tag, then the first content line, then "Untitled".
    fn activity_subject(&self) -> String {
        let subject = self
            .tags
            .iter()
            .find_map(|tag| match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::Subject(subject)) => Some(subject),
                _ => None,
            });

        subject
            .or_else(|| {
                self.content
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(|value| value.to_string())
            })
            .unwrap_or("Untitled".to_string())
    }

    /// Reads the `commit` tag.
    fn current_commit(&self) -> Option<String> {
        self.tags
            .iter()
            .find_map(|tag| match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::CurrentCommit(commit)) => Some(commit.to_string()),
                _ => None,
            })
    }

    /// Reads the `merge-base` tag.
    fn merge_base(&self) -> Option<String> {
        self.tags
            .iter()
            .find_map(|tag| match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::MergeBase(commit)) => Some(commit.to_string()),
                _ => None,
            })
    }

    /// Reads the `clone` tag.
    fn clone_urls(&self) -> Option<Vec<Url>> {
        self.tags
            .iter()
            .find_map(|tag| match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::Clone(urls)) => Some(urls),
                _ => None,
            })
    }

    /// Reads the `branch-name` tag.
    fn branch_name(&self) -> Option<String> {
        self.tags
            .iter()
            .find_map(|tag| match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::BranchName(name)) => Some(name),
                _ => None,
            })
    }

    /// Classifies git issue, patch, pull request, comment, and status kinds.
    fn is_git_activity(&self) -> bool {
        match self.kind {
            Kind::GitIssue | Kind::GitPatch | Kind::GitPullRequest => true,
            Kind::Comment => crate::Filters::is_git_comment(self),
            Kind::GitStatusOpen
            | Kind::GitStatusApplied
            | Kind::GitStatusClosed
            | Kind::GitStatusDraft => crate::Filters::is_git_status(self),
            _ => false,
        }
    }

    fn applied_commits(&self) -> Vec<String> {
        let mut commits: Vec<String> = self
            .tags
            .iter()
            .filter_map(|tag| match Nip34Tag::parse(tag.iter()) {
                Ok(Nip34Tag::MergeCommit(commit)) => Some(commit.to_string()),
                _ => None,
            })
            .collect();

        commits.extend(
            self.tags
                .iter()
                .filter_map(|tag| match Nip34Tag::parse(tag.iter()) {
                    Ok(Nip34Tag::AppliedAsCommits(applied)) => {
                        Some(applied.iter().map(ToString::to_string).collect::<Vec<_>>())
                    }
                    _ => None,
                })
                .flatten(),
        );

        commits
    }

    fn labels(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut labels = Vec::new();

        for raw in self.tags.hashtags() {
            let label = raw.trim();

            if label.is_empty() {
                continue;
            }

            if self.kind == Kind::GitPatch && matches!(label, "root" | "root-revision") {
                continue;
            }

            if seen.insert(label.to_owned()) {
                labels.push(label.to_owned());
            }
        }

        labels
    }
}
