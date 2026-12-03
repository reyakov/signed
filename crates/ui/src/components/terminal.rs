//! Native GPUI embedded terminal component backed by `ghostty-vt` and `portable-pty`.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ghostty_vt::render::{CellIterator, CursorVisualStyle, RowId, RowIterator};
use ghostty_vt::screen::{CellWide, Screen};
use ghostty_vt::selection::{FormatOptions as SelectionFormatOptions, gesture as vt_gesture};
use ghostty_vt::style::{Palette, PaletteIndex, RgbColor, Style, StyleColor, Underline};
use ghostty_vt::terminal::{
    ColorScheme, Event as TerminalEvent, Mode, Point as TerminalPoint, PointCoordinate,
    ScrollViewport,
};
use ghostty_vt::{
    RenderState, Terminal as VtTerminal, TerminalOptions as VtTerminalOptions, focus as vt_focus,
    key as vt_key, mouse as vt_mouse, paste as vt_paste,
};
use gpui::{
    Action, App, Bounds, ClipboardItem, Context, CursorStyle as GpuiCursorStyle, Edges,
    FocusHandle, Font, FontStyle, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    KeyBinding, KeyBindingContextPredicate, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _, Pixels, Point,
    Render, Rgba, ScrollDelta, ScrollEvent, ShapedLine, SharedString, Size, StrikethroughStyle,
    Styled as _, Subscription, Task, TextAlign, TextRun, UnderlineStyle, Window, actions, canvas,
    div, fill, point, px, quad, size, transparent_black,
};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::components::button::Button;
use crate::components::common::{ResultLogErr as _, v_flex};
use crate::icons::{Icon, IconRole};
use crate::theme::{ActiveTheme as _, ColorTokens, MONO_ADVANCE_RATIO, Oklch, Theme, ThemeVariant};

/// The key context the terminal declares while it holds focus.
pub const TERMINAL_CONTEXT: &str = "Terminal";
const DEFAULT_COLS: u16 = 80;
const DEFAULT_ROWS: u16 = 24;
const DEFAULT_FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT_RATIO: f32 = 1.35;
const PTY_READ_CHUNK_BYTES: usize = 16 * 1024;
const PTY_CHANNEL_CAPACITY: usize = 64;
const SCROLL_LINES_PER_NOTCH: f32 = 3.0;
const DOUBLE_CLICK_INTERVAL: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE_PX: f64 = 5.0;

actions!(terminal, [Copy, Paste, SelectAll, Clear]);

enum PtyMessage {
    Output(Vec<u8>),
    Exited,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TerminalPalette {
    is_dark: bool,
    background: RgbColor,
    foreground: RgbColor,
    cursor: RgbColor,
    selection: Hsla,
    ansi: [RgbColor; 16],
}

impl TerminalPalette {
    fn from_theme(theme: &Theme) -> Self {
        Self::from_tokens(theme.variant, &theme.colors)
    }

    fn from_tokens(variant: ThemeVariant, colors: &ColorTokens) -> Self {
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
        ]
        .map(rgb_from_hsla);

        let background = rgb_from_hsla(colors.background);
        let foreground = rgb_from_hsla(colors.foreground);

        Self {
            is_dark,
            background,
            foreground,
            cursor: foreground,
            selection: colors.selection,
            ansi,
        }
    }

    fn build_256_palette(&self) -> Palette {
        let mut base = Palette::default();
        for (index, color) in self.ansi.iter().enumerate() {
            base.set(PaletteIndex(index as u8), *color);
        }
        Palette::generate(Some(&base), None, self.background, self.foreground, true)
    }

    fn apply_to(&self, terminal: &mut VtTerminal, writer: &flume::Sender<Vec<u8>>) {
        let palette = self.build_256_palette();
        let scheme = if self.is_dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        };

        terminal
            .set_default_bg_color(Some(self.background))
            .log_err();
        terminal
            .set_default_fg_color(Some(self.foreground))
            .log_err();
        terminal
            .set_default_cursor_color(Some(self.cursor))
            .log_err();
        terminal.set_default_color_palette(Some(palette)).log_err();
        terminal.set_color_scheme(Some(scheme));

        if terminal.mode(Mode::COLOR_SCHEME_REPORT).unwrap_or(false) {
            let mut buf = [0u8; 32];
            if let Ok(len) = scheme.encode_report(&mut buf)
                && len > 0
            {
                writer.try_send(buf[..len].to_vec()).log_err();
            }
        }
    }
}

fn rgb_from_hsla(color: Hsla) -> RgbColor {
    let rgba = Rgba::from(color);
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    RgbColor {
        r: channel(rgba.r),
        g: channel(rgba.g),
        b: channel(rgba.b),
    }
}

fn hsla_from_rgb(color: RgbColor) -> Hsla {
    Hsla::from(Rgba {
        r: f32::from(color.r) / 255.0,
        g: f32::from(color.g) / 255.0,
        b: f32::from(color.b) / 255.0,
        a: 1.0,
    })
}

fn default_shell_command() -> (String, Vec<String>) {
    #[cfg(windows)]
    {
        let program = std::env::var("COMSPEC")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "powershell.exe".to_owned());
        (program, Vec::new())
    }
    #[cfg(not(windows))]
    {
        let fallback = if cfg!(target_os = "macos") {
            "/bin/zsh"
        } else {
            "/bin/sh"
        };
        let program = std::env::var("SHELL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| fallback.to_owned());
        (program, vec!["-l".to_owned()])
    }
}

struct BgRun {
    start_col: u16,
    end_col: u16,
    color: Hsla,
}

struct TextSpan {
    start_col: u16,
    line: ShapedLine,
}

struct OverlineRun {
    start_col: u16,
    end_col: u16,
    color: Hsla,
}

struct CachedRow {
    selection: Option<(u16, u16)>,
    bg_runs: Vec<BgRun>,
    text_spans: Vec<TextSpan>,
    overlines: Vec<OverlineRun>,
}

#[derive(Clone, PartialEq)]
struct RowCacheKey {
    font_family: SharedString,
    font_size: Pixels,
    cell_width: Pixels,
    palette: TerminalPalette,
}

struct TerminalSession {
    terminal: VtTerminal,
    render_state: RenderState,
    row_iterator: RowIterator,
    cell_iterator: CellIterator,
    key_encoder: vt_key::Encoder,
    key_event: vt_key::Event,
    mouse_encoder: vt_mouse::Encoder,
    mouse_event: vt_mouse::Event,
    selection_gesture: vt_gesture::Gesture,
    press_event: vt_gesture::PressEvent,
    drag_event: vt_gesture::DragEvent,
    release_event: vt_gesture::ReleaseEvent,
    master: Box<dyn MasterPty + Send>,
    writer_tx: flume::Sender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    row_cache: HashMap<RowId, CachedRow>,
    row_cache_key: Option<RowCacheKey>,
    _reader_task: Task<()>,
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.selection_gesture.reset(&self.terminal);
        if let Err(error) = self.killer.kill() {
            log::debug!("terminal child already exited on drop: {error}");
        }
    }
}

