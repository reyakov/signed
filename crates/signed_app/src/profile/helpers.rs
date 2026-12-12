use std::collections::HashSet;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, ElementId, InteractiveElement as _, IntoElement, ParentElement as _, RenderOnce,
    SharedString, StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div,
};
use nostr::prelude::{Event, Kind, PublicKey, Timestamp};
use signed_core::{Announcement, Deletions, GitEvent, RepoAddr};
use signed_state::RepoListStore;
use ui::badge::Badge;
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::icons::{Icon, IconRole};
use ui::theme::ActiveTheme as _;
use utils::relative_time;

use crate::app::AppRoot;
use crate::shared::labels::AnnouncementExt as _;
use crate::shared::log_dropped;

/// One announced repository, prepared for its row.
#[derive(Clone)]
pub(super) struct RepositoryItem {
    pub(super) announcement: Announcement,
    pub(super) name: SharedString,
    pub(super) description: Option<SharedString>,
    pub(super) activity: Option<SharedString>,
}

/// The repositories `author` announced, with their last activity label.
pub(super) fn repository_items(
    store: &RepoListStore,
    author: &PublicKey,
    include_private: bool,
) -> Vec<RepositoryItem> {
    store
        .announcements_of(author)
        .into_iter()
        .filter(|announcement| include_private || !announcement.private)
        .map(|announcement| {
            let description = announcement
                .description
                .as_deref()
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(SharedString::from);

            let activity = store
                .last_activity
                .get(&announcement.addr())
                .copied()
                .map(relative_time)
                .map(|label| SharedString::from(format!("Updated {label}")));

            RepositoryItem {
                name: announcement.display_name(),
                announcement,
                description,
                activity,
            }
        })
        .collect()
}

/// One repository card in the profile's repository list.
#[derive(IntoElement)]
pub(super) struct RepositoryRow {
    item: RepositoryItem,
    workspace: WeakEntity<AppRoot>,
}

impl RepositoryRow {
    pub(super) fn new(item: &RepositoryItem, workspace: &WeakEntity<AppRoot>) -> Self {
        Self {
            item: item.clone(),
            workspace: workspace.clone(),
        }
    }
}

impl RenderOnce for RepositoryRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let announcement = self.item.announcement;

        v_flex()
            .id((
                ElementId::from("profile-repo"),
                SharedString::from(announcement.event_id.to_hex()),
            ))
            .w_full()
            .p_4()
            .gap_1()
            .rounded(cx.theme().radius.control)
            .border_1()
            .border_color(cx.theme().colors.border)
            .hover(|this| this.bg(cx.theme().colors.muted_hover))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_3()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .font_semibold()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(self.item.name),
                            )
                            .when(announcement.private, |row| {
                                row.child(
                                    Badge::new(
                                        (
                                            ElementId::from("profile-repo-private"),
                                            SharedString::from(announcement.event_id.to_hex()),
                                        ),
                                        "Private",
                                    )
                                    .icon(Icon::named(IconRole::Lock))
                                    .xsmall(),
                                )
                            }),
                    )
                    .when_some(self.item.activity, |this, activity| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(cx.theme().colors.muted_foreground)
                                .child(activity),
                        )
                    }),
            )
            .when_some(self.item.description, |this, description| {
                this.child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .line_clamp(2)
                        .child(description),
                )
            })
            .on_click(move |_, window, cx| {
                let result = self.workspace.update(cx, |root, cx| {
                    root.open_repo_panel(&announcement.addr(), Some(&announcement), window, cx);
                });
                log_dropped(result);
            })
    }
}

/// One authored activity event, prepared for its row.
#[derive(Clone)]
pub(super) struct ActivityItem {
    pub(super) id: SharedString,
    pub(super) kind: Kind,
    pub(super) subject: SharedString,
    pub(super) created_at: Timestamp,
}

/// Keeps `author`'s live git activity, newest first.
pub(super) fn activity_items(
    author: PublicKey,
    events: impl IntoIterator<Item = Event>,
    deletions: &Deletions,
    hidden_private_repos: &HashSet<RepoAddr>,
) -> Vec<ActivityItem> {
    let mut items: Vec<ActivityItem> = events
        .into_iter()
        .filter(|event| event.pubkey == author)
        .filter(|event| !deletions.is_deleted(event))
        .filter(GitEvent::is_git_activity)
        .filter(|event| {
            hidden_private_repos.is_empty()
                || !event.tags.coordinates().any(|coordinate| {
                    coordinate.kind == Kind::GitRepoAnnouncement
                        && hidden_private_repos.contains(&RepoAddr::from(coordinate))
                })
        })
        .map(|event| ActivityItem {
            id: SharedString::from(event.id.to_hex()),
            kind: event.kind,
            subject: SharedString::from(event.activity_subject()),
            created_at: event.created_at,
        })
        .collect();

    items.sort_by_key(|item| std::cmp::Reverse(item.created_at));
    items
}

/// One activity line in the profile's activity list.
#[derive(IntoElement)]
pub(super) struct ActivityRow {
    item: ActivityItem,
}

impl ActivityRow {
    pub(super) fn new(item: ActivityItem) -> Self {
        Self { item }
    }
}

impl RenderOnce for ActivityRow {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        h_flex()
            .id((gpui::ElementId::from("profile-activity"), self.item.id))
            .w_full()
            .p_4()
            .gap_3()
            .items_center()
            .rounded(cx.theme().radius.control)
            .border_1()
            .border_color(cx.theme().colors.border)
            .child(
                Icon::named({
                    match self.item.kind {
                        Kind::GitIssue | Kind::GitStatusOpen | Kind::GitStatusDraft => {
                            IconRole::GitIssueOngoing
                        }
                        Kind::GitPullRequest | Kind::GitPullRequestUpdate => {
                            IconRole::GitPullRequest
                        }
                        Kind::GitPatch => IconRole::GitCommit,
                        Kind::Comment => IconRole::Message,
                        Kind::GitStatusApplied => IconRole::GitIssueDone,
                        Kind::GitStatusClosed => IconRole::GitIssueClosed,
                        _ => IconRole::Clock,
                    }
                })
                .color(cx.theme().colors.muted_foreground)
                .small(),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(self.item.subject),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .text_color(cx.theme().colors.muted_foreground)
                            .child(SharedString::from(activity_phrase(self.item.kind)))
                            .child(SharedString::from("·"))
                            .child(SharedString::from(relative_time(self.item.created_at))),
                    ),
            )
    }
}

fn activity_phrase(kind: Kind) -> &'static str {
    match kind {
        Kind::GitIssue => "opened an issue",
        Kind::GitPullRequest => "opened a PR",
        Kind::GitPullRequestUpdate => "updated a PR",
        Kind::GitPatch => "created a patch",
        Kind::Comment => "commented",
        Kind::GitStatusOpen => "opened a status",
        Kind::GitStatusApplied => "applied a status",
        Kind::GitStatusClosed => "closed a status",
        Kind::GitStatusDraft => "drafted a status",
        _ => "did something",
    }
}
