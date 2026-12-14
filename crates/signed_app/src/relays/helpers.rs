use std::collections::HashSet;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
};
use nostr::prelude::{RelayMetadata, RelayUrl};
use signed_state::RelayStatus;
use ui::button::{Button, ButtonVariant};
use ui::common::{Sizable as _, StyledExt as _, h_flex, v_flex};
use ui::icons::{Icon, IconRole};
use ui::status_dot::{StatusDot, StatusDotVariant};
use ui::theme::ActiveTheme as _;
use ui::tooltip::Tooltip;

use crate::shared::labels::{RelayHostExt as _, ServerInputExt as _};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayDirection {
    Both,
    Inbox,
    Outbox,
}

impl RelayDirection {
    pub(crate) fn from_metadata(metadata: Option<RelayMetadata>) -> Self {
        match metadata {
            None => Self::Both,
            Some(RelayMetadata::Read) => Self::Inbox,
            Some(RelayMetadata::Write) => Self::Outbox,
        }
    }

    pub(crate) fn to_metadata(self) -> Option<RelayMetadata> {
        match self {
            Self::Both => None,
            Self::Inbox => Some(RelayMetadata::Read),
            Self::Outbox => Some(RelayMetadata::Write),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StagedList<T> {
    pub(crate) published: Option<Vec<T>>,
    pub(crate) fallback: Vec<T>,
    pub(crate) draft: Vec<T>,
    pub(crate) saving: bool,
    pub(crate) error: Option<SharedString>,
}

impl<T: Clone + PartialEq> StagedList<T> {
    pub(crate) fn new(published: Option<Vec<T>>, fallback: Vec<T>) -> Self {
        let draft = published.clone().unwrap_or_else(|| fallback.clone());
        Self {
            published,
            fallback,
            draft,
            saving: false,
            error: None,
        }
    }

    pub(crate) fn baseline(&self) -> &[T] {
        self.published.as_deref().unwrap_or(&self.fallback)
    }

    pub(crate) fn has_local_edits(&self) -> bool {
        self.draft != self.baseline()
    }

    pub(crate) fn can_discard(&self) -> bool {
        self.has_local_edits()
    }

    pub(crate) fn can_publish(&self) -> bool {
        self.has_local_edits() || (self.published.is_none() && !self.draft.is_empty())
    }

    pub(crate) fn sync_from_backend(&mut self, published: Option<Vec<T>>, fallback: Vec<T>) {
        let dirty = self.has_local_edits();
        self.published = published;
        self.fallback = fallback;
        if !dirty {
            self.draft = self.baseline().to_vec();
        }
    }

    pub(crate) fn reset(&mut self, published: Option<Vec<T>>, fallback: Vec<T>) {
        self.published = published;
        self.fallback = fallback;
        self.draft = self.baseline().to_vec();
        self.saving = false;
        self.error = None;
    }

    pub(crate) fn discard(&mut self) {
        self.draft = self.baseline().to_vec();
        self.error = None;
    }

    pub(crate) fn mark_published(&mut self, items: Vec<T>) {
        self.published = Some(items.clone());
        self.draft = items;
        self.saving = false;
        self.error = None;
    }
}

pub(crate) fn relay_status_presentation(
    status: Option<RelayStatus>,
) -> (StatusDotVariant, &'static str) {
    match status {
        Some(RelayStatus::Connected) => (StatusDotVariant::Success, "Connected"),
        Some(RelayStatus::Connecting) => (StatusDotVariant::Warning, "Connecting"),
        Some(RelayStatus::Banned) => (StatusDotVariant::Danger, "Banned"),
        Some(RelayStatus::Disconnected | RelayStatus::Shutdown) => {
            (StatusDotVariant::Danger, "Disconnected")
        }
        Some(RelayStatus::Sleeping) => (StatusDotVariant::Neutral, "Sleeping"),
        Some(RelayStatus::Initialized | RelayStatus::Idle) | None => {
            (StatusDotVariant::Neutral, "Idle")
        }
        Some(_) => (StatusDotVariant::Neutral, "Unknown"),
    }
}

pub(crate) fn parse_relay_list(urls: &[String]) -> Vec<RelayUrl> {
    let mut seen = HashSet::new();
    let mut parsed = Vec::new();
    for url in urls {
        if let Some((_, relay)) = url.trim().normalize_server()
            && seen.insert(relay.clone())
        {
            parsed.push(relay);
        }
    }
    parsed
}

pub(crate) fn matches_default_relays(configured: &[String], defaults: &[&str]) -> bool {
    let configured_relays = parse_relay_list(configured);
    let default_relays: Vec<RelayUrl> = defaults
        .iter()
        .filter_map(|url| RelayUrl::parse(url).ok())
        .collect();
    configured.len() == configured_relays.len() && configured_relays == default_relays
}

pub(crate) fn section_header(
    title: &'static str,
    description: &'static str,
    trailing: Option<AnyElement>,
    cx: &App,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .items_start()
        .justify_between()
        .gap_4()
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().text_sm().font_semibold().child(title))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(description),
                ),
        )
        .when_some(trailing, |header, trailing| header.child(trailing))
}