impl TerminalSession {
    fn send_bytes(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Err(error) = self.writer_tx.send(bytes) {
            log::debug!("terminal pty writer closed: {error}");
        }
    }

    fn drain_events(&mut self, cx: &mut App) {
        let events: Vec<TerminalEvent> = self.terminal.events().collect();
        for event in events {
            match event {
                TerminalEvent::PtyWrite(bytes) => self.send_bytes(bytes),
                TerminalEvent::ClipboardWrite(write) => {
                    if let Some(text) = write.contents.iter().find_map(|content| {
                        (content.mime == "text/plain" || content.mime.starts_with("text/plain;"))
                            .then(|| String::from_utf8(content.data.clone()).ok())
                            .flatten()
                    }) {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                TerminalEvent::Bell
                | TerminalEvent::TitleChanged(_)
                | TerminalEvent::PwdChanged(_)
                | TerminalEvent::DesktopNotification { .. }
                | TerminalEvent::ProgressReport { .. }
                | TerminalEvent::RenderHold(_) => {}
            }
        }
    }

    fn resize(&mut self, cols: u16, rows: u16, cell_width_px: u32, cell_height_px: u32) {
        if let Err(error) = self
            .terminal
            .resize(cols, rows, cell_width_px, cell_height_px)
        {
            log::warn!("failed to resize ghostty terminal: {error}");
        }
        let pixel_width =
            (u32::from(cols).saturating_mul(cell_width_px)).min(u32::from(u16::MAX)) as u16;
        let pixel_height =
            (u32::from(rows).saturating_mul(cell_height_px)).min(u32::from(u16::MAX)) as u16;
        if let Err(error) = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width,
            pixel_height,
        }) {
            log::warn!("failed to resize pty: {error}");
        }
        self.row_cache.clear();
    }
}

/// A native GPUI embedded interactive terminal rooted at a working directory.
pub struct TerminalView {
    working_directory: PathBuf,
    focus_handle: FocusHandle,
    session: Option<TerminalSession>,
    error: Option<SharedString>,
    exited: bool,
    applied_palette: Option<TerminalPalette>,
    bounds: Cell<Bounds<Pixels>>,
    cell_size: Cell<Size<Pixels>>,
    grid_size: Cell<(u16, u16)>,
    scroll_remainder: f32,
    dragging_selection: bool,
    pressed_mouse_button: Option<MouseButton>,
    click_epoch: Instant,
    _subscriptions: Vec<Subscription>,
}

impl TerminalView {
    /// Registers keyboard shortcuts for focused terminal views.
    pub fn bind_keys(cx: &mut App) {
        let context = match KeyBindingContextPredicate::parse(TERMINAL_CONTEXT) {
            Ok(context) => Some(Rc::new(context)),
            Err(error) => {
                log::error!("failed to parse terminal key context: {error}");
                return;
            }
        };

        type BindingSpec = (&'static str, fn() -> Box<dyn Action>);
        #[cfg(target_os = "macos")]
        let specs: &[BindingSpec] = &[
            ("cmd-c", || Box::new(Copy)),
            ("cmd-v", || Box::new(Paste)),
            ("cmd-a", || Box::new(SelectAll)),
            ("cmd-k", || Box::new(Clear)),
        ];
        #[cfg(not(target_os = "macos"))]
        let specs: &[BindingSpec] = &[
            ("ctrl-shift-c", || Box::new(Copy)),
            ("ctrl-shift-v", || Box::new(Paste)),
            ("ctrl-shift-a", || Box::new(SelectAll)),
        ];
        let bindings: Vec<KeyBinding> = specs
            .iter()
            .filter_map(|(keystroke, build_action)| {
                match KeyBinding::load(keystroke, build_action(), context.clone(), false, None, cx)
                {
                    Ok(binding) => Some(binding),
                    Err(error) => {
                        log::error!("failed to parse terminal keybinding `{keystroke}`: {error}");
                        None
                    }
                }
            })
            .collect();
        cx.bind_keys(bindings);
    }

    /// Creates and spawns a terminal rooted at `working_directory`.
    pub fn new(working_directory: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle().tab_stop(true);
        let subscriptions = vec![
            cx.on_focus(&focus_handle, window, |this, _, cx| {
                this.send_focus_report(true);
                cx.notify();
            }),
            cx.on_blur(&focus_handle, window, |this, _, cx| {
                this.send_focus_report(false);
                cx.notify();
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                let focused = this.focus_handle.is_focused(window) && window.is_window_active();
                this.send_focus_report(focused);
                cx.notify();
            }),
        ];

        let mut view = Self {
            working_directory,
            focus_handle: focus_handle.clone(),
            session: None,
            error: None,
            exited: false,
            applied_palette: None,
            bounds: Cell::new(Bounds::default()),
            cell_size: Cell::new(size(px(8.0), px(18.0))),
            grid_size: Cell::new((DEFAULT_COLS, DEFAULT_ROWS)),
            scroll_remainder: 0.0,
            dragging_selection: false,
            pressed_mouse_button: None,
            click_epoch: Instant::now(),
            _subscriptions: subscriptions,
        };
        view.spawn_session(window, cx);
        focus_handle.focus(window, cx);
        view
    }

    /// Restarts the shell process in the same working directory.
    pub fn restart(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.spawn_session(window, cx);
        self.focus(window, cx);
        cx.notify();
    }

    /// Focuses the terminal view.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_handle.focus(window, cx);
    }

    /// Whether the shell process has exited.
    pub fn is_exited(&self) -> bool {
        self.exited
    }

    /// The working directory the shell was started in.
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    fn spawn_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let palette = TerminalPalette::from_theme(cx.theme());
        let (cols, rows) = self.grid_size.get();
        let cell = self.cell_size.get();
        let scale = window.scale_factor();
        let cell_width_px = (f32::from(cell.width) * scale).round().max(1.0) as u32;
        let cell_height_px = (f32::from(cell.height) * scale).round().max(1.0) as u32;

