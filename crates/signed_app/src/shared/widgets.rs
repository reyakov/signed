use gpui::IntoElement;
use nostr::prelude::Event;
use signed_core::RepoStatus;
use ui::badge::{Badge, BadgeVariant};
use ui::common::Sizable;
use ui::icons::{Icon, IconRole};
use ui::tooltip::Tooltip;

/// Root events counted by their resolved status.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StatusCounts {
    pub(crate) total: usize,
    pub(crate) open: usize,
    pub(crate) closed: usize,
    pub(crate) draft: usize,
    pub(crate) applied: usize,
}

impl StatusCounts {
    fn record(&mut self, status: RepoStatus) {
        self.total += 1;
        match status {
            RepoStatus::Open => self.open += 1,
            RepoStatus::Closed => self.closed += 1,
            RepoStatus::Draft => self.draft += 1,
            RepoStatus::Applied => self.applied += 1,
        }
    }

    /// Indices of `roots` whose status `keep` accepts, counting every root's status.
    pub(crate) fn filter<'a>(
        roots: impl IntoIterator<Item = &'a Event>,
        status_of: impl Fn(&Event) -> RepoStatus,
        keep: impl Fn(RepoStatus) -> bool,
    ) -> (Vec<usize>, Self) {
        let mut counts = Self::default();

        let visible = roots
            .into_iter()
            .enumerate()
            .filter_map(|(index, root)| {
                let status = status_of(root);
                counts.record(status);
                keep(status).then_some(index)
            })
            .collect();

        (visible, counts)
    }
}

/// Distinguishes issue and pull-request terminology for NIP-34 statuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusTarget {
    Issue,
    PullRequest,
}

/// One status transition offered by an issue or pull-request header menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StatusAction {
    pub(crate) status: RepoStatus,
    pub(crate) label: &'static str,
    pub(crate) icon: IconRole,
}

impl StatusTarget {
    /// The status pill shown on issue and pull-request rows and headers.
    pub(crate) fn badge(self, status: RepoStatus) -> impl IntoElement {
        let (label, variant, icon) = match (self, status) {
            (Self::Issue, RepoStatus::Open) => {
                ("Open", BadgeVariant::Neutral, IconRole::GitIssueOngoing)
            }
            (Self::Issue, RepoStatus::Closed) => {
                ("Closed", BadgeVariant::Danger, IconRole::GitIssueClosed)
            }
            (Self::Issue, RepoStatus::Draft) => {
                ("Draft", BadgeVariant::Warning, IconRole::GitIssueOngoing)
            }
            (Self::Issue, RepoStatus::Applied) => {
                ("Resolved", BadgeVariant::Success, IconRole::GitIssueDone)
            }
            (Self::PullRequest, RepoStatus::Open) => {
                ("Open", BadgeVariant::Neutral, IconRole::GitPullRequest)
            }
            (Self::PullRequest, RepoStatus::Closed) => (
                "Closed",
                BadgeVariant::Danger,
                IconRole::GitPullRequestClosed,
            ),
            (Self::PullRequest, RepoStatus::Draft) => (
                "Draft",
                BadgeVariant::Warning,
                IconRole::GitPullRequestDraft,
            ),
            (Self::PullRequest, RepoStatus::Applied) => (
                "Applied",
                BadgeVariant::Success,
                IconRole::GitPullRequestMerged,
            ),
        };

        Badge::new(format!("status-{label}"), label)
            .variant(variant)
            .icon(Icon::named(icon))
            .tooltip(Tooltip::text(label))
            .small()
    }

