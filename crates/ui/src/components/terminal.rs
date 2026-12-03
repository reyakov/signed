//! Embedded terminal component backed by `gpui-libghostty`.

use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::sync::Arc;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::time::Duration;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use gpui::prelude::FluentBuilder as _;
use gpui::{Context, IntoElement, Render, Window};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use gpui::{
    Entity, Hsla, ParentElement as _, RenderImage, Rgba, SharedString, Styled as _, Subscription,
    Task, div,
};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use gpui_libghostty::{
    ClipboardOperation, TerminalColor, TerminalConfiguration, TerminalOptions, TerminalTheme,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::components::button::Button;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::components::common::{OverlayTracker, v_flex};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
use crate::components::empty_state::EmptyState;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::icons::{Icon, IconRole};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::theme::{ActiveTheme as _, ColorTokens, Oklch, Theme, ThemeVariant};

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(dead_code, deprecated)]
mod ghostty {
    gpui_libghostty::bind_gpui!(gpui);
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
const LIVENESS_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn format_shell_command(shell: &str) -> String {
    const METACHARS: &[char] = &['\'', '"', '\\', '$', '`', ';', '&', '|', '(', ')'];
    if shell
        .chars()
        .any(|character| character.is_whitespace() || METACHARS.contains(&character))
    {
        format!("'{}'", shell.replace('\'', "'\\''"))
    } else {
        shell.to_owned()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn default_shell() -> String {
    let fallback = if cfg!(target_os = "macos") {
        "/bin/zsh"
    } else {
        "/bin/sh"
    };
    let shell = std::env::var("SHELL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| fallback.to_owned());
    format_shell_command(&shell)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn hsla_to_terminal_color(color: Hsla) -> TerminalColor {
    let rgba = Rgba::from(color);
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    TerminalColor::new(channel(rgba.r), channel(rgba.g), channel(rgba.b))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn terminal_theme_from_ui(theme: &Theme) -> TerminalTheme {
    terminal_theme_from_tokens(theme.variant, &theme.colors)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn terminal_theme_from_tokens(variant: ThemeVariant, colors: &ColorTokens) -> TerminalTheme {
    let is_dark = variant == ThemeVariant::Dark;
    let bright_shift = if is_dark { 0.10 } else { -0.08 };
    let bright = |color: Hsla| {
        Oklch::from_hsla(color)
            .shifted(bright_shift, 1.05)
            .to_hsla()
    };

    let red = colors.destructive;
    let green = colors.success;
    let yellow = colors.warning;
    let blue = colors.primary;
    let cyan = colors.info;
    let magenta = Oklch {
        h: 310.0,
        ..Oklch::from_hsla(colors.destructive)
    }
    .to_hsla();

    let (black, bright_black, white, bright_white) = if is_dark {
        (
            colors.muted,
            colors.muted_foreground,
            Oklch::from_hsla(colors.muted_foreground)
                .mix(Oklch::from_hsla(colors.foreground), 0.65)
                .to_hsla(),
            colors.foreground,
        )
    } else {
        (
            colors.foreground,
            colors.muted_foreground,
            colors.muted,
            colors.background,
        )
    };

    let ansi = [
        black,
        red,
        green,
        yellow,
        blue,
        magenta,
        cyan,
        white,
        bright_black,
        bright(red),
        bright(green),
        bright(yellow),
        bright(blue),
        bright(magenta),
        bright(cyan),
        bright_white,
    ];

    TerminalTheme::new(
        hsla_to_terminal_color(colors.background),
        hsla_to_terminal_color(colors.foreground),
        ansi.map(hsla_to_terminal_color),
    )
}

/// An embedded interactive terminal view rooted at a working directory.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub struct TerminalView {
    working_directory: PathBuf,
    terminal: Option<Entity<ghostty::Terminal>>,
    applied_theme: Option<TerminalTheme>,
    error: Option<SharedString>,
    exited: bool,
    visible: bool,
    occluded: bool,
    snapshot: Option<Arc<RenderImage>>,
    liveness_task: Option<Task<()>>,
    _overlay_subscription: Option<Subscription>,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl TerminalView {
    /// Creates and spawns a terminal rooted at `working_directory`.
    pub fn new(working_directory: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let overlay_subscription = OverlayTracker::try_global(cx).map(|tracker| {
            cx.observe_in(&tracker, window, |this, tracker, window, cx| {
                let occluded = tracker.read(cx).has_open(window);
                this.sync_overlay(occluded, true, cx);
            })
        });

        let mut view = Self {
            working_directory,
            terminal: None,
            applied_theme: None,
            error: None,
            exited: false,
            visible: true,
            occluded: false,
            snapshot: None,
            liveness_task: None,
            _overlay_subscription: overlay_subscription,
        };
        view.spawn_terminal(window, cx);
        view
    }

    /// Restarts the shell process in the same working directory.
    pub fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.spawn_terminal(window, cx);
        cx.notify();
    }

    /// Focuses the native terminal surface when visible and unobstructed.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.visible || self.occluded {
            return;
        }
        if let Some(terminal) = &self.terminal {
            terminal.update(cx, |terminal, cx| terminal.focus(window, cx));
        }
    }

    /// Shows or hides the underlying native surface.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if !visible {
            self.snapshot = None;
        }
        if let Some(terminal) = &self.terminal {
            terminal.update(cx, |terminal, _| {
                terminal.set_visible(visible && !self.occluded);
            });
        }
        cx.notify();
    }

    /// Whether the shell process has exited.
    pub fn is_exited(&self) -> bool {
        self.exited
    }

    /// The working directory the shell was started in.
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    fn spawn_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let theme = terminal_theme_from_ui(cx.theme());
        let mut options = TerminalOptions::new(default_shell(), self.working_directory.clone());
        options.configuration = TerminalConfiguration::UserDefaultWithOverride(theme);
        options.quiet_login = true;
        options.focus_on_spawn = true;
        options.clipboard_approval = Some(Arc::new(|request| {
            request.operation == ClipboardOperation::Write
        }));

        match ghostty::Terminal::spawn(options, window, cx) {
            Ok(terminal) => {
                terminal.update(cx, |terminal, _| {
                    terminal.set_visible(self.visible && !self.occluded);
                });
                self.terminal = Some(terminal);
                self.applied_theme = Some(theme);
                self.error = None;
                self.exited = false;
                self.snapshot = None;
                self.liveness_task = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(LIVENESS_POLL_INTERVAL).await;
                        let Ok(alive) = this.update(cx, |this, cx| {
                            let alive = this
                                .terminal
                                .as_ref()
                                .is_some_and(|terminal| terminal.read(cx).is_alive());
                            if !alive {
                                this.exited = true;
                                cx.notify();
                            }
                            alive
                        }) else {
                            break;
                        };
                        if !alive {
                            break;
                        }
                    }
                }));
            }
            Err(message) => {
                self.terminal = None;
                self.applied_theme = None;
                self.error = Some(message.into());
                self.exited = false;
                self.snapshot = None;
                self.liveness_task = None;
            }
        }
    }

    fn sync_overlay(&mut self, occluded: bool, notify: bool, cx: &mut Context<Self>) {
        if self.occluded == occluded {
            return;
        }
        self.occluded = occluded;

        if occluded {
            if self.visible
                && let Some(terminal) = &self.terminal
            {
                let captured = terminal.update(cx, |terminal, _| {
                    let image = terminal.snapshot().ok();
                    terminal.set_visible(false);
                    image
                });
                self.snapshot = captured;
            }
        } else {
            self.snapshot = None;
            if self.visible
                && let Some(terminal) = &self.terminal
            {
                terminal.update(cx, |terminal, _| terminal.set_visible(true));
            }
        }

        if notify {
            cx.notify();
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let occluded =
            OverlayTracker::try_global(cx).is_some_and(|tracker| tracker.read(cx).has_open(window));
        self.sync_overlay(occluded, false, cx);

        let current_theme = terminal_theme_from_ui(cx.theme());
        if self.applied_theme.as_ref() != Some(&current_theme)
            && let Some(terminal) = &self.terminal
        {
            self.applied_theme = Some(current_theme);
            terminal.update(cx, |terminal, _| {
                if let Err(error) = terminal.update_theme(current_theme) {
                    log::warn!("failed to update terminal theme: {error}");
                }
            });
        }

        if let Some(error) = self.error.clone() {
            return v_flex()
                .size_full()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap_3()
                .p_4()
                .bg(cx.theme().colors.background)
                .child(
                    Icon::named(IconRole::Warning)
                        .large()
                        .color(cx.theme().colors.muted_foreground),
                )
                .child(
                    div()
                        .text_sm()
                        .text_center()
                        .text_color(cx.theme().colors.muted_foreground)
                        .child(error),
                )
                .child(
                    Button::new("terminal-retry")
                        .label("Retry")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.restart(window, cx);
                        })),
                )
                .into_any_element();
        }

        if self.occluded {
            return div()
                .size_full()
                .min_h_0()
                .bg(cx.theme().colors.background)
                .when_some(self.snapshot.clone(), |this, image| {
                    this.child(gpui::img(image).size_full())
                })
                .into_any_element();
        }

        if let Some(terminal) = self.terminal.clone() {
            return div()
                .size_full()
                .min_h_0()
                .bg(cx.theme().colors.background)
                .child(terminal)
                .into_any_element();
        }

        div().size_full().min_h_0().into_any_element()
    }
}

/// Fallback terminal placeholder on platforms without libghostty support.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub struct TerminalView {
    working_directory: PathBuf,
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl TerminalView {
    pub fn new(working_directory: PathBuf, _window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self { working_directory }
    }

    pub fn restart(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    pub fn focus(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    pub fn set_visible(&mut self, _visible: bool, _cx: &mut Context<Self>) {}

    pub fn is_exited(&self) -> bool {
        false
    }

    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        EmptyState::centered("Embedded terminal is supported on macOS and Linux (Wayland).")
    }
}
