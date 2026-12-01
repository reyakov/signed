//! Renders a card with a name, a description, and a footer row.
//!
//! # Examples
//!
//! ```no_run
//! use gpui::ParentElement as _;
//! use ui::card::Card;
//! use ui::common::h_flex;
//!
//! let card = Card::new("repo-card:42")
//!     .name("signed")
//!     .description("Git over Nostr")
//!     .footer([h_flex().child("Updated 2 hours ago")])
//!     .on_click(|_, _window, _cx| {
//!         // Open the item.
//!     });
//! ```

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, ElementId, InteractiveElement as _, IntoElement,
    ParentElement as _, RenderOnce, SharedString, StatefulInteractiveElement as _, StyleRefinement,
    Styled, Window, div,
};

use crate::components::common::{StyledExt as _, h_flex, v_flex};
use crate::theme::ActiveTheme as _;

/// Reports a click anywhere on the card.
type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// A clickable card: a name row, a description, and a footer row.
#[derive(IntoElement)]
#[must_use]
pub struct Card {
    id: ElementId,
    name: SharedString,
    /// Docked after the name, e.g. a branch note.
    suffix: Option<AnyElement>,
    description: SharedString,
    /// Laid out in one row under the description.
    footer: Vec<AnyElement>,
    on_click: Option<ClickHandler>,
    style: StyleRefinement,
}

impl Card {
    /// Creates an empty card identified by `id`.
    pub fn new<I>(id: I) -> Self
    where
        I: Into<ElementId>,
    {
        Self {
            id: id.into(),
            name: SharedString::default(),
            suffix: None,
            description: SharedString::default(),
            footer: Vec::new(),
            on_click: None,
            style: StyleRefinement::default(),
        }
    }

    /// Sets the name shown as the title.
    pub fn name<N>(mut self, name: N) -> Self
    where
        N: Into<SharedString>,
    {
        self.name = name.into();
        self
    }

    /// Docks `suffix` after the name.
    pub fn suffix<E>(mut self, suffix: E) -> Self
    where
        E: IntoElement,
    {
        self.suffix = Some(suffix.into_any_element());
        self
    }

    /// Sets the description under the name; empty hides the row.
    pub fn description<D>(mut self, description: D) -> Self
    where
        D: Into<SharedString>,
    {
        self.description = description.into();
        self
    }

    /// Sets the footer row under the description; empty hides the row.
    pub fn footer<E>(mut self, footer: impl IntoIterator<Item = E>) -> Self
    where
        E: IntoElement,
    {
        self.footer = footer
            .into_iter()
            .map(IntoElement::into_any_element)
            .collect();
        self
    }

    /// Runs `handler` when the card is clicked.
    pub fn on_click<F>(mut self, handler: F) -> Self
    where
        F: Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl Styled for Card {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl RenderOnce for Card {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let colors = theme.colors;
        let muted_foreground = colors.muted_foreground;

        v_flex()
            .id(self.id)
            .min_w_0()
            .px_3()
            .rounded(theme.radius.control)
            .border_1()
            .border_color(colors.border)
            .hover(|this| this.bg(colors.muted_hover))
            .child(
                h_flex()
                    .h_10()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .font_semibold()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(self.name),
                    )
                    .when_some(self.suffix, |row, suffix| row.child(suffix)),
            )
            .when(!self.description.is_empty(), |card| {
                card.child(
                    div()
                        .h_16()
                        .min_w_0()
                        .text_xs()
                        .text_color(muted_foreground)
                        .line_clamp(2)
                        .child(self.description),
                )
            })
            .when(!self.footer.is_empty(), |card| {
                card.child(
                    h_flex()
                        .h_12()
                        .gap_2()
                        .overflow_hidden()
                        .children(self.footer),
                )
            })
            .when_some(self.on_click, |card, on_click| card.on_click(on_click))
            .refine_style(&self.style)
    }
}
