//! Shared element constructors and small style helpers.
//!
//! # Examples
//!
//! ```no_run
//! use gpui::{ParentElement as _, Styled as _, div};
//! use ui::common::{h_flex, v_flex};
//!
//! let row = h_flex().gap_2().child(div()).child(div());
//! let column = v_flex().gap_2().child(row);
//! ```

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyView, App, AppContext as _, BoxShadow, Context, Div, ElementId, Entity, FocusHandle,
    FontWeight, Global, Pixels, Refineable as _, Rems, StatefulInteractiveElement, StyleRefinement,
    Styled, Window, div, rems,
};

use crate::theme::{ActiveTheme as _, Size};

/// Deferred draw priority of window-modal surfaces; default layer 0 stays for in-flow chrome like resize handles.
pub const DIALOG_LAYER: usize = 1;
/// Deferred draw priority of floating panels, so controls inside a dialog open above it.
pub const OVERLAY_LAYER: usize = 2;
/// Deferred draw priority of passive notifications, so they stay visible over dialogs.
pub const TOAST_LAYER: usize = 3;

/// A handler told to clean up after a dismissed surface.
pub type DismissHandler = Rc<dyn Fn(&mut App)>;
/// Builds a tooltip's view once its hover delay elapses.
pub type TooltipBuilder = Box<dyn Fn(&mut Window, &mut App) -> AnyView>;

/// Logs the error and yields the success value, if any.
pub trait ResultLogErr<T> {
    /// Logs the error and yields the success value, if any.
    fn log_err(self) -> Option<T>;
}

impl<T, E: std::fmt::Display> ResultLogErr<T> for Result<T, E> {
    fn log_err(self) -> Option<T> {
        match self {
            Ok(value) => Some(value),
            Err(error) => {
                log::warn!("{error}");
                None
            }
        }
    }
}

struct GlobalOverlayTracker(Entity<OverlayTracker>);
impl Global for GlobalOverlayTracker {}

/// Tracks open modal/floating overlays so native child surfaces can yield above-canvas painting.
#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
pub(crate) struct OverlayTracker {
    open: Vec<FocusHandle>,
}

#[cfg_attr(not(any(target_os = "macos", target_os = "linux")), allow(dead_code))]
impl OverlayTracker {
    pub(crate) fn init(cx: &mut App) {
        let tracker = cx.new(|_| Self { open: Vec::new() });
        cx.set_global(GlobalOverlayTracker(tracker));
    }

    pub(crate) fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalOverlayTracker>()
            .map(|global| global.0.clone())
    }

    pub(crate) fn has_open(&self, window: &Window) -> bool {
        self.open.iter().any(|focus| focus.is_rendered(window))
    }

    fn mark_open(&mut self, focus: FocusHandle, window: &Window, cx: &mut Context<Self>) {
        self.open.retain(|existing| existing.is_rendered(window));
        if !self.open.contains(&focus) {
            self.open.push(focus);
        }
        cx.notify();
    }

    fn mark_closed(&mut self, focus: &FocusHandle, window: &Window, cx: &mut Context<Self>) {
        self.open
            .retain(|existing| existing != focus && existing.is_rendered(window));
        cx.notify();
    }
}

/// Extensions over [`Styled`], shared by the components.
pub trait StyledExt: Styled + Sized {
    #[must_use]
    fn refine_style(mut self, style: &StyleRefinement) -> Self {
        self.style().refine(style);
        self
    }

    /// Sets the medium weight.
    #[must_use]
    fn font_medium(mut self) -> Self {
        self.text_style().font_weight = Some(FontWeight::MEDIUM);
        self
    }

    /// Sets the semibold weight.
    #[must_use]
    fn font_semibold(mut self) -> Self {
        self.text_style().font_weight = Some(FontWeight::SEMIBOLD);
        self
    }

    /// The shared floating-panel stack.
    #[must_use]
    fn floating_panel(
        self,
        cx: &App,
        radius: Pixels,
        shadows: impl Into<Arc<[BoxShadow]>>,
    ) -> Self {
        let theme = cx.theme();
        let mut panel = self
            .bg(theme.colors.surface)
            .rounded(radius)
            .border_1()
            .border_color(theme.colors.border);
        let shadow = StyleRefinement::default().shadow(shadows.into().to_vec());
        panel.style().refine(&shadow);
        panel
    }

