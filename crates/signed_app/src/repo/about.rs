use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement as _, Pixels, Render,
    ScrollHandle, SharedString, Styled as _, Task, Window, div, px,
};
use metadata::ProfileDirectory;
use nostr::prelude::{PublicKey, RelayUrl};
use signed_core::Announcement;
use signed_state::{AnnouncementFreshnessStatus, Backend, RepoStore};
use ui::avatar::Avatar;
use ui::badge::{Badge, BadgeVariant};
use ui::button::{Button, ButtonVariant};
use ui::clipboard::ClipboardButton;
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::empty_state::EmptyState;
use ui::icons::{Icon, IconRole};
use ui::layout::panel::Panel;
use ui::layout::root::RootContext as _;
use ui::scroll_area::ScrollArea;
use ui::status_dot::{StatusDot, StatusDotVariant};
use ui::theme::ActiveTheme as _;
use ui::toast::Toast;
use ui::tooltip::Tooltip;
use utils::{flatten_whitespace, middle_truncate, relative_time};

use crate::shared::labels::ShortIdExt as _;

/// The repository's announcement, shown in the split pane.
pub struct RepoAboutView {
    store: Entity<RepoStore>,
    directory: Entity<ProfileDirectory>,
    scroll_handle: ScrollHandle,
    freshness_task: Option<Task<()>>,
    sync_task: Option<Task<()>>,
}

impl RepoAboutView {
    /// The width the about pane opens at.
    pub const WIDTH: Pixels = px(420.);

    pub fn new(
        store: Entity<RepoStore>,
        directory: Entity<ProfileDirectory>,
        force_check: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let should_check = {
            let store_state = store.read(cx);

            let backend = Backend::global(cx);
            let can_query = !store_state.is_private() || backend.read(cx).current_user().is_some();

            store_state.addr().is_some()
                && can_query
                && !store_state.checking_announcement_freshness
                && (force_check || store_state.announcement_freshness.is_none())
        };

        if should_check {
            let weak = cx.weak_entity();
            cx.defer(move |cx| {
                if let Err(error) = weak.update(cx, |this, cx| {
                    this.check_freshness(cx);
                }) {
                    log::debug!("about view dropped before initial freshness check: {error}");
                }
            });
        }

        Self {
            store,
            directory,
            scroll_handle: ScrollHandle::new(),
            freshness_task: None,
            sync_task: None,
        }
    }

    fn check_freshness(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).checking_announcement_freshness {
            return;
        }

        let task = self
            .store
            .update(cx, |store, cx| store.check_announcement_freshness(cx));

        self.freshness_task = Some(cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                log::debug!("announcement freshness check failed: {error}");
            }

