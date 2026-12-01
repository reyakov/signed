//! Shared helpers for the editor's views: gutter cells, role colors and run
//! styles, code line text, selection tinting and language mapping.

use std::ops::Range;

use gpui::{
    App, HighlightStyle, Hsla, IntoElement, ParentElement as _, Styled as _, StyledText, div,
};

use crate::components::highlight::{Language, Line, Role};
use crate::theme::{ActiveTheme as _, CODE_GUTTER_WIDTH, ColorTokens, Ramps};

impl Role {
    /// Maps the role to the theme's semantic palette.
    pub(crate) fn color(self, colors: ColorTokens, ramps: Ramps) -> Hsla {
        match self {
            Role::Text => colors.foreground,
            Role::Keyword => ramps.primary.base,
            Role::String | Role::Escape => ramps.success.base,
            Role::Comment | Role::Punctuation => colors.muted_foreground,
            Role::Function | Role::Property => ramps.info.base,
            Role::Type => ramps.warning.base,
            Role::Number | Role::Constant => ramps.secondary.base,
            Role::Operator => colors.foreground,
            Role::Tag => ramps.destructive.base,
        }
    }

    /// Builds the highlight style for one run of a code view row.
    pub(crate) fn run_style(
        self,
        selected: bool,
        colors: ColorTokens,
        ramps: Ramps,
    ) -> HighlightStyle {
        HighlightStyle {
            color: Some(self.color(colors, ramps)),
            background_color: selected.then_some(colors.selection),
            ..Default::default()
        }
    }
}

impl Language {
    /// Maps a fence info string to a language.
    pub(crate) fn from_fence_info(info: &str) -> Option<Language> {
        match info.to_ascii_lowercase().as_str() {
            "plain" | "text" | "txt" => Some(Language::Plain),
            "rust" | "rs" => Some(Language::Rust),
            "typescript" | "ts" => Some(Language::TypeScript),
            "javascript" | "js" => Some(Language::JavaScript),
            "python" | "py" => Some(Language::Python),
            _ => None,
        }
    }
}

/// A gutter cell sized to the whole row.
pub(crate) fn gutter_cell<E>(cx: &App, color: Hsla, content: E) -> gpui::Div
where
    E: IntoElement,
{
    let theme = cx.theme();

    div()
        .size(CODE_GUTTER_WIDTH)
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .font_family(theme.mono_font)
        .text_xs()
        .line_height(gpui::relative(1.0))
        .text_color(color)
        .child(content)
}

/// One highlighted code line as styled text, roles resolved from the theme.
pub(crate) fn code_line(
    line: &Line,
    colors: ColorTokens,
    ramps: Ramps,
    selected: Option<Range<usize>>,
) -> StyledText {
    let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut offset = 0usize;

    for span in &line.spans {
        let end = offset + span.text.len();
        if span.role != Role::Text {
            highlights.push((
                offset..end,
                HighlightStyle {
                    color: Some(span.role.color(colors, ramps)),
                    ..Default::default()
                },
            ));
        }
        offset = end;
    }

    tint_selection(&mut highlights, selected, colors.selection);
    StyledText::new(line.text()).with_highlights(highlights)
}

pub(crate) fn tint_selection(
    highlights: &mut Vec<(Range<usize>, HighlightStyle)>,
    selected: Option<Range<usize>>,
    selection: Hsla,
) {
    let Some(selected) = selected else {
        return;
    };

    let tint = HighlightStyle {
        background_color: Some(selection),
        ..Default::default()
    };

    let mut tinted = Vec::with_capacity(highlights.len());
    // The unstyled gap in front of the run being read starts here.
    let mut gap_start = 0;

    for (range, style) in highlights.drain(..) {
        let end = range.end;

        // The gap takes the tint where the selection covers it.
        let covered = gap_start.max(selected.start)..range.start.min(selected.end);
        if !covered.is_empty() {
            tinted.push((covered, tint));
        }

        let covered = range.start.max(selected.start)..end.min(selected.end);
        if covered.is_empty() {
            tinted.push((range, style));
        } else {
            if range.start < covered.start {
                tinted.push((range.start..covered.start, style));
            }
            let covered_end = covered.end;
            tinted.push((covered, style.highlight(tint)));
            if covered_end < end {
                tinted.push((covered_end..end, style));
            }
        }

        gap_start = end;
    }

    let covered = gap_start.max(selected.start)..selected.end;
    if !covered.is_empty() {
        tinted.push((covered, tint));
    }

    *highlights = tinted;
}