    /// Primary button action and secondary dropdown menu items for transitioning from `current`.
    pub(crate) fn actions(self, current: RepoStatus) -> (StatusAction, &'static [StatusAction]) {
        const CLOSE_ISSUE: StatusAction = StatusAction {
            status: RepoStatus::Closed,
            label: "Close issue",
            icon: IconRole::GitIssueClosed,
        };
        const REOPEN_ISSUE: StatusAction = StatusAction {
            status: RepoStatus::Open,
            label: "Reopen issue",
            icon: IconRole::GitIssueOngoing,
        };
        const RESOLVE_ISSUE: StatusAction = StatusAction {
            status: RepoStatus::Applied,
            label: "Mark as resolved",
            icon: IconRole::GitIssueDone,
        };

        const CLOSE_PR: StatusAction = StatusAction {
            status: RepoStatus::Closed,
            label: "Close",
            icon: IconRole::GitPullRequestClosed,
        };
        const CLOSE_PR_MENU: StatusAction = StatusAction {
            status: RepoStatus::Closed,
            label: "Close pull request",
            icon: IconRole::GitPullRequestClosed,
        };
        const REOPEN_PR: StatusAction = StatusAction {
            status: RepoStatus::Open,
            label: "Reopen",
            icon: IconRole::GitPullRequest,
        };
        const READY_PR: StatusAction = StatusAction {
            status: RepoStatus::Open,
            label: "Ready for review",
            icon: IconRole::GitPullRequest,
        };
        const APPLY_PR: StatusAction = StatusAction {
            status: RepoStatus::Applied,
            label: "Mark as applied",
            icon: IconRole::GitPullRequestMerged,
        };
        const DRAFT_PR: StatusAction = StatusAction {
            status: RepoStatus::Draft,
            label: "Convert to draft",
            icon: IconRole::GitPullRequestDraft,
        };

        const ISSUE_OPEN_MENU: &[StatusAction] = &[RESOLVE_ISSUE];
        const ISSUE_CLOSED_MENU: &[StatusAction] = &[RESOLVE_ISSUE];
        const ISSUE_APPLIED_MENU: &[StatusAction] = &[CLOSE_ISSUE];
        const ISSUE_DRAFT_MENU: &[StatusAction] = &[RESOLVE_ISSUE, CLOSE_ISSUE];

        const PR_OPEN_MENU: &[StatusAction] = &[APPLY_PR, DRAFT_PR];
        const PR_DRAFT_MENU: &[StatusAction] = &[APPLY_PR, CLOSE_PR_MENU];
        const PR_CLOSED_MENU: &[StatusAction] = &[APPLY_PR, DRAFT_PR];
        const PR_APPLIED_MENU: &[StatusAction] = &[CLOSE_PR_MENU, DRAFT_PR];

        match (self, current) {
            (Self::Issue, RepoStatus::Open) => (CLOSE_ISSUE, ISSUE_OPEN_MENU),
            (Self::Issue, RepoStatus::Closed) => (REOPEN_ISSUE, ISSUE_CLOSED_MENU),
            (Self::Issue, RepoStatus::Applied) => (REOPEN_ISSUE, ISSUE_APPLIED_MENU),
            (Self::Issue, RepoStatus::Draft) => (REOPEN_ISSUE, ISSUE_DRAFT_MENU),
            (Self::PullRequest, RepoStatus::Open) => (CLOSE_PR, PR_OPEN_MENU),
            (Self::PullRequest, RepoStatus::Draft) => (READY_PR, PR_DRAFT_MENU),
            (Self::PullRequest, RepoStatus::Closed) => (REOPEN_PR, PR_CLOSED_MENU),
            (Self::PullRequest, RepoStatus::Applied) => (REOPEN_PR, PR_APPLIED_MENU),
        }
    }