            if let Err(error) = this.update(cx, |this, _| {
                this.freshness_task = None;
            }) {
                log::debug!("about view dropped during freshness check: {error}");
            }
        }));
    }

    fn sync_announcement(&mut self, cx: &mut Context<Self>) {
        if self.store.read(cx).syncing_announcement {
            return;
        }

        let task = self
            .store
            .update(cx, |store, cx| store.sync_announcement(cx));

        self.sync_task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            if let Err(error) = this.update(cx, |this, cx| {
                this.sync_task = None;
                match result {
                    Ok(outcome) => {
                        let icon = if outcome.warning().is_some() {
                            IconRole::Warning
                        } else {
                            IconRole::Check
                        };
                        cx.toast(Toast::new(outcome.summary()).icon(icon));
                    }
                    Err(error) => {
                        cx.toast(
                            Toast::new(format!("Announcement sync failed: {error}"))
                                .icon(IconRole::Warning),
                        );
                    }
                }
            }) {
                log::debug!("about view dropped during announcement sync: {error}");
            }
        }));
    }

    fn render_announcement(
        &self,
        announcement: &Announcement,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut rows: Vec<AnyElement> = Vec::new();

        rows.push(row(
            "Name",
            text(
                announcement
                    .name
                    .as_deref()
                    .map(SharedString::from)
                    .unwrap_or_else(|| SharedString::from("-")),
            ),
            cx,
        ));

        rows.push(row(
            "Description",
            text(
                announcement
                    .description
                    .as_deref()
                    .map(SharedString::from)
                    .unwrap_or_else(|| SharedString::from("-")),
            ),
            cx,
        ));

        rows.push(row(
            "Visibility",
            text(SharedString::from(if announcement.private {
                "Private (GRASP-08)"
            } else {
                "Public"
            })),
            cx,
        ));

        if !announcement.web.is_empty() {
            rows.push(row(
                "Web",
                list(
                    "about-web",
                    announcement.web.iter().map(|url| url.to_string()),
                    cx,
                ),
                cx,
            ));
        }

        if let Some(euc) = &announcement.euc {
            rows.push(row(
                "Earliest Commit",
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(
                        div()
                            .font_family(cx.theme().mono_font)
                            .text_xs()
                            .min_w_0()
                            .child(SharedString::from(euc.clone())),
                    )
                    .child(ClipboardButton::new("about-euc", euc.clone())),
                cx,
            ));
        }

        if let Some(upstream) = &announcement.upstream {
            rows.push(row("Upstream", text(upstream.display()), cx));
        }

        if !announcement.hashtags.is_empty() {
            rows.push(row(
                "Hashtags",
                text(SharedString::from(announcement.hashtags.join(", "))),
                cx,
            ));
        }

        if !announcement.clone.is_empty() {
            rows.push(row(
                "Clone URLs",
                list(
                    "about-clone",
                    announcement.clone.iter().map(|url| url.to_string()),
                    cx,
                ),
                cx,
            ));
        }

        let has_relays_section = !announcement.relays.is_empty()
            || self.store.read(cx).announcement_freshness.is_some()
            || self.store.read(cx).checking_announcement_freshness
            || self.store.read(cx).announcement_freshness_error.is_some();

        if has_relays_section {
            rows.push(self.render_grasp_relays(announcement, cx));
        }

        if !announcement.maintainers.is_empty() {
            rows.push(row(
                "Maintainers",
                self.maintainers(&announcement.maintainers, cx),
                cx,
            ));
        }

        v_flex().gap_3().w_full().children(rows)
    }

    fn render_grasp_relays(
        &self,
        announcement: &Announcement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (checking, syncing, freshness, freshness_error) = {
            let store = self.store.read(cx);
            (
                store.checking_announcement_freshness,
                store.syncing_announcement,
                store.announcement_freshness.clone(),
                store.announcement_freshness_error.clone(),
            )
        };

        let backend = Backend::global(cx);
        let can_query = !announcement.private || backend.read(cx).current_user().is_some();

        let entries: Vec<(RelayUrl, Option<AnnouncementFreshnessStatus>)> =
            if let Some(freshness) = &freshness {
                freshness
                    .relays
                    .iter()
                    .map(|entry| (entry.relay.clone(), Some(entry.status.clone())))
                    .collect()
            } else {
                announcement
                    .relays
                    .iter()
                    .map(|relay| (relay.clone(), None))
                    .collect()
            };

        let needs_sync = freshness.as_ref().is_some_and(|item| item.needs_sync());
        let status_caption = if checking {
            Some(SharedString::from("Checking..."))
        } else {
            freshness.as_ref().map(|item| {
                SharedString::from(format!(
                    "{} · {}",
                    item.summary(),
                    relative_time(item.checked_at)
                ))
            })
        };

        let latest_caption = freshness.as_ref().map(|item| {
            SharedString::from(format!(
                "Latest {} · {}",
                item.announcement.event_id.to_hex().short_id(),
                relative_time(item.announcement.created_at)
            ))
        });

        let muted = cx.theme().colors.muted_foreground;
        let destructive = cx.theme().ramps.destructive.base;
        let secondary = cx.theme().colors.secondary;
        let secondary_fg = cx.theme().colors.secondary_foreground;
        let radius = cx.theme().radius.control;

        v_flex()
            .gap_1p5()
            .min_w_0()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .min_w_0()
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .text_color(muted)
                                    .child("Grasp Relays"),
                            )
                            .when_some(status_caption, |this, caption| {
                                this.child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(caption),
                                )
                            }),
                    )
                    .when(can_query, |this| {
                        this.child(
                            h_flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new("about-check-freshness")
                                        .icon(Icon::named(IconRole::Refresh))
                                        .variant(ButtonVariant::Ghost)
                                        .xsmall()
                                        .loading(checking)
                                        .disabled(checking || syncing)
                                        .tooltip(Tooltip::text("Check announcement freshness"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.check_freshness(cx);
                                        })),
                                )
                                .when(!entries.is_empty(), |this| {
                                    this.child(
                                        Button::new("about-sync-announcement")
                                            .label("Sync")
                                            .variant(if needs_sync {
                                                ButtonVariant::Primary
                                            } else {
                                                ButtonVariant::Secondary
                                            })
                                            .xsmall()
                                            .loading(syncing)
                                            .disabled(syncing || checking)
                                            .tooltip(Tooltip::text(
                                                "Re-publish latest announcement to lagging relays",
                                            ))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.sync_announcement(cx);
                                            })),
                                    )
                                }),
                        )
                    }),
            )
            .when_some(latest_caption, |this, caption| {
                this.child(div().text_xs().text_color(muted).child(caption))
            })
            .when_some(freshness_error, |this, error| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(destructive)
                        .child(SharedString::from(error)),
                )
            })
            .when(entries.is_empty(), |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(muted)
                        .child("No grasp relays listed."),
                )
            })
            .when(!entries.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap_2()
                        .min_w_0()
                        .children(
                            entries
                                .into_iter()
                                .enumerate()
                                .map(|(ix, (relay, status))| {
                                    let (dot_variant, badge_info, detail_line) = match &status {
                                        Some(AnnouncementFreshnessStatus::UpToDate {
                                            event_id,
                                            created_at,
                                        }) => (
                                            StatusDotVariant::Success,
                                            Some((
                                                "Up to date",
                                                BadgeVariant::Success,
                                                format!(
                                                    "{} · {}",
                                                    event_id.to_hex().short_id(),
                                                    relative_time(*created_at)
                                                ),
                                            )),
                                            None,
                                        ),
                                        Some(AnnouncementFreshnessStatus::Stale {
                                            event_id,
                                            created_at,
                                        }) => {
                                            let short = event_id.to_hex().short_id();
                                            let rel = relative_time(*created_at);
                                            (
                                                StatusDotVariant::Warning,
                                                Some((
                                                    "Stale",
                                                    BadgeVariant::Warning,
                                                    format!("Serving {short} ({rel})"),
                                                )),
                                                Some(SharedString::from(format!(
                                                    "Serving {short} · {rel}"
                                                ))),
                                            )
                                        }
                                        Some(AnnouncementFreshnessStatus::Missing) => (
                                            StatusDotVariant::Warning,
                                            Some((
                                                "Missing",
                                                BadgeVariant::Warning,
                                                "Relay has no announcement for this repository"
                                                    .to_owned(),
                                            )),
                                            None,
                                        ),
                                        Some(AnnouncementFreshnessStatus::Unreachable(reason)) => {
                                            let flat = flatten_whitespace(reason);
                                            (
                                                StatusDotVariant::Danger,
                                                Some((
                                                    "Unreachable",
                                                    BadgeVariant::Danger,
                                                    flat.clone(),
                                                )),
                                                Some(SharedString::from(flat)),
                                            )
                                        }
                                        None if checking => (
                                            StatusDotVariant::Neutral,
                                            Some((
                                                "Checking",
                                                BadgeVariant::Neutral,
                                                "Querying grasp relay".to_owned(),
                                            )),
                                            None,
                                        ),
                                        None => (StatusDotVariant::Neutral, None, None),
                                    };

                                    let dot_label = match &badge_info {
                                        Some((label, _, _)) => format!("{relay}: {label}"),
                                        None => format!("{relay}: unchecked"),
                                    };

                                    v_flex()
                                        .px_2()
                                        .py_1p5()
                                        .gap_1()
                                        .min_w_0()
                                        .bg(secondary)
                                        .rounded(radius)
                                        .text_color(secondary_fg)
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .min_w_0()
                                                .child(
                                                    StatusDot::new()
                                                        .variant(dot_variant)
                                                        .xsmall()
                                                        .label(dot_label),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .whitespace_nowrap()
                                                        .text_ellipsis()
                                                        .text_sm()
                                                        .child(SharedString::from(
                                                            middle_truncate(relay.as_str(), 22, 12),
                                                        )),
                                                )
                                                .when_some(
                                                    badge_info,
                                                    |this, (text, variant, tooltip)| {
                                                        this.child(
                                                            Badge::new(
                                                                SharedString::from(format!(
                                                                    "about-relay-status-{ix}"
                                                                )),
                                                                text,
                                                            )
                                                            .variant(variant)
                                                            .xsmall()
                                                            .tooltip(Tooltip::text(tooltip))
                                                            .flex_none(),
                                                        )
                                                    },
                                                )
                                                .child(ClipboardButton::new(
                                                    SharedString::from(format!(
                                                        "about-relays-{ix}"
                                                    )),
                                                    relay.to_string(),
                                                )),
                                        )
                                        .when_some(detail_line, |this, line| {
                                            this.child(
                                                div()
                                                    .pl_4()
                                                    .text_xs()
                                                    .text_color(muted)
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .text_ellipsis()
                                                    .child(line),
                                            )
                                        })
                                }),
                        ),
                )
            })
            .into_any_element()
    }

    fn maintainers(&self, maintainers: &[PublicKey], cx: &App) -> impl IntoElement {
        v_flex()
            .gap_2()
            .min_w_0()
            .children(maintainers.iter().map(|pubkey| {
                let profile = self.directory.read(cx).profile(pubkey, cx);
                let name = profile.name();

                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(
                        Avatar::new(*pubkey)
                            .name(name.clone())
                            .picture(profile.picture())
                            .small(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_sm()
                            .child(name),
                    )
            }))
    }
}