    /// A selectable row's background.
    #[must_use]
    fn selectable_row(self, cx: &App, selected: bool, disabled: bool) -> Self
    where
        Self: StatefulInteractiveElement,
    {
        let theme = cx.theme();
        if disabled {
            self
        } else if selected {
            self.bg(theme.ramps.primary.base)
        } else {
            self.hover(|row| row.bg(theme.colors.muted))
        }
    }

    /// A row that highlights under the pointer, for lists driven by mouse move
    /// instead of selection.
    #[must_use]
    fn highlighted_row(self, cx: &App, highlighted: bool, disabled: bool) -> Self
    where
        Self: StatefulInteractiveElement,
    {
        let theme = cx.theme();
        if disabled {
            self
        } else if highlighted {
            self.bg(theme.colors.muted)
        } else {
            self.hover(|row| row.bg(theme.colors.muted))
        }
    }
}

impl<E: Styled> StyledExt for E {}

/// Per-element-id focus and overlay state.
pub trait ElementIdExt {
    /// Returns a focus handle for the element ID.
    fn focus_handle(&self, window: &mut Window, cx: &mut App) -> FocusHandle;

    /// Saves the focused handle while an overlay is open and restores it when the overlay closes.
    fn track_overlay_focus(
        &self,
        overlay_focus: &FocusHandle,
        open: bool,
        window: &mut Window,
        cx: &mut App,
    );
}

impl ElementIdExt for ElementId {
    fn focus_handle(&self, window: &mut Window, cx: &mut App) -> FocusHandle {
        window
            .with_element_namespace(self.clone(), |window| {
                window.use_keyed_state("focus-handle", cx, |_, cx| cx.focus_handle())
            })
            .read(cx)
            .clone()
    }

    fn track_overlay_focus(
        &self,
        overlay_focus: &FocusHandle,
        open: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let was_open = window.use_keyed_state((self.clone(), "overlay-was-open"), cx, |_, _| false);
        let previous =
            window.use_keyed_state((self.clone(), "overlay-previous-focus"), cx, |_, _| {
                None::<FocusHandle>
            });

        let was_open_now = *was_open.read(cx);

        if open && !was_open_now {
            let focused = window.focused(cx);
            previous.update(cx, |previous, _| *previous = focused);
            was_open.update(cx, |was_open, _| *was_open = true);

            let overlay_focus = overlay_focus.clone();
            window.defer(cx, move |window, cx| {
                if let Some(tracker) = OverlayTracker::try_global(cx) {
                    tracker.update(cx, |tracker, cx| {
                        tracker.mark_open(overlay_focus, window, cx);
                    });
                }
            });
        } else if !open && was_open_now {
            was_open.update(cx, |was_open, _| *was_open = false);
            let closed_focus = overlay_focus.clone();

            window.defer(cx, move |window, cx| {
                if let Some(tracker) = OverlayTracker::try_global(cx) {
                    tracker.update(cx, |tracker, cx| {
                        tracker.mark_closed(&closed_focus, window, cx);
                    });
                }
            });

            let Some(restore) = previous.update(cx, |previous, _| previous.take()) else {
                return;
            };

            // Only take focus back from the closing overlay itself.
            let overlay_focus = overlay_focus.clone();
            window.defer(cx, move |window, cx| {
                let holds_focus = window
                    .focused(cx)
                    .is_none_or(|current| current == overlay_focus);

                if holds_focus && restore.is_rendered(window) {
                    window.focus(&restore, cx);
                }
            });
        }
    }
}

/// Row selection stepping over the rows that cannot be selected.
pub trait SelectableRows {
    /// The next selectable row in the direction.
    fn wrapping_adjacent(&self, selected: Option<usize>, forward: bool) -> Option<usize>;

    /// The next selectable row in the direction, or `None` at the ends.
    fn adjacent(&self, selected: Option<usize>, forward: bool) -> Option<usize>;

    /// Whether the given key is a vertical navigation key.
    fn nav_key<S>(&self, selected: Option<usize>, key: &str, select: S) -> bool
    where
        S: FnOnce(Option<usize>);
}

impl SelectableRows for [usize] {
    fn wrapping_adjacent(&self, selected: Option<usize>, forward: bool) -> Option<usize> {
        if self.is_empty() {
            return None;
        }

        self.adjacent(selected, forward)
            .or_else(|| forward.then(|| self.first().copied()).flatten())
            .or_else(|| (!forward).then(|| self.last().copied()).flatten())
    }

