use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement as _, Pixels, Render,
    ScrollHandle, SharedString, Styled as _, Window, div, px,
};
use metadata::ProfileDirectory;
use nostr::prelude::PublicKey;
use signed_core::Announcement;
use signed_state::RepoStore;
use ui::avatar::Avatar;
use ui::clipboard::ClipboardButton;
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::empty_state::EmptyState;
use ui::layout::panel::Panel;
use ui::scroll_area::ScrollArea;
use ui::theme::ActiveTheme as _;
use utils::middle_truncate;

/// The repository's announcement, shown in the split pane.
pub struct RepoAboutView {
    store: Entity<RepoStore>,
    directory: Entity<ProfileDirectory>,
    scroll_handle: ScrollHandle,
}

impl RepoAboutView {
    /// The width the about pane opens at.
    pub const WIDTH: Pixels = px(420.);

    pub fn new(store: Entity<RepoStore>, directory: Entity<ProfileDirectory>) -> Self {
        Self {
            store,
            directory,
            scroll_handle: ScrollHandle::new(),
        }
    }

    fn render_announcement(&self, announcement: &Announcement, cx: &App) -> impl IntoElement {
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

        if !announcement.relays.is_empty() {
            rows.push(row(
                "Grasp Relays",
                list(
                    "about-relays",
                    announcement.relays.iter().map(|url| url.to_string()),
                    cx,
                ),
                cx,
            ));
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
        let announcement = self.store.read(cx).announcement.as_ref();

        ScrollArea::new("repo-about-scroll")
            .handle(self.scroll_handle.clone())
            .size_full()
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .when_some(announcement, |this, announcement| {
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