        match Self::create_session(
            &self.working_directory,
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            &palette,
            cx,
        ) {
            Ok(session) => {
                self.session = Some(session);
                self.applied_palette = Some(palette);
                self.error = None;
                self.exited = false;
                self.dragging_selection = false;
                self.pressed_mouse_button = None;
            }
            Err(message) => {
                self.session = None;
                self.applied_palette = None;
                self.error = Some(message.into());
                self.exited = false;
            }
        }
    }

    fn create_session(
        working_directory: &Path,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        palette: &TerminalPalette,
        cx: &mut Context<Self>,
    ) -> Result<TerminalSession, String> {
        let mut terminal = VtTerminal::new(VtTerminalOptions {
            cols,
            rows,
            ..Default::default()
        })
        .map_err(|error| format!("initialize ghostty terminal: {error}"))?;

        #[cfg(windows)]
        terminal.set_resize_pull_scrollback(false).log_err();

        terminal
            .resize(cols, rows, cell_width_px, cell_height_px)
            .map_err(|error| format!("initialize terminal size: {error}"))?;

        let render_state =
            RenderState::new().map_err(|error| format!("initialize render state: {error}"))?;
        let row_iterator =
            RowIterator::new().map_err(|error| format!("initialize row iterator: {error}"))?;
        let cell_iterator =
            CellIterator::new().map_err(|error| format!("initialize cell iterator: {error}"))?;
        let key_encoder =
            vt_key::Encoder::new().map_err(|error| format!("initialize key encoder: {error}"))?;
        let key_event =
            vt_key::Event::new().map_err(|error| format!("initialize key event: {error}"))?;
        let mouse_encoder = vt_mouse::Encoder::new()
            .map_err(|error| format!("initialize mouse encoder: {error}"))?;
        let mouse_event =
            vt_mouse::Event::new().map_err(|error| format!("initialize mouse event: {error}"))?;
        let selection_gesture = vt_gesture::Gesture::new()
            .map_err(|error| format!("initialize selection gesture: {error}"))?;
        let press_event = vt_gesture::PressEvent::new()
            .map_err(|error| format!("initialize press gesture event: {error}"))?;
        let drag_event = vt_gesture::DragEvent::new()
            .map_err(|error| format!("initialize drag gesture event: {error}"))?;
        let release_event = vt_gesture::ReleaseEvent::new()
            .map_err(|error| format!("initialize release gesture event: {error}"))?;

        let pixel_width =
            (u32::from(cols).saturating_mul(cell_width_px)).min(u32::from(u16::MAX)) as u16;
        let pixel_height =
            (u32::from(rows).saturating_mul(cell_height_px)).min(u32::from(u16::MAX)) as u16;
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width,
                pixel_height,
            })
            .map_err(|error| format!("open pty: {error}"))?;

        let (shell_program, shell_args) = default_shell_command();
        let mut command = CommandBuilder::new(&shell_program);
        for arg in &shell_args {
            command.arg(arg);
        }
        command.cwd(working_directory);
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "Signed");
        match ghostty_vt::terminfo::dir() {
            Ok(dir) => {
                command.env("TERM", ghostty_vt::terminfo::TERM);
                command.env("TERMINFO", dir);
            }
            Err(_) => {
                command.env("TERM", "xterm-256color");
            }
        }
        if let Ok(resources_dir) = ghostty_vt::shell_integration::resources_dir() {
            command.env("GHOSTTY_RESOURCES_DIR", resources_dir);
        }

        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| format!("spawn shell `{shell_program}`: {error}"))?;
        drop(pair.slave);

        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| format!("open pty reader: {error}"))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|error| format!("open pty writer: {error}"))?;

        let (writer_tx, writer_rx) = flume::unbounded::<Vec<u8>>();
        palette.apply_to(&mut terminal, &writer_tx);

        std::thread::Builder::new()
            .name("signed-terminal-writer".to_owned())
            .spawn(move || {
                while let Ok(bytes) = writer_rx.recv() {
                    if writer.write_all(&bytes).is_err() {
                        break;
                    }
                    if let Err(error) = writer.flush() {
                        log::debug!("terminal pty flush failed: {error}");
                        break;
                    }
                }
            })
            .map_err(|error| format!("spawn pty writer thread: {error}"))?;

        let (output_tx, output_rx) = flume::bounded::<PtyMessage>(PTY_CHANNEL_CAPACITY);
        std::thread::Builder::new()
            .name("signed-terminal-reader".to_owned())
            .spawn(move || {
                let mut buffer = [0u8; PTY_READ_CHUNK_BYTES];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if output_tx
                                .send(PtyMessage::Output(buffer[..count].to_vec()))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
                if let Err(error) = child.wait() {
                    log::debug!("terminal child wait failed: {error}");
                }
                if let Err(error) = output_tx.send(PtyMessage::Exited) {
                    log::debug!("terminal exit notification dropped: {error}");
                }
            })
            .map_err(|error| format!("spawn pty reader thread: {error}"))?;

        let reader_task = cx.spawn(async move |this, cx| {
            while let Ok(first) = output_rx.recv_async().await {
                let mut chunks = Vec::new();
                let mut exited = false;
                match first {
                    PtyMessage::Output(bytes) => chunks.push(bytes),
                    PtyMessage::Exited => exited = true,
                }
                while let Ok(next) = output_rx.try_recv() {
                    match next {
                        PtyMessage::Output(bytes) => chunks.push(bytes),
                        PtyMessage::Exited => exited = true,
                    }
                }

                let updated = this.update(cx, |this, cx| {
                    if let Some(session) = &mut this.session {
                        for bytes in &chunks {
                            session.terminal.vt_write(bytes);
                        }
                        session.drain_events(cx);
                    }
                    if exited {
                        this.exited = true;
                    }
                    cx.notify();
                });

                if updated.is_err() || exited {
                    break;
                }
            }
        });

        Ok(TerminalSession {
            terminal,
            render_state,
            row_iterator,
            cell_iterator,
            key_encoder,
            key_event,
            mouse_encoder,
            mouse_event,
            selection_gesture,
            press_event,
            drag_event,
            release_event,
            master: pair.master,
            writer_tx,
            killer,
            row_cache: HashMap::new(),
            row_cache_key: None,
            _reader_task: reader_task,
        })
    }

    fn send_focus_report(&mut self, focused: bool) {
        let Some(session) = &self.session else {
            return;
        };
        if !session.terminal.mode(Mode::FOCUS_EVENT).unwrap_or(false) {
            return;
        }
        let event = if focused {
            vt_focus::Event::Gained
        } else {
            vt_focus::Event::Lost
        };
        let mut buf = [0u8; 8];
        if let Ok(len) = event.encode(&mut buf)
            && len > 0
        {
            session.send_bytes(buf[..len].to_vec());
        }
    }

    fn copy_selection(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.session else {
            return;
        };
        let options = SelectionFormatOptions::new()
            .with_unwrap(true)
            .with_trim(true);
        if let Ok(Some(bytes)) = session.terminal.format_selection_alloc(options) {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
    }

    fn paste_clipboard(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &mut self.session else {
            return;
        };
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        if text.is_empty() {
            return;
        }
        let bracketed = session
            .terminal
            .mode(Mode::BRACKETED_PASTE)
            .unwrap_or(false);
        let mut data = text.into_bytes();
        let encoded = encode_paste_bytes(&mut data, bracketed);
        if !encoded.is_empty() {
            session.terminal.set_selection(None).log_err();
            session.terminal.scroll_viewport(ScrollViewport::Bottom);
            session.send_bytes(encoded);
            cx.notify();
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.session else {
            return;
        };
        if let Ok(Some(selection)) = session.terminal.select_all() {
            session.terminal.set_selection(Some(&selection)).log_err();
            cx.notify();
        }
    }

    fn clear_terminal(&mut self, _: &Clear, _: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &mut self.session else {
            return;
        };
        session.terminal.set_selection(None).log_err();
        session.terminal.scroll_viewport(ScrollViewport::Bottom);
        session.send_bytes(vec![0x0c]);
        cx.notify();
    }

    fn handle_key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        // Leave platform shortcuts (e.g. Cmd+Q, Cmd+W, Cmd+1) to the application/OS.
        if event.keystroke.modifiers.platform {
            return;
        }

        let Some(session) = &mut self.session else {
            return;
        };

        // Shift+PageUp/PageDown/Home/End navigate scrollback on the primary screen.
        if event.keystroke.modifiers.shift
            && !event.keystroke.modifiers.control
            && !event.keystroke.modifiers.alt
            && session.terminal.active_screen().ok() == Some(Screen::Primary)
        {
            let rows = usize::from(self.grid_size.get().1.max(1));
            let scroll = match event.keystroke.key.as_str() {
                "pageup" => Some(ScrollViewport::Delta(-(rows as isize))),
                "pagedown" => Some(ScrollViewport::Delta(rows as isize)),
                "home" => Some(ScrollViewport::Top),
                "end" => Some(ScrollViewport::Bottom),
                _ => None,
            };
            if let Some(scroll) = scroll {
                session.terminal.scroll_viewport(scroll);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }

        let action = if event.is_held {
            vt_key::Action::Repeat
        } else {
            vt_key::Action::Press
        };
        let encoded = encode_keystroke(
            &session.terminal,
            &mut session.key_encoder,
            &mut session.key_event,
            action,
            &event.keystroke,
        );
        if !encoded.is_empty() {
            session.terminal.set_selection(None).log_err();
            session.terminal.scroll_viewport(ScrollViewport::Bottom);
            session.send_bytes(encoded);
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn handle_key_up(&mut self, event: &KeyUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.platform {
            return;
        }
        let Some(session) = &mut self.session else {
            return;
        };
        let encoded = encode_keystroke(
            &session.terminal,
            &mut session.key_encoder,
            &mut session.key_event,
            vt_key::Action::Release,
            &event.keystroke,
        );
        if !encoded.is_empty() {
            session.send_bytes(encoded);
            cx.stop_propagation();
        }
    }

    fn surface_position(&self, position: Point<Pixels>, scale: f32) -> (f64, f64) {
        let bounds = self.bounds.get();
        let x = (f32::from(position.x - bounds.origin.x).max(0.0) * scale) as f64;
        let y = (f32::from(position.y - bounds.origin.y).max(0.0) * scale) as f64;
        (x, y)
    }

    fn viewport_coordinate(&self, position: Point<Pixels>) -> PointCoordinate {
        let bounds = self.bounds.get();
        let cell = self.cell_size.get();
        let (cols, rows) = self.grid_size.get();
        let col = if f32::from(cell.width) > 0.0 {
            ((position.x - bounds.origin.x) / cell.width)
                .floor()
                .clamp(0.0, f32::from(cols.saturating_sub(1))) as u16
        } else {
            0
        };
        let row = if f32::from(cell.height) > 0.0 {
            ((position.y - bounds.origin.y) / cell.height)
                .floor()
                .clamp(0.0, f32::from(rows.saturating_sub(1))) as u32
        } else {
            0
        };
        PointCoordinate { x: col, y: row }
    }

    fn mouse_encoder_size(&self, scale: f32) -> vt_mouse::EncoderSize {
        let bounds = self.bounds.get();
        let cell = self.cell_size.get();
        vt_mouse::EncoderSize {
            screen_width: (f32::from(bounds.size.width) * scale).round().max(1.0) as u32,
            screen_height: (f32::from(bounds.size.height) * scale).round().max(1.0) as u32,
            cell_width: (f32::from(cell.width) * scale).round().max(1.0) as u32,
            cell_height: (f32::from(cell.height) * scale).round().max(1.0) as u32,
            padding_top: 0,
            padding_bottom: 0,
            padding_right: 0,
            padding_left: 0,
        }
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        let scale = window.scale_factor();
        let (sx, sy) = self.surface_position(event.position, scale);
        let coord = self.viewport_coordinate(event.position);
        let encoder_size = self.mouse_encoder_size(scale);

        let Some(session) = &mut self.session else {
            return;
        };

        let track_mouse =
            !event.modifiers.shift && session.terminal.is_mouse_tracking().unwrap_or(false);
        if track_mouse {
            self.pressed_mouse_button = Some(event.button);
            if let Some(bytes) = encode_mouse_event(
                &session.terminal,
                &mut session.mouse_encoder,
                &mut session.mouse_event,
                encoder_size,
                true,
                vt_mouse::Action::Press,
                map_mouse_button(event.button),
                event.modifiers,
                sx as f32,
                sy as f32,
            ) {
                session.send_bytes(bytes);
            }
            cx.stop_propagation();
            return;
        }

        if event.button == MouseButton::Left {
            self.dragging_selection = true;
            if let Ok(grid_ref) = session.terminal.grid_ref(TerminalPoint::Viewport(coord)) {
                let elapsed = self.click_epoch.elapsed();
                session.press_event.set_position(sx, sy).log_err();
                session.press_event.set_time(elapsed).log_err();
                session
                    .press_event
                    .set_repeat_interval(DOUBLE_CLICK_INTERVAL)
                    .log_err();
                session
                    .press_event
                    .set_repeat_distance(DOUBLE_CLICK_DISTANCE_PX * f64::from(scale))
                    .log_err();
                match session.press_event.apply(
                    &mut session.selection_gesture,
                    &session.terminal,
                    grid_ref,
                ) {
                    Ok(Some(selection)) => {
                        session.terminal.set_selection(Some(&selection)).log_err();
                    }
                    Ok(None) => {
                        session.terminal.set_selection(None).log_err();
                    }
                    Err(error) => {
                        log::warn!("failed to apply selection press gesture: {error}");
                    }
                }
                cx.notify();
            }
            cx.stop_propagation();
        }
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scale = window.scale_factor();
        let (sx, sy) = self.surface_position(event.position, scale);
        let coord = self.viewport_coordinate(event.position);
        let encoder_size = self.mouse_encoder_size(scale);
        let cell = self.cell_size.get();
        let bounds = self.bounds.get();
        let dragging_selection = self.dragging_selection;
        let pressed_button = self.pressed_mouse_button.or(event.pressed_button);

        let Some(session) = &mut self.session else {
            return;
        };

        if !dragging_selection
            && !event.modifiers.shift
            && session.terminal.is_mouse_tracking().unwrap_or(false)
        {
            if let Some(bytes) = encode_mouse_event(
                &session.terminal,
                &mut session.mouse_encoder,
                &mut session.mouse_event,
                encoder_size,
                pressed_button.is_some(),
                vt_mouse::Action::Motion,
                pressed_button.and_then(map_mouse_button),
                event.modifiers,
                sx as f32,
                sy as f32,
            ) {
                session.send_bytes(bytes);
            }
            return;
        }

        if dragging_selection
            && event.dragging()
            && let Ok(grid_ref) = session.terminal.grid_ref(TerminalPoint::Viewport(coord))
        {
            let geometry = vt_gesture::Geometry {
                columns: u32::from(session.terminal.cols().unwrap_or(1).max(1)),
                cell_width: (f32::from(cell.width) * scale).round().max(1.0) as u32,
                padding_left: 0,
                screen_height: (f32::from(bounds.size.height) * scale).round().max(1.0) as u32,
            };
            session.drag_event.set_position(sx, sy).log_err();
            session
                .drag_event
                .set_rectangle(event.modifiers.alt)
                .log_err();
            if let Ok(selection) = session.drag_event.apply(
                &mut session.selection_gesture,
                &session.terminal,
                grid_ref,
                geometry,
            ) {
                session.terminal.set_selection(selection.as_ref()).log_err();
                cx.notify();
            }
        }
    }

    fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let scale = window.scale_factor();
        let (sx, sy) = self.surface_position(event.position, scale);
        let coord = self.viewport_coordinate(event.position);
        let encoder_size = self.mouse_encoder_size(scale);
        let was_dragging = self.dragging_selection;
        let had_mouse_button = self.pressed_mouse_button.take();

        let Some(session) = &mut self.session else {
            return;
        };

        if was_dragging && event.button == MouseButton::Left {
            self.dragging_selection = false;
            let grid_ref = session
                .terminal
                .grid_ref(TerminalPoint::Viewport(coord))
                .ok();
            session
                .release_event
                .apply(&mut session.selection_gesture, &session.terminal, grid_ref)
                .log_err();
            cx.notify();
            return;
        }

        if had_mouse_button.is_some()
            && !event.modifiers.shift
            && session.terminal.is_mouse_tracking().unwrap_or(false)
        {
            if let Some(bytes) = encode_mouse_event(
                &session.terminal,
                &mut session.mouse_encoder,
                &mut session.mouse_event,
                encoder_size,
                false,
                vt_mouse::Action::Release,
                map_mouse_button(event.button),
                event.modifiers,
                sx as f32,
                sy as f32,
            ) {
                session.send_bytes(bytes);
            }
            cx.stop_propagation();
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let cell_height = f32::from(self.cell_size.get().height).max(1.0);
        let delta_lines = match event.delta {
            ScrollDelta::Lines(delta) => delta.y * SCROLL_LINES_PER_NOTCH,
            ScrollDelta::Pixels(delta) => f32::from(delta.y) / cell_height,
        };
        self.scroll_remainder += delta_lines;
        let lines = self.scroll_remainder.trunc() as isize;
        if lines == 0 {
            return;
        }
        self.scroll_remainder -= lines as f32;

        let scale = window.scale_factor();
        let (sx, sy) = self.surface_position(event.position, scale);
        let encoder_size = self.mouse_encoder_size(scale);

        let Some(session) = &mut self.session else {
            return;
        };

        if !event.modifiers.shift && session.terminal.is_mouse_tracking().unwrap_or(false) {
            let button = if lines > 0 {
                vt_mouse::Button::Four
            } else {
                vt_mouse::Button::Five
            };
            let steps = lines.unsigned_abs().min(10);
            for _ in 0..steps {
                if let Some(bytes) = encode_mouse_event(
                    &session.terminal,
                    &mut session.mouse_encoder,
                    &mut session.mouse_event,
                    encoder_size,
                    false,
                    vt_mouse::Action::Press,
                    Some(button),
                    event.modifiers,
                    sx as f32,
                    sy as f32,
                ) {
                    session.send_bytes(bytes);
                }
            }
            cx.stop_propagation();
            return;
        }

        if session.terminal.active_screen().ok() == Some(Screen::Alternate)
            && session.terminal.mode(Mode::ALT_SCROLL).unwrap_or(false)
        {
            let app_cursor = session.terminal.mode(Mode::DECCKM).unwrap_or(false);
            let seq: &[u8] = match (lines > 0, app_cursor) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            let steps = lines.unsigned_abs().min(10);
            let mut out = Vec::with_capacity(seq.len() * steps);
            for _ in 0..steps {
                out.extend_from_slice(seq);
            }
            session.send_bytes(out);
            cx.stop_propagation();
            return;
        }

        // Positive scroll delta moves viewport upward into history (negative viewport delta).
        session
            .terminal
            .scroll_viewport(ScrollViewport::Delta(-lines));
        cx.stop_propagation();
        cx.notify();
    }

    fn paint_terminal(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        self.bounds.set(bounds);
        let theme = cx.theme();
        let palette = TerminalPalette::from_theme(theme);
        let font_family: SharedString = theme.mono_font.into();
        let font_size = px(DEFAULT_FONT_SIZE);
        let base_font = Font {
            family: font_family.clone(),
            ..Default::default()
        };
        let font_id = window.text_system().resolve_font(&base_font);
        let cell_width = window
            .text_system()
            .advance(font_id, font_size, 'M')
            .map(|advance| advance.width)
            .unwrap_or(font_size * MONO_ADVANCE_RATIO)
            .ceil()
            .max(px(4.0));
        let cell_height = (font_size * LINE_HEIGHT_RATIO).ceil().max(px(8.0));
        self.cell_size.set(size(cell_width, cell_height));

        let cols = (f32::from(bounds.size.width) / f32::from(cell_width))
            .floor()
            .clamp(2.0, f32::from(u16::MAX)) as u16;
        let rows = (f32::from(bounds.size.height) / f32::from(cell_height))
            .floor()
            .clamp(1.0, f32::from(u16::MAX)) as u16;

        let Some(session) = &mut self.session else {
            return;
        };

        if self.applied_palette.as_ref() != Some(&palette) {
            self.applied_palette = Some(palette);
            palette.apply_to(&mut session.terminal, &session.writer_tx);
        }

        if self.grid_size.get() != (cols, rows) {
            self.grid_size.set((cols, rows));
            let scale = window.scale_factor();
            let cell_width_px = (f32::from(cell_width) * scale).round().max(1.0) as u32;
            let cell_height_px = (f32::from(cell_height) * scale).round().max(1.0) as u32;
            session.resize(cols, rows, cell_width_px, cell_height_px);
            session.drain_events(cx);
        }

        let cache_key = RowCacheKey {
            font_family: font_family.clone(),
            font_size,
            cell_width,
            palette,
        };

        if session.row_cache_key.as_ref() != Some(&cache_key) {
            session.row_cache.clear();
            session.row_cache_key = Some(cache_key);
        }

        let Ok(snapshot) = session.render_state.update(&session.terminal) else {
            return;
        };
        let Ok(colors) = snapshot.colors() else {
            return;
        };
        let cursor = snapshot.cursor().ok();
        let default_bg = hsla_from_rgb(colors.background);
        let default_fg = hsla_from_rgb(colors.foreground);

        window.paint_quad(fill(bounds, default_bg));

        let mut seen_rows = HashSet::with_capacity(usize::from(rows));
        let mut frame_rows: Vec<(usize, RowId)> = Vec::with_capacity(usize::from(rows));

        if let Ok(mut row_iter) = session.row_iterator.update(&snapshot) {
            let mut row_index: usize = 0;
            while let Some(row) = row_iter.next() {
                let row_id = row.id().unwrap_or_default();
                let row_dirty = row.dirty().unwrap_or(true);
                let selection = row
                    .selection()
                    .ok()
                    .flatten()
                    .map(|sel| (sel.start_x, sel.end_x));

                let needs_rebuild = row_dirty
                    || row_id.is_none()
                    || session
                        .row_cache
                        .get(&row_id)
                        .is_none_or(|cached| cached.selection != selection);

                if needs_rebuild {
                    let built = build_cached_row(
                        row,
                        &mut session.cell_iterator,
                        selection,
                        &colors,
                        palette.selection,
                        &base_font,
                        font_size,
                        cell_width,
                        window,
                    );
                    if !row_id.is_none() {
                        session.row_cache.insert(row_id, built);
                    } else {
                        paint_cached_row(
                            &built,
                            bounds.origin,
                            row_index,
                            cell_width,
                            cell_height,
                            window,
                            cx,
                        );
                    }
                }

                if !row_id.is_none() {
                    seen_rows.insert(row_id);
                    frame_rows.push((row_index, row_id));
                }
                row_index += 1;
            }
        }

        snapshot.clean().log_err();
        session.row_cache.retain(|id, _| seen_rows.contains(id));

        for (row_index, row_id) in frame_rows {
            if let Some(cached) = session.row_cache.get(&row_id) {
                paint_cached_row(
                    cached,
                    bounds.origin,
                    row_index,
                    cell_width,
                    cell_height,
                    window,
                    cx,
                );
            }
        }

        if let Some(cursor) = cursor
            && cursor.visible
            && let Some(viewport) = cursor.viewport
        {
            let focused = self.focus_handle.is_focused(window) && window.is_window_active();
            let cursor_color = colors.cursor.map(hsla_from_rgb).unwrap_or(default_fg);
            let origin = point(
                bounds.origin.x + cell_width * f32::from(viewport.x),
                bounds.origin.y + cell_height * f32::from(viewport.y),
            );
            let cell_bounds = Bounds::new(origin, size(cell_width, cell_height));

            if !focused || cursor.visual_style == CursorVisualStyle::BlockHollow {
                window.paint_quad(quad(
                    cell_bounds,
                    px(0.),
                    transparent_black(),
                    Edges::all(px(1.)),
                    cursor_color,
                    gpui::BorderStyle::Solid,
                ));
            } else {
                match cursor.visual_style {
                    CursorVisualStyle::Block => {
                        window.paint_quad(fill(cell_bounds, cursor_color.alpha(0.65)));
                    }
                    CursorVisualStyle::Bar => {
                        let bar = Bounds::new(origin, size(px(2.), cell_height));
                        window.paint_quad(fill(bar, cursor_color));
                    }
                    CursorVisualStyle::Underline => {
                        let underline = Bounds::new(
                            point(origin.x, origin.y + cell_height - px(2.)),
                            size(cell_width, px(2.)),
                        );
                        window.paint_quad(fill(underline, cursor_color));
                    }
                    _ => {
                        window.paint_quad(fill(cell_bounds, cursor_color.alpha(0.65)));
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_cached_row(
    row: &ghostty_vt::render::RowIteration<'_>,
    cell_iterator: &mut CellIterator,
    selection: Option<(u16, u16)>,
    colors: &ghostty_vt::render::Colors,
    selection_bg: Hsla,
    base_font: &Font,
    font_size: Pixels,
    cell_width: Pixels,
    window: &Window,
) -> CachedRow {
    let mut bg_runs: Vec<BgRun> = Vec::new();
    let mut text_spans: Vec<TextSpan> = Vec::new();
    let mut overlines: Vec<OverlineRun> = Vec::new();

    let mut narrow_start_col: Option<u16> = None;
    let mut narrow_text = String::new();
    let mut narrow_runs: Vec<TextRun> = Vec::new();
    let mut pending_spaces: usize = 0;

    let flush_narrow = |start_col: &mut Option<u16>,
                        text: &mut String,
                        runs: &mut Vec<TextRun>,
                        pending: &mut usize,
                        spans: &mut Vec<TextSpan>| {
        *pending = 0;
        if let Some(col) = start_col.take()
            && !text.is_empty()
            && !runs.is_empty()
        {
            let line = window.text_system().shape_line(
                SharedString::from(std::mem::take(text)),
                font_size,
                runs,
                Some(cell_width),
            );
            spans.push(TextSpan {
                start_col: col,
                line,
            });
            runs.clear();
        } else {
            text.clear();
            runs.clear();
        }
    };

    if let Ok(mut cells) = cell_iterator.update(row) {
        let mut col: u16 = 0;
        let mut grapheme = String::new();

        while let Some(cell) = cells.next() {
            let raw_cell = cell.raw_cell().ok();
            let wide = raw_cell
                .and_then(|raw| raw.wide().ok())
                .unwrap_or(CellWide::Narrow);
            let has_styling = cell.has_styling().unwrap_or(false);
            let style = if has_styling {
                cell.style().unwrap_or_default()
            } else {
                Style::default()
            };

            let fg_rgb = cell.fg_color().ok().flatten().unwrap_or(colors.foreground);
            let bg_rgb = cell.bg_color().ok().flatten();
            let (effective_fg, effective_bg) = if style.inverse {
                (bg_rgb.unwrap_or(colors.background), Some(fg_rgb))
            } else {
                (fg_rgb, bg_rgb)
            };

            let is_selected = selection.is_some_and(|(start, end)| col >= start && col <= end);
            let bg = if is_selected {
                Some(selection_bg)
            } else {
                effective_bg.map(hsla_from_rgb)
            };
            if let Some(bg_color) = bg {
                if let Some(last) = bg_runs.last_mut()
                    && last.end_col == col
                    && last.color == bg_color
                {
                    last.end_col = col.saturating_add(1);
                } else {
                    bg_runs.push(BgRun {
                        start_col: col,
                        end_col: col.saturating_add(1),
                        color: bg_color,
                    });
                }
            }

            let mut fg = hsla_from_rgb(effective_fg);
            if style.faint {
                fg.a *= 0.6;
            }
            if style.invisible {
                fg.a = 0.0;
            }

            if style.overline {
                if let Some(last) = overlines.last_mut()
                    && last.end_col == col
                    && last.color == fg
                {
                    last.end_col = col.saturating_add(1);
                } else {
                    overlines.push(OverlineRun {
                        start_col: col,
                        end_col: col.saturating_add(1),
                        color: fg,
                    });
                }
            }

            match wide {
                CellWide::SpacerTail | CellWide::SpacerHead => {}
                CellWide::Wide => {
                    flush_narrow(
                        &mut narrow_start_col,
                        &mut narrow_text,
                        &mut narrow_runs,
                        &mut pending_spaces,
                        &mut text_spans,
                    );
                    grapheme.clear();
                    cell.graphemes_utf8(&mut grapheme).log_err();
                    if !grapheme.is_empty() && !style.invisible {
                        let run = build_text_run(grapheme.len(), base_font, &style, fg, colors);
                        let line = window.text_system().shape_line(
                            SharedString::from(grapheme.clone()),
                            font_size,
                            &[run],
                            None,
                        );
                        text_spans.push(TextSpan {
                            start_col: col,
                            line,
                        });
                    }
                }
                CellWide::Narrow => {
                    grapheme.clear();
                    cell.graphemes_utf8(&mut grapheme).log_err();
                    let has_decoration = style.underline != Underline::None || style.strikethrough;
                    let is_blank = (grapheme.is_empty() || grapheme == " ") && !has_decoration;

                    if is_blank {
                        if narrow_start_col.is_some() {
                            pending_spaces += 1;
                        }
                    } else {
                        if narrow_start_col.is_none() {
                            narrow_start_col = Some(col);
                        } else if pending_spaces > 0 {
                            let space_run = TextRun {
                                len: pending_spaces,
                                font: base_font.clone(),
                                color: fg,
                                background_color: None,
                                underline: None,
                                strikethrough: None,
                            };
                            for _ in 0..pending_spaces {
                                narrow_text.push(' ');
                            }
                            push_text_run(&mut narrow_runs, space_run);
                            pending_spaces = 0;
                        }

                        if grapheme.is_empty() {
                            grapheme.push(' ');
                        }
                        narrow_text.push_str(&grapheme);
                        let run = build_text_run(grapheme.len(), base_font, &style, fg, colors);
                        push_text_run(&mut narrow_runs, run);
                    }
                }
            }

            col = col.saturating_add(1);
        }
    }

    flush_narrow(
        &mut narrow_start_col,
        &mut narrow_text,
        &mut narrow_runs,
        &mut pending_spaces,
        &mut text_spans,
    );

    CachedRow {
        selection,
        bg_runs,
        text_spans,
        overlines,
    }
}

fn build_text_run(
    len: usize,
    base_font: &Font,
    style: &Style,
    fg: Hsla,
    colors: &ghostty_vt::render::Colors,
) -> TextRun {
    let mut font = base_font.clone();
    if style.bold {
        font.weight = FontWeight::BOLD;
    }
    if style.italic {
        font.style = FontStyle::Italic;
    }

    let underline = (style.underline != Underline::None).then(|| {
        let color = match style.underline_color {
            StyleColor::None => fg,
            StyleColor::Palette(index) => hsla_from_rgb(colors.palette[usize::from(index.0)]),
            StyleColor::Rgb(rgb) => hsla_from_rgb(rgb),
        };
        UnderlineStyle {
            thickness: px(1.0),
            color: Some(color),
            wavy: style.underline == Underline::Curly,
        }
    });

    let strikethrough = style.strikethrough.then(|| StrikethroughStyle {
        thickness: px(1.0),
        color: Some(fg),
    });

    TextRun {
        len,
        font,
        color: fg,
        background_color: None,
        underline,
        strikethrough,
    }
}

fn push_text_run(runs: &mut Vec<TextRun>, run: TextRun) {
    if let Some(last) = runs.last_mut()
        && last.font == run.font
        && last.color == run.color
        && last.underline == run.underline
        && last.strikethrough == run.strikethrough
        && last.background_color == run.background_color
    {
        last.len += run.len;
    } else {
        runs.push(run);
    }
}

fn paint_cached_row(
    row: &CachedRow,
    origin: Point<Pixels>,
    row_index: usize,
    cell_width: Pixels,
    cell_height: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let row_y = origin.y + cell_height * row_index as f32;

    for bg in &row.bg_runs {
        let width = cell_width * f32::from(bg.end_col.saturating_sub(bg.start_col));
        let rect = Bounds::new(
            point(origin.x + cell_width * f32::from(bg.start_col), row_y),
            size(width, cell_height),
        );
        window.paint_quad(fill(rect, bg.color));
    }

    for span in &row.text_spans {
        let span_origin = point(origin.x + cell_width * f32::from(span.start_col), row_y);
        if let Err(error) =
            span.line
                .paint(span_origin, cell_height, TextAlign::Left, None, window, cx)
        {
            log::warn!("failed to paint terminal text span: {error}");
        }
    }

    for overline in &row.overlines {
        let width = cell_width * f32::from(overline.end_col.saturating_sub(overline.start_col));
        let rect = Bounds::new(
            point(origin.x + cell_width * f32::from(overline.start_col), row_y),
            size(width, px(1.0)),
        );
        window.paint_quad(fill(rect, overline.color));
    }
}

impl Render for TerminalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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

        let entity = cx.entity();

        div()
            .key_context(TERMINAL_CONTEXT)
            .track_focus(&self.focus_handle)
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .cursor(GpuiCursorStyle::IBeam)
            .bg(cx.theme().colors.background)
            .on_action(cx.listener(Self::copy_selection))
            .on_action(cx.listener(Self::paste_clipboard))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::clear_terminal))
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_key_up(cx.listener(Self::handle_key_up))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::handle_mouse_down))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::handle_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::handle_mouse_up))
            .on_scroll(cx.listener(Self::handle_scroll))
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        entity.update(cx, |this, cx| {
                            this.paint_terminal(bounds, window, cx);
                        });
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }
}

fn encode_paste_bytes(data: &mut [u8], bracketed: bool) -> Vec<u8> {
    let mut out = vec![0u8; data.len() + 32];
    match vt_paste::encode(data, bracketed, &mut out) {
        Ok(len) => {
            out.truncate(len);
            out
        }
        Err(ghostty_vt::Error::OutOfSpace { required }) => {
            out.resize(required, 0);
            match vt_paste::encode(data, bracketed, &mut out) {
                Ok(len) => {
                    out.truncate(len);
                    out
                }
                Err(_) => Vec::new(),
            }
        }
        Err(_) => Vec::new(),
    }
}

fn map_modifiers(modifiers: Modifiers) -> vt_key::Mods {
    let mut mods = vt_key::Mods::empty();
    if modifiers.shift {
        mods |= vt_key::Mods::SHIFT;
    }
    if modifiers.control {
        mods |= vt_key::Mods::CTRL;
    }
    if modifiers.alt {
        mods |= vt_key::Mods::ALT;
    }
    if modifiers.platform {
        mods |= vt_key::Mods::SUPER;
    }
    mods
}

fn map_mouse_button(button: MouseButton) -> Option<vt_mouse::Button> {
    match button {
        MouseButton::Left => Some(vt_mouse::Button::Left),
        MouseButton::Right => Some(vt_mouse::Button::Right),
        MouseButton::Middle => Some(vt_mouse::Button::Middle),
        MouseButton::Navigate(_) => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_mouse_event(
    terminal: &VtTerminal,
    encoder: &mut vt_mouse::Encoder,
    mouse_event: &mut vt_mouse::Event,
    size: vt_mouse::EncoderSize,
    any_button_pressed: bool,
    action: vt_mouse::Action,
    button: Option<vt_mouse::Button>,
    modifiers: Modifiers,
    x: f32,
    y: f32,
) -> Option<Vec<u8>> {
    encoder
        .set_options_from_terminal(terminal)
        .set_size(size)
        .set_any_button_pressed(any_button_pressed)
        .set_track_last_cell(true);
    mouse_event
        .set_action(action)
        .set_button(button)
        .set_mods(map_modifiers(modifiers))
        .set_position(vt_mouse::Position { x, y });
    let mut buf = Vec::with_capacity(32);
    encoder.encode_to_vec(mouse_event, &mut buf).ok()?;
    (!buf.is_empty()).then_some(buf)
}

fn encode_keystroke(
    terminal: &VtTerminal,
    encoder: &mut vt_key::Encoder,
    key_event: &mut vt_key::Event,
    action: vt_key::Action,
    keystroke: &Keystroke,
) -> Vec<u8> {
    let (key, unshifted) = map_key(&keystroke.key);
    let mods = map_modifiers(keystroke.modifiers);

    encoder.set_options_from_terminal(terminal);
    #[cfg(target_os = "macos")]
    encoder.set_macos_option_as_alt(vt_key::OptionAsAlt::True);

    key_event.set_action(action);
    key_event.set_key(key);
    key_event.set_mods(mods);
    key_event.set_consumed_mods(vt_key::Mods::empty());
    key_event.set_composing(false);
    key_event.set_unshifted_codepoint(unshifted.unwrap_or('\0'));

    let utf8 = if keystroke.modifiers.control || keystroke.modifiers.platform {
        None
    } else {
        keystroke.key_char.as_deref().filter(|text| {
            !text.is_empty()
                && !text
                    .chars()
                    .any(|ch| ch.is_control() || ('\u{F700}'..='\u{F8FF}').contains(&ch))
        })
    };
    key_event.set_utf8(utf8);

    let mut out = Vec::with_capacity(16);
    if encoder.encode_to_vec(key_event, &mut out).is_ok() {
        out
    } else {
        Vec::new()
    }
}

fn map_key(key: &str) -> (vt_key::Key, Option<char>) {
    use vt_key::Key;

    match key {
        "a" | "A" => (Key::A, Some('a')),
        "b" | "B" => (Key::B, Some('b')),
        "c" | "C" => (Key::C, Some('c')),
        "d" | "D" => (Key::D, Some('d')),
        "e" | "E" => (Key::E, Some('e')),
        "f" | "F" => (Key::F, Some('f')),
        "g" | "G" => (Key::G, Some('g')),
        "h" | "H" => (Key::H, Some('h')),
        "i" | "I" => (Key::I, Some('i')),
        "j" | "J" => (Key::J, Some('j')),
        "k" | "K" => (Key::K, Some('k')),
        "l" | "L" => (Key::L, Some('l')),
        "m" | "M" => (Key::M, Some('m')),
        "n" | "N" => (Key::N, Some('n')),
        "o" | "O" => (Key::O, Some('o')),
        "p" | "P" => (Key::P, Some('p')),
        "q" | "Q" => (Key::Q, Some('q')),
        "r" | "R" => (Key::R, Some('r')),
        "s" | "S" => (Key::S, Some('s')),
        "t" | "T" => (Key::T, Some('t')),
        "u" | "U" => (Key::U, Some('u')),
        "v" | "V" => (Key::V, Some('v')),
        "w" | "W" => (Key::W, Some('w')),
        "x" | "X" => (Key::X, Some('x')),
        "y" | "Y" => (Key::Y, Some('y')),
        "z" | "Z" => (Key::Z, Some('z')),
        "0" | ")" => (Key::Digit0, Some('0')),
        "1" | "!" => (Key::Digit1, Some('1')),
        "2" | "@" => (Key::Digit2, Some('2')),
        "3" | "#" => (Key::Digit3, Some('3')),
        "4" | "$" => (Key::Digit4, Some('4')),
        "5" | "%" => (Key::Digit5, Some('5')),
        "6" | "^" => (Key::Digit6, Some('6')),
        "7" | "&" => (Key::Digit7, Some('7')),
        "8" | "*" => (Key::Digit8, Some('8')),
        "9" | "(" => (Key::Digit9, Some('9')),
        "`" | "~" => (Key::Backquote, Some('`')),
        "-" | "_" => (Key::Minus, Some('-')),
        "=" | "+" => (Key::Equal, Some('=')),
        "[" | "{" => (Key::BracketLeft, Some('[')),
        "]" | "}" => (Key::BracketRight, Some(']')),
        "\\" | "|" => (Key::Backslash, Some('\\')),
        ";" | ":" => (Key::Semicolon, Some(';')),
        "'" | "\"" => (Key::Quote, Some('\'')),
        "," | "<" => (Key::Comma, Some(',')),
        "." | ">" => (Key::Period, Some('.')),
        "/" | "?" => (Key::Slash, Some('/')),
        "space" | " " => (Key::Space, Some(' ')),
        "enter" => (Key::Enter, None),
        "tab" => (Key::Tab, None),
        "backspace" => (Key::Backspace, None),
        "delete" => (Key::Delete, None),
        "escape" => (Key::Escape, None),
        "up" => (Key::ArrowUp, None),
        "down" => (Key::ArrowDown, None),
        "left" => (Key::ArrowLeft, None),
        "right" => (Key::ArrowRight, None),
        "home" => (Key::Home, None),
        "end" => (Key::End, None),
        "pageup" => (Key::PageUp, None),
        "pagedown" => (Key::PageDown, None),
        "insert" => (Key::Insert, None),
        "f1" => (Key::F1, None),
        "f2" => (Key::F2, None),
        "f3" => (Key::F3, None),
        "f4" => (Key::F4, None),
        "f5" => (Key::F5, None),
        "f6" => (Key::F6, None),
        "f7" => (Key::F7, None),
        "f8" => (Key::F8, None),
        "f9" => (Key::F9, None),
        "f10" => (Key::F10, None),
        "f11" => (Key::F11, None),
        "f12" => (Key::F12, None),
        "f13" => (Key::F13, None),
        "f14" => (Key::F14, None),
        "f15" => (Key::F15, None),
        "f16" => (Key::F16, None),
        "f17" => (Key::F17, None),
        "f18" => (Key::F18, None),
        "f19" => (Key::F19, None),
        "f20" => (Key::F20, None),
        "f21" => (Key::F21, None),
        "f22" => (Key::F22, None),
        "f23" => (Key::F23, None),
        "f24" => (Key::F24, None),
        other => {
            let mut chars = other.chars();
            let ch = chars.next().filter(|_| chars.next().is_none());
            (Key::Unidentified, ch)
        }
    }
}