    fn adjacent(&self, selected: Option<usize>, forward: bool) -> Option<usize> {
        if forward {
            self.iter().copied().find(|index| Some(*index) > selected)
        } else {
            self.iter()
                .copied()
                .rev()
                .find(|index| Some(*index) < selected)
        }
    }

    fn nav_key<S>(&self, selected: Option<usize>, key: &str, select: S) -> bool
    where
        S: FnOnce(Option<usize>),
    {
        let target = match key {
            "down" => self.adjacent(selected, true),
            "up" => self.adjacent(selected, false),
            "home" => self.first().copied(),
            "end" => self.last().copied(),
            _ => return false,
        };

        if let Some(next) = target
            && Some(next) != selected
        {
            select(Some(next));
        }

        true
    }
}

/// A component that can be told which size to render at.
pub trait Sizable: Sized {
    /// Sets the size.
    fn with_size(mut self, size: Size) -> Self {
        self.apply_size(size);
        self
    }

    /// Applies the size to the component's fields.
    fn apply_size(&mut self, size: Size);

    /// Sets `Size::XSmall`.
    fn xsmall(self) -> Self
    where
        Self: Sized,
    {
        self.with_size(Size::XSmall)
    }

    /// Sets `Size::Small`.
    fn small(self) -> Self
    where
        Self: Sized,
    {
        self.with_size(Size::Small)
    }

    /// Sets `Size::Large`.
    fn large(self) -> Self
    where
        Self: Sized,
    {
        self.with_size(Size::Large)
    }
}

/// Resolves a [`Size`] into GPUI's native rem utilities.
pub trait ControlSizing: Styled + Sized {
    /// The control's height: `h_5`, `h_7`, `h_8`, `h_10`.
    fn control_height(self, size: Size) -> Self;
    /// The control's square width: `w_5`, `w_7`, `w_8`, `w_10`.
    fn control_width(self, size: Size) -> Self;
    /// Horizontal padding inside a control: `px_1`, `px_2`, `px_3`, `px_4`.
    fn control_padding_x(self, size: Size) -> Self;
    /// Tight horizontal padding: `px_1`, `px_2`, `px_2`, `px_3`.
    fn control_dense_padding_x(self, size: Size) -> Self;
    /// The control label size: `text_xs`, `text_xs`, `text_sm`, `text_base`.
    fn control_text(self, size: Size) -> Self;
    /// The dense caption size: `text_xs`, `text_xs`, `text_xs`, `text_sm`.
    fn control_caption_text(self, size: Size) -> Self;
    /// The selection indicator side: `size_2p5`, `size_3p5`, `size_4`, `size_5`.
    fn control_indicator(self, size: Size) -> Self;
    /// The inset to a raised inner plate: `p_0`, `p_0p5`, `p_0p5`, `p_1`.
    fn control_plate_inset(self, size: Size) -> Self;
    /// The avatar side: `size_5`, `size_5`, `size_6`, `size_8`.
    fn avatar_size(self, size: Size) -> Self;
    /// The switch track height: `h_3p5`, `h_5`, `h_5`, `h_6`.
    fn switch_track_height(self, size: Size) -> Self;
    /// The switch track width: `w_6`, `w_8`, `w_9`, `w_11`.
    fn switch_track_width(self, size: Size) -> Self;
    /// The switch knob side: `size_2`, `size_3`, `size_3p5`, `size_5`.
    fn switch_knob(self, size: Size) -> Self;
}

impl<E: Styled> ControlSizing for E {
    fn control_height(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.h_5(),
            Size::Small => self.h_7(),
            Size::Medium => self.h_8(),
            Size::Large => self.h_10(),
        }
    }

    fn control_width(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.w_5(),
            Size::Small => self.w_7(),
            Size::Medium => self.w_8(),
            Size::Large => self.w_10(),
        }
    }

    fn control_padding_x(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.px_1(),
            Size::Small => self.px_2(),
            Size::Medium => self.px_3(),
            Size::Large => self.px_4(),
        }
    }

    fn control_dense_padding_x(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.px_1(),
            Size::Small => self.px_2(),
            Size::Medium => self.px_2(),
            Size::Large => self.px_3(),
        }
    }

    fn control_text(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.text_xs(),
            Size::Small => self.text_xs(),
            Size::Medium => self.text_sm(),
            Size::Large => self.text_sm(),
        }
    }

    fn control_caption_text(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.text_xs(),
            Size::Small => self.text_xs(),
            Size::Medium => self.text_xs(),
            Size::Large => self.text_sm(),
        }
    }

    fn control_indicator(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.size_2p5(),
            Size::Small => self.size_3p5(),
            Size::Medium => self.size_4(),
            Size::Large => self.size_5(),
        }
    }

    fn control_plate_inset(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.p_0(),
            Size::Small => self.p_0p5(),
            Size::Medium => self.p_0p5(),
            Size::Large => self.p_1(),
        }
    }

    fn avatar_size(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.size_5(),
            Size::Small => self.size_5(),
            Size::Medium => self.size_6(),
            Size::Large => self.size_8(),
        }
    }

    fn switch_track_height(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.h_3p5(),
            Size::Small => self.h_5(),
            Size::Medium => self.h_5(),
            Size::Large => self.h_6(),
        }
    }

    fn switch_track_width(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.w_6(),
            Size::Small => self.w_8(),
            Size::Medium => self.w_9(),
            Size::Large => self.w_11(),
        }
    }

    fn switch_knob(self, size: Size) -> Self {
        match size {
            Size::XSmall => self.size_2(),
            Size::Small => self.size_3(),
            Size::Medium => self.size_3p5(),
            Size::Large => self.size_5(),
        }
    }
}