impl Panel for RepoAboutView {
    fn title(&self, _cx: &App) -> SharedString {
        SharedString::from("About")
    }

    fn toolbar(&self, _cx: &App) -> bool {
        true
    }
}

impl Render for RepoAboutView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let announcement = self.store.read(cx).announcement.clone();

        ScrollArea::new("repo-about-scroll")
            .handle(self.scroll_handle.clone())
            .size_full()
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .when_some(announcement.as_ref(), |this, announcement| {
                        this.child(self.render_announcement(announcement, cx))
                    })
                    .when(announcement.is_none(), |this| {
                        this.child(EmptyState::centered("Repository announcement not found"))
                    }),
            )
    }
}

fn row(label: &'static str, value: impl IntoElement, cx: &App) -> AnyElement {
    v_flex()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .text_xs()
                .font_medium()
                .text_color(cx.theme().colors.muted_foreground)
                .child(label),
        )
        .child(value)
        .into_any_element()
}

fn text<T>(value: T) -> AnyElement
where
    T: Into<SharedString>,
{
    div()
        .text_sm()
        .w_full()
        .min_w_0()
        .child(value.into())
        .into_any_element()
}

fn list(id: &'static str, items: impl IntoIterator<Item = String>, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_2()
        .min_w_0()
        .children(items.into_iter().enumerate().map(|(ix, item)| {
            h_flex()
                .h_8()
                .px_2()
                .gap_2()
                .min_w_0()
                .bg(cx.theme().colors.secondary)
                .rounded(cx.theme().radius.control)
                .text_color(cx.theme().colors.secondary_foreground)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_sm()
                        .child(SharedString::from(middle_truncate(&item, 28, 16))),
                )
                .child(ClipboardButton::new(
                    SharedString::from(format!("{id}-{ix}")),
                    item,
                ))
        }))
}