    /// Confirmation toast text after changing status from `previous` to `next`.
    pub(crate) fn updated_toast(self, previous: RepoStatus, next: RepoStatus) -> &'static str {
        match (self, previous, next) {
            (Self::Issue, _, RepoStatus::Open) => "Issue reopened",
            (Self::Issue, _, RepoStatus::Closed) => "Issue closed",
            (Self::Issue, _, RepoStatus::Applied) => "Issue marked as resolved",
            (Self::Issue, _, RepoStatus::Draft) => "Issue marked as draft",
            (Self::PullRequest, RepoStatus::Draft, RepoStatus::Open) => {
                "Pull request marked ready for review"
            }
            (Self::PullRequest, _, RepoStatus::Open) => "Pull request reopened",
            (Self::PullRequest, _, RepoStatus::Closed) => "Pull request closed",
            (Self::PullRequest, _, RepoStatus::Applied) => "Pull request marked as applied",
            (Self::PullRequest, _, RepoStatus::Draft) => "Pull request converted to draft",
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use nostr::event::FinalizeEvent as _;
    use nostr::prelude::{EventBuilder, Keys, Kind};
    use signed_core::RepoStatus;

    use super::{StatusCounts, StatusTarget};
    use crate::issues::helpers::IssueFilter;

    #[test]
    fn status_target_actions_cover_expected_transitions() {
        let cases = [
            (
                StatusTarget::Issue,
                RepoStatus::Open,
                RepoStatus::Closed,
                "Close issue",
                &[RepoStatus::Applied][..],
            ),
            (
                StatusTarget::Issue,
                RepoStatus::Closed,
                RepoStatus::Open,
                "Reopen issue",
                &[RepoStatus::Applied][..],
            ),
            (
                StatusTarget::Issue,
                RepoStatus::Applied,
                RepoStatus::Open,
                "Reopen issue",
                &[RepoStatus::Closed][..],
            ),
            (
                StatusTarget::Issue,
                RepoStatus::Draft,
                RepoStatus::Open,
                "Reopen issue",
                &[RepoStatus::Applied, RepoStatus::Closed][..],
            ),
            (
                StatusTarget::PullRequest,
                RepoStatus::Open,
                RepoStatus::Closed,
                "Close",
                &[RepoStatus::Applied, RepoStatus::Draft][..],
            ),
            (
                StatusTarget::PullRequest,
                RepoStatus::Draft,
                RepoStatus::Open,
                "Ready for review",
                &[RepoStatus::Applied, RepoStatus::Closed][..],
            ),
            (
                StatusTarget::PullRequest,
                RepoStatus::Closed,
                RepoStatus::Open,
                "Reopen",
                &[RepoStatus::Applied, RepoStatus::Draft][..],
            ),
            (
                StatusTarget::PullRequest,
                RepoStatus::Applied,
                RepoStatus::Open,
                "Reopen",
                &[RepoStatus::Closed, RepoStatus::Draft][..],
            ),
        ];

        for (target, current, expected_primary, expected_label, expected_menu) in cases {
            let (primary, menu) = target.actions(current);
            assert_eq!(primary.status, expected_primary);
            assert_eq!(primary.label, expected_label);

            let menu_statuses: Vec<RepoStatus> = menu.iter().map(|action| action.status).collect();
            assert_eq!(menu_statuses, expected_menu);

            let mut seen = HashSet::new();
            for status in std::iter::once(primary.status).chain(menu_statuses) {
                assert_ne!(status, current);
                assert!(seen.insert(status));
            }
        }
    }

    #[test]
    fn status_target_updated_toast_copy() {
        assert_eq!(
            StatusTarget::Issue.updated_toast(RepoStatus::Closed, RepoStatus::Open),
            "Issue reopened"
        );
        assert_eq!(
            StatusTarget::Issue.updated_toast(RepoStatus::Open, RepoStatus::Closed),
            "Issue closed"
        );
        assert_eq!(
            StatusTarget::Issue.updated_toast(RepoStatus::Open, RepoStatus::Applied),
            "Issue marked as resolved"
        );
        assert_eq!(
            StatusTarget::Issue.updated_toast(RepoStatus::Open, RepoStatus::Draft),
            "Issue marked as draft"
        );
        assert_eq!(
            StatusTarget::PullRequest.updated_toast(RepoStatus::Draft, RepoStatus::Open),
            "Pull request marked ready for review"
        );
        assert_eq!(
            StatusTarget::PullRequest.updated_toast(RepoStatus::Closed, RepoStatus::Open),
            "Pull request reopened"
        );
        assert_eq!(
            StatusTarget::PullRequest.updated_toast(RepoStatus::Applied, RepoStatus::Open),
            "Pull request reopened"
        );
        assert_eq!(
            StatusTarget::PullRequest.updated_toast(RepoStatus::Open, RepoStatus::Closed),
            "Pull request closed"
        );
        assert_eq!(
            StatusTarget::PullRequest.updated_toast(RepoStatus::Open, RepoStatus::Applied),
            "Pull request marked as applied"
        );
        assert_eq!(
            StatusTarget::PullRequest.updated_toast(RepoStatus::Open, RepoStatus::Draft),
            "Pull request converted to draft"
        );
    }

    #[test]
    fn issue_closed_filter_count_matches_closed_and_resolved() {
        let keys = Keys::generate();
        let statuses = [
            RepoStatus::Open,
            RepoStatus::Closed,
            RepoStatus::Applied,
            RepoStatus::Draft,
        ];
        let issues: Vec<_> = statuses
            .iter()
            .enumerate()
            .map(|(index, _)| {
                EventBuilder::new(Kind::GitIssue)
                    .content(format!("issue {index}"))
                    .finalize(&keys)
                    .expect("sign issue")
            })
            .collect();

        let (visible, counts) = StatusCounts::filter(
            &issues,
            |issue| {
                let index = issues
                    .iter()
                    .position(|candidate| candidate.id == issue.id)
                    .expect("known issue");
                statuses[index]
            },
            |status| IssueFilter::Closed.matches(status),
        );

        assert_eq!(
            counts,
            StatusCounts {
                total: 4,
                open: 1,
                closed: 1,
                draft: 1,
                applied: 1,
            }
        );
        assert_eq!(visible, vec![1, 2]);
        assert_eq!(visible.len(), counts.closed + counts.applied);
    }
}