impl Size {
    /// The control height in rems; paints use the pixels this yields.
    pub fn control_height_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(1.25),
            Size::Small => rems(1.75),
            Size::Medium => rems(2.0),
            Size::Large => rems(2.5),
        }
    }

    /// The horizontal control padding in rems.
    pub fn padding_x_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.25),
            Size::Small => rems(0.5),
            Size::Medium => rems(0.75),
            Size::Large => rems(1.0),
        }
    }

    /// The tight horizontal control padding in rems.
    pub fn dense_padding_x_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.25),
            Size::Small => rems(0.5),
            Size::Medium => rems(0.5),
            Size::Large => rems(0.75),
        }
    }

    /// The label text size in rems, for geometry that layers on the text.
    pub fn text_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.75),
            Size::Small => rems(0.75),
            Size::Medium => rems(0.875),
            Size::Large => rems(1.0),
        }
    }

    /// The icon side in rems.
    pub fn icon_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.625),
            Size::Small => rems(0.875),
            Size::Medium => rems(1.0),
            Size::Large => rems(1.25),
        }
    }

    /// The icon side for icons inline with dense rows in rems.
    pub fn dense_icon_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.5),
            Size::Small => rems(0.75),
            Size::Medium => rems(0.75),
            Size::Large => rems(1.0),
        }
    }

    /// The selection indicator side in rems.
    pub fn indicator_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.625),
            Size::Small => rems(0.875),
            Size::Medium => rems(1.0),
            Size::Large => rems(1.25),
        }
    }

    /// The avatar side in rems.
    pub fn avatar_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(1.25),
            Size::Small => rems(1.25),
            Size::Medium => rems(1.5),
            Size::Large => rems(2.0),
        }
    }

    /// The inset between a control's edge and a raised plate in rems.
    pub fn plate_inset_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.0),
            Size::Small => rems(0.125),
            Size::Medium => rems(0.125),
            Size::Large => rems(0.25),
        }
    }

    /// The switch track height in rems.
    pub fn switch_track_height_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.875),
            Size::Small => rems(1.25),
            Size::Medium => rems(1.25),
            Size::Large => rems(1.5),
        }
    }

    /// The switch track width in rems.
    pub fn switch_track_width_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(1.5),
            Size::Small => rems(2.0),
            Size::Medium => rems(2.25),
            Size::Large => rems(2.75),
        }
    }

    /// The switch knob side in rems.
    pub fn switch_knob_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.5),
            Size::Small => rems(0.75),
            Size::Medium => rems(0.875),
            Size::Large => rems(1.25),
        }
    }

    /// The slider row height in rems.
    pub fn slider_row_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(1.5),
            Size::Small => rems(2.25),
            Size::Medium => rems(2.5),
            Size::Large => rems(3.0),
        }
    }

    /// The slider track height in rems.
    pub fn slider_track_rems(self) -> Rems {
        match self {
            Size::XSmall => rems(0.125),
            Size::Small => rems(0.25),
            Size::Medium => rems(0.25),
            Size::Large => rems(0.375),
        }
    }
}

/// A row whose children center on the cross axis.
#[must_use]
pub fn h_flex() -> Div {
    div().flex().flex_row().items_center()
}

/// A column whose children stack on the main axis.
#[must_use]
pub fn v_flex() -> Div {
    div().flex().flex_col()
}