pub(crate) fn relay_row(
    section: &'static str,
    relay: &RelayUrl,
    status: Option<RelayStatus>,
    trailing: Option<AnyElement>,
    remove_disabled: bool,
    on_remove: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let (dot_variant, status_label) = relay_status_presentation(status);
    let full_url = SharedString::from(relay.to_string());
    let dot_id = (
        ElementId::from(format!("relays-dot-{section}")),
        full_url.clone(),
    );
    let host_id = (
        ElementId::from(format!("relays-host-{section}")),
        full_url.clone(),
    );
    let remove_id = (
        ElementId::from(format!("relays-remove-{section}")),
        full_url.clone(),
    );

    h_flex()
        .w_full()
        .items_center()
        .gap_2()
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_8()
                .px_2p5()
                .gap_2()
                .items_center()
                .bg(cx.theme().colors.muted)
                .rounded(cx.theme().radius.control)
                .child(
                    div()
                        .id(dot_id)
                        .flex_none()
                        .tooltip(Tooltip::text(status_label))
                        .child(StatusDot::new().variant(dot_variant).small()),
                )
                .child(
                    div()
                        .id(host_id)
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(cx.theme().colors.foreground)
                        .tooltip(Tooltip::text(full_url))
                        .child(relay.host_label()),
                ),
        )
        .when_some(trailing, |row, trailing| row.child(trailing))
        .child(
            Button::new(remove_id)
                .icon(Icon::named(IconRole::Close))
                .variant(ButtonVariant::Ghost)
                .xsmall()
                .disabled(remove_disabled)
                .tooltip(Tooltip::text("Remove"))
                .on_click(on_remove),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_direction_roundtrips_with_metadata() {
        assert_eq!(RelayDirection::from_metadata(None), RelayDirection::Both);
        assert_eq!(
            RelayDirection::from_metadata(Some(RelayMetadata::Read)),
            RelayDirection::Inbox
        );
        assert_eq!(
            RelayDirection::from_metadata(Some(RelayMetadata::Write)),
            RelayDirection::Outbox
        );
        assert_eq!(RelayDirection::Both.to_metadata(), None);
        assert_eq!(
            RelayDirection::Inbox.to_metadata(),
            Some(RelayMetadata::Read)
        );
        assert_eq!(
            RelayDirection::Outbox.to_metadata(),
            Some(RelayMetadata::Write)
        );
    }

    #[test]
    fn staged_list_handles_defaults_concurrent_sync_discard_publish_and_reset() {
        let mut list = StagedList::new(None, vec!["default-a", "default-b"]);
        assert!(!list.has_local_edits());
        assert!(!list.can_discard());
        assert!(list.can_publish());

        // User edits draft locally.
        list.draft.push("custom-c");
        assert!(list.has_local_edits());
        assert!(list.can_discard());
        assert!(list.can_publish());

        // Concurrent backend sync preserves dirty draft while updating baseline.
        list.sync_from_backend(Some(vec!["remote-1"]), vec!["default-a"]);
        assert_eq!(list.draft, vec!["default-a", "default-b", "custom-c"]);
        assert_eq!(list.baseline(), &["remote-1"]);
        assert!(list.has_local_edits());

        // Discard restores the newly synced backend baseline and clears errors.
        list.error = Some("publish failed".into());
        list.discard();
        assert_eq!(list.draft, vec!["remote-1"]);
        assert_eq!(list.error, None);
        assert!(!list.has_local_edits());
        assert!(!list.can_discard());
        assert!(!list.can_publish());

        // Clean sync adopts incoming backend items.
        list.sync_from_backend(Some(vec!["remote-2"]), vec!["default-a"]);
        assert_eq!(list.draft, vec!["remote-2"]);
        assert!(!list.has_local_edits());

        // Publish updates published + draft and clears saving/error.
        list.draft.push("remote-3");
        list.saving = true;
        list.error = Some("stale".into());
        list.mark_published(vec!["remote-2", "remote-3"]);
        assert_eq!(list.published, Some(vec!["remote-2", "remote-3"]));
        assert_eq!(list.draft, vec!["remote-2", "remote-3"]);
        assert!(!list.saving);
        assert_eq!(list.error, None);
        assert!(!list.can_publish());

        // Signer switch resets dirty edits, saving flag, and error.
        list.draft.push("dirty");
        list.saving = true;
        list.error = Some("err".into());
        list.reset(None, Vec::new());
        assert!(list.draft.is_empty());
        assert!(!list.saving);
        assert_eq!(list.error, None);
        assert!(!list.can_publish());
    }

    #[test]
    fn relay_status_presentation_maps_variants() {
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Connected)),
            (StatusDotVariant::Success, "Connected")
        );
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Connecting)),
            (StatusDotVariant::Warning, "Connecting")
        );
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Disconnected)),
            (StatusDotVariant::Danger, "Disconnected")
        );
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Banned)),
            (StatusDotVariant::Danger, "Banned")
        );
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Shutdown)),
            (StatusDotVariant::Danger, "Disconnected")
        );
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Sleeping)),
            (StatusDotVariant::Neutral, "Sleeping")
        );
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Initialized)),
            (StatusDotVariant::Neutral, "Idle")
        );
        assert_eq!(
            relay_status_presentation(Some(RelayStatus::Idle)),
            (StatusDotVariant::Neutral, "Idle")
        );
        assert_eq!(
            relay_status_presentation(None),
            (StatusDotVariant::Neutral, "Idle")
        );
    }
}
