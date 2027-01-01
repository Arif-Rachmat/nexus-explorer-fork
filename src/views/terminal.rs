use alacritty_terminal::{
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point, Side},
    selection::{Selection, SelectionType},
    term::{cell::Flags, color::Colors, TermMode},
    vte::ansi::{Color, CursorShape, NamedColor},
};
use gpui::{
    canvas, div, fill, font, point, px, size, App, Bounds, ClipboardItem, Context, FocusHandle,
    Focusable, Font, InteractiveElement, IntoElement, KeyDownEvent, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, ParentElement, Pixels, Render, Rgba, ScrollWheelEvent,
    StatefulInteractiveElement, Styled, TextRun, Timer, Window,
};
use portable_pty::PtySize;
use std::path::PathBuf;
use std::time::Duration;

use crate::models::{
    color_from_256, key_codes, terminal_engine::TerminalEngine, theme_colors, GlobalSettings,
    PtyEvent, PtyService, ThemeColors,
};

#[derive(Debug, PartialEq)]
enum Status {
    Created,
    Starting,
    Running,
    Stopping,
    Exited(u32),
    Failed(String),
}

pub struct TerminalView {
    engine: TerminalEngine,
    directory: PathBuf,
    size: PtySize,
    bounds: Bounds<Pixels>,
    cell: gpui::Size<Pixels>,
    font: Font,
    font_size: Pixels,
    is_selecting: bool,
    pty: Option<PtyService>,
    focus_handle: FocusHandle,
    action_focus: FocusHandle,
    status: Status,
    focus_on_render: bool,
    error: Option<String>,
    output_task: Option<gpui::Task<()>>,
    sync_timer: Option<gpui::Task<()>>,
}

impl TerminalView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = &cx.global::<GlobalSettings>().terminal;
        let fonts = cx.text_system().all_font_names();
        let family = [
            settings.font_family.as_str(),
            "Menlo",
            "Consolas",
            "DejaVu Sans Mono",
            "Liberation Mono",
        ]
        .into_iter()
        .find(|name| fonts.iter().any(|f| f.eq_ignore_ascii_case(name)))
        .unwrap_or("monospace");
        let mut font = font(family.to_owned());
        font.features = gpui::FontFeatures::disable_ligatures();
        let font_size = px(settings.font_size.clamp(8.0, 48.0));
        let system = cx.text_system();
        let id = system.resolve_font(&font);
        let width = system
            .ch_advance(id, font_size)
            .unwrap_or(font_size)
            .max(px(1.0));
        let height = (font_size * settings.line_height.clamp(1.0, 3.0))
            .max(system.ascent(id, font_size) + system.descent(id, font_size).abs());
        Self {
            engine: TerminalEngine::new(PtySize::default(), settings),
            directory: PathBuf::new(),
            size: PtySize::default(),
            bounds: Bounds::default(),
            cell: size(width, height.ceil()),
            font,
            font_size,
            is_selecting: false,
            pty: None,
            focus_handle: cx.focus_handle(),
            action_focus: cx.focus_handle(),
            status: Status::Created,
            focus_on_render: false,
            error: None,
            output_task: None,
            sync_timer: None,
        }
    }

    pub fn show(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.set_working_directory(path);
        self.focus_on_render = true;
        if self.status == Status::Created {
            self.start(cx);
        }
        cx.notify();
    }

    pub fn set_working_directory(&mut self, path: PathBuf) {
        // This is the next launch directory. A live PTY may contain unsent input.
        self.directory = path;
    }

    fn is_running(&self) -> bool {
        self.status == Status::Running
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if !matches!(
            self.status,
            Status::Created | Status::Exited(_) | Status::Failed(_)
        ) {
            return;
        }
        let settings = &cx.global::<GlobalSettings>().terminal;
        let (pty, events) = match PtyService::start_profile(
            self.directory.clone(),
            self.size,
            settings.shell.as_deref(),
            &settings.shell_args,
        ) {
            Ok(session) => session,
            Err(e) => {
                self.status = Status::Failed(e.to_string());
                return;
            }
        };
        self.pty = Some(pty);
        self.sync_timer = None;
        self.status = Status::Starting;
        self.error = None;
        self.engine = TerminalEngine::new(self.size, settings);
        self.is_selecting = false;
        // The task owns this session's only receiver. Dropping the view cancels
        // it, even if the worker has yet to spawn the shell.
        self.output_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let event = events
                    .recv_async()
                    .await
                    .unwrap_or_else(|_| PtyEvent::Failed("PTY worker disconnected".into()));
                let done = this
                    .update(cx, |view, cx| {
                        let previous = view.engine.sync_deadline();
                        view.receive(event);
                        // Bound parsing work per dispatch, even with continuous output.
                        for event in events.try_iter().take(7) {
                            view.receive(event);
                        }
                        if view.engine.sync_deadline() != previous {
                            view.arm_sync_timeout(cx);
                        }
                        cx.notify();
                        matches!(view.status, Status::Exited(_) | Status::Failed(_))
                    })
                    .unwrap_or(true);
                if done {
                    break;
                }
                if !events.is_empty() {
                    Timer::after(Duration::from_millis(1)).await;
                }
            }
        }));
    }

    // Flush synchronized writes if the program never sends an end marker.
    fn arm_sync_timeout(&mut self, cx: &mut Context<Self>) {
        self.sync_timer = self.engine.sync_deadline().map(|end| {
            cx.spawn(async move |this, cx| {
                Timer::after(end.saturating_duration_since(std::time::Instant::now())).await;
                let _ = this.update(cx, |view, cx| {
                    if view.engine.sync_deadline() == Some(end) {
                        view.engine.finish();
                        let reply = view.engine.advance(&[]);
                        if !reply.is_empty() {
                            view.send_input(reply.as_bytes());
                        }
                        cx.notify();
                    }
                });
            })
        });
    }

    fn receive(&mut self, event: PtyEvent) {
        match event {
            PtyEvent::Started(_) if self.status == Status::Starting => {
                self.status = Status::Running
            }
            PtyEvent::Started(_) => (),
            PtyEvent::Output(bytes) => {
                let reply = self.engine.advance(&bytes);
                if !reply.is_empty() {
                    self.send_input(reply.as_bytes());
                }
            }
            PtyEvent::Exited(code) => {
                self.engine.finish();
                self.error = None;
                self.pty = None;
                self.status = Status::Exited(code);
            }
            PtyEvent::Failed(e) => {
                self.engine.finish();
                self.error = None;
                self.pty = None;
                self.status = Status::Failed(e);
            }
        }
    }

    pub fn send_input(&mut self, data: &[u8]) {
        if let Some(pty) = &mut self.pty {
            if let Err(err) = pty.write(data) {
                self.error = Some(err.into());
            }
        }
    }

    fn layout(&mut self, bounds: Bounds<Pixels>) {
        self.bounds = bounds;
        let size = PtySize {
            cols: ((bounds.size.width / self.cell.width) as u16).clamp(2, 4096),
            rows: ((bounds.size.height / self.cell.height) as u16).clamp(1, 1024),
            pixel_width: f32::from(bounds.size.width) as u16,
            pixel_height: f32::from(bounds.size.height) as u16,
        };
        if size == self.size {
            return;
        }
        if let Some(pty) = &self.pty {
            if let Err(err) = pty.resize(size) {
                self.error = Some(err.into());
                return;
            }
        }
        self.size = size;
        self.engine.resize(size);
    }

    fn activate_shell_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pty.take().is_some() {
            self.status = Status::Stopping;
        } else {
            self.start(cx);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let stroke = &event.keystroke;
        let key = stroke.key.as_str();
        let mods = stroke.modifiers;
        if self.action_focus.is_focused(window) {
            match key {
                "enter" | "space" if !event.is_held => self.activate_shell_action(window, cx),
                "escape" | "tab" | "f6" => {
                    window.focus(&self.focus_handle);
                    cx.notify();
                }
                _ => {}
            }
            return;
        }
        if key == "f6" && mods.control && mods.shift && !event.is_held {
            window.focus(&self.action_focus);
            cx.notify();
            return;
        }
        let copy_paste = mods.platform || (mods.control && mods.shift);
        if copy_paste && key.eq_ignore_ascii_case("c") {
            if let Some(text) = self.engine.term.selection_to_string() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            } else if self.is_running() && mods.platform {
                self.send_input(key_codes::CTRL_C);
            }
            return;
        }
        if !self.is_running() {
            if key == "enter" && matches!(self.status, Status::Exited(_) | Status::Failed(_)) {
                self.start(cx);
                window.focus(&self.focus_handle);
                cx.notify();
            }
            return;
        }
        let mode = *self.engine.term.mode();
        if mods.shift && matches!(key, "pageup" | "pagedown") {
            self.engine.term.scroll_display(if key == "pageup" {
                Scroll::PageUp
            } else {
                Scroll::PageDown
            });
            cx.notify();
            return;
        }
        self.engine.term.scroll_display(Scroll::Bottom);
        self.engine.term.selection = None;
        if copy_paste && key.eq_ignore_ascii_case("v") {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.send_input(self.engine.paste(&text).as_bytes());
            }
        } else if !mods.platform {
            if let Some(bytes) = key_bytes(key, mode, mods) {
                self.send_input(&bytes);
            } else if !mods.control {
                let text = stroke.key_char.as_deref().unwrap_or(key);
                if stroke.key_char.is_some() || text.chars().count() == 1 {
                    if mods.alt {
                        self.send_input(format!("\x1b{text}").as_bytes());
                    } else {
                        self.send_input(text.as_bytes());
                    }
                }
            }
        }
        cx.notify();
    }

    fn position(&self, pos: gpui::Point<Pixels>) -> (Point, Side) {
        let relative = pos - self.bounds.origin;
        let x = relative.x / self.cell.width;
        let y = relative.y / self.cell.height;
        let column = (x as usize).min(self.engine.term.columns() - 1);
        let row = (y as usize).min(self.engine.term.screen_lines() - 1);
        let line = row as i32 - self.engine.term.grid().display_offset() as i32;
        (
            Point::new(Line(line), Column(column)),
            if x - (column as f32) < 0.5 {
                Side::Left
            } else {
                Side::Right
            },
        )
    }

    fn mouse_report(
        &mut self,
        pos: gpui::Point<Pixels>,
        button: u8,
        release: bool,
        shift: bool,
    ) -> bool {
        let mode = *self.engine.term.mode();
        if shift || !self.is_running() || !mode.intersects(TermMode::MOUSE_MODE) {
            return false;
        }
        let (p, _) = self.position(pos);
        let x = p.column.0 + 1;
        let y = (p.line.0 + self.engine.term.grid().display_offset() as i32 + 1) as usize;
        if mode.contains(TermMode::SGR_MOUSE) {
            let end = if release { 'm' } else { 'M' };
            self.send_input(format!("\x1b[<{button};{x};{y}{end}").as_bytes());
        } else if x <= 223 && y <= 223 {
            self.send_input(&[
                27,
                b'[',
                b'M',
                32 + if release { 3 } else { button },
                32 + x as u8,
                32 + y as u8,
            ]);
        }
        true
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        if self.mouse_report(event.position, 0, false, event.modifiers.shift) {
            return;
        }
        let (point, side) = self.position(event.position);
        self.engine.term.selection = Some(Selection::new(SelectionType::Simple, point, side));
        self.is_selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting && event.pressed_button == Some(MouseButton::Left) {
            let (point, side) = self.position(event.position);
            if let Some(selection) = &mut self.engine.term.selection {
                selection.update(point, side);
                cx.notify();
            }
        } else {
            self.is_selecting = false;
            let mode = self.engine.term.mode();
            let drag = event.pressed_button == Some(MouseButton::Left);
            if mode.contains(TermMode::MOUSE_MOTION)
                || (drag && mode.contains(TermMode::MOUSE_DRAG))
            {
                self.mouse_report(
                    event.position,
                    if drag { 32 } else { 35 },
                    false,
                    event.modifiers.shift,
                );
            }
        }
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = match event.delta {
            gpui::ScrollDelta::Lines(lines) => lines.y,
            gpui::ScrollDelta::Pixels(pixels) => pixels.y / self.cell.height,
        };
        if delta == 0.0 {
            return;
        }
        let up = delta > 0.0;
        if !self.mouse_report(
            event.position,
            if up { 64 } else { 65 },
            false,
            event.modifiers.shift,
        ) {
            let count = delta.abs().ceil().min(100.0) as i32;
            self.engine
                .term
                .scroll_display(Scroll::Delta(if up { count } else { -count }));
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn paint(&self, window: &mut Window, cx: &mut App) {
        let theme = theme_colors();
        let content = self.engine.term.renderable_content();
        let system = window.text_system().clone();
        for indexed in content.display_iter {
            let cell = indexed.cell;
            let flags = cell.flags;
            if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let p = indexed.point;
            let row = p.line.0 + content.display_offset as i32;
            let origin = self.bounds.origin
                + point(
                    self.cell.width * p.column.0 as f32,
                    self.cell.height * row as f32,
                );
            let width = if flags.contains(Flags::WIDE_CHAR) {
                self.cell.width * 2.0
            } else {
                self.cell.width
            };
            let bounds = Bounds::new(origin, size(width, self.cell.height));
            let cursor = self.is_running()
                && content.cursor.point == p
                && content.cursor.shape != CursorShape::Hidden;
            let selected = content
                .selection
                .is_some_and(|selection| selection.contains(p));
            let mut bg = color(cell.bg, content.colors, &theme);
            let mut fg = color(cell.fg, content.colors, &theme);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if flags.contains(Flags::DIM) {
                fg.a *= 0.65;
            }
            if cursor {
                match content.cursor.shape {
                    CursorShape::Beam | CursorShape::Underline => (),
                    _ => {
                        fg = bg;
                        bg = theme.terminal_cursor;
                    }
                }
            }
            if bg != theme.terminal_bg {
                window.paint_quad(fill(bounds, bg));
            }
            if selected {
                window.paint_quad(fill(bounds, theme.terminal_selection));
            }
            if cursor {
                let bar = match content.cursor.shape {
                    CursorShape::Beam => Some(Bounds::new(origin, size(px(2.), self.cell.height))),
                    CursorShape::Underline => Some(Bounds::new(
                        point(origin.x, bounds.bottom() - px(2.)),
                        size(width, px(2.)),
                    )),
                    _ => None,
                };
                if let Some(bar) = bar {
                    window.paint_quad(fill(bar, theme.terminal_cursor));
                }
            }
            if flags.contains(Flags::HIDDEN)
                || (cell.c == ' '
                    && !flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
                    && cell.zerowidth().is_none())
            {
                continue;
            }
            let mut text = cell.c.to_string();
            if let Some(marks) = cell.zerowidth() {
                text.extend(marks);
            }
            let mut font = self.font.clone();
            if flags.contains(Flags::ITALIC) {
                font.style = gpui::FontStyle::Italic;
            }
            if flags.contains(Flags::BOLD) {
                font.weight = gpui::FontWeight::BOLD;
            }
            let run = TextRun {
                len: text.len(),
                font,
                color: fg.into(),
                background_color: None,
                underline: flags.intersects(Flags::ALL_UNDERLINES).then_some(
                    gpui::UnderlineStyle {
                        thickness: px(1.),
                        ..Default::default()
                    },
                ),
                strikethrough: flags.contains(Flags::STRIKEOUT).then_some(
                    gpui::StrikethroughStyle {
                        thickness: px(1.),
                        ..Default::default()
                    },
                ),
            };
            let line = system.shape_line(text.into(), self.font_size, &[run], None);
            if let Err(err) = line.paint(origin, self.cell.height, window, cx) {
                eprintln!("Cannot paint terminal glyph: {err}");
                break;
            }
        }
    }
}

fn color(color: Color, colors: &Colors, theme: &ThemeColors) -> Rgba {
    let index = match color {
        Color::Spec(rgb) => return gpui::rgb(u32::from_be_bytes([0, rgb.r, rgb.g, rgb.b])),
        Color::Named(name) => name as usize,
        Color::Indexed(idx) => idx as usize,
    };
    if let Some(rgb) = colors[index] {
        return gpui::rgb(u32::from_be_bytes([0, rgb.r, rgb.g, rgb.b]));
    }
    match index {
        0..=7 => [
            theme.terminal_black,
            theme.terminal_red,
            theme.terminal_green,
            theme.terminal_yellow,
            theme.terminal_blue,
            theme.terminal_magenta,
            theme.terminal_cyan,
            theme.terminal_white,
        ][index],
        8..=255 => color_from_256(index),
        n if n == NamedColor::Background as usize => theme.terminal_bg,
        _ => theme.terminal_fg,
    }
}

fn key_bytes(key: &str, mode: TermMode, mods: Modifiers) -> Option<Vec<u8>> {
    if mods.control && key.len() == 1 {
        let byte = key.as_bytes()[0].to_ascii_uppercase();
        if (b'@'..=b'_').contains(&byte) {
            return Some(vec![byte & 0x1f]);
        }
    }
    let bytes: &[u8] = match key {
        "enter" => key_codes::ENTER,
        "tab" if mods.shift => b"\x1b[Z",
        "tab" => key_codes::TAB,
        "backspace" => key_codes::BACKSPACE,
        "escape" => key_codes::ESCAPE,
        "delete" => key_codes::DELETE,
        "pageup" => key_codes::PAGE_UP,
        "pagedown" => key_codes::PAGE_DOWN,
        "insert" => b"\x1b[2~",
        "space" if mods.control => b"\0",
        "space" => b" ",
        "up" => key_codes::UP,
        "down" => key_codes::DOWN,
        "right" => key_codes::RIGHT,
        "left" => key_codes::LEFT,
        "home" => key_codes::HOME,
        "end" => key_codes::END,
        "f1" => b"\x1bOP",
        "f2" => b"\x1bOQ",
        "f3" => b"\x1bOR",
        "f4" => b"\x1bOS",
        "f5" => b"\x1b[15~",
        "f6" => b"\x1b[17~",
        "f7" => b"\x1b[18~",
        "f8" => b"\x1b[19~",
        "f9" => b"\x1b[20~",
        "f10" => b"\x1b[21~",
        "f11" => b"\x1b[23~",
        "f12" => b"\x1b[24~",
        _ => return None,
    };
    // xterm encodes modified navigation and function keys as CSI,
    // including when the unmodified key would use application mode.
    let modifier = 1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.control);
    if modifier > 1 && key != "tab" {
        match bytes {
            [0x1b, b'[' | b'O', code] => {
                return Some(vec![0x1b, b'[', b'1', b';', b'0' + modifier, *code]);
            }
            [prefix @ .., b'~'] => {
                let mut sequence = prefix.to_vec();
                sequence.extend([b';', b'0' + modifier, b'~']);
                return Some(sequence);
            }
            _ => {}
        }
    }
    let mut bytes = bytes.to_vec();
    if mode.contains(TermMode::APP_CURSOR)
        && matches!(key, "up" | "down" | "left" | "right" | "home" | "end")
    {
        bytes[1] = b'O';
    }
    Some(bytes)
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_on_render) {
            window.focus(&self.focus_handle);
        }
        let theme = theme_colors();
        let view = cx.entity();
        let status = self.error.clone().unwrap_or_else(|| match &self.status {
            Status::Exited(code) => format!("Exited ({code})"),
            Status::Failed(e) => format!("Failed: {e}"),
            state => format!("{state:?}"),
        });
        let offset = self.engine.term.grid().display_offset();
        let title = self.engine.title.as_deref().unwrap_or("Terminal");
        div()
            .id("terminal-panel")
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::key))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.terminal_bg)
            .child(
                div()
                    .id("terminal-header")
                    .h(px(34.))
                    .flex_shrink_0()
                    .bg(theme.bg_tertiary)
                    .flex()
                    .items_center()
                    .px_3()
                    .gap_3()
                    .text_xs()
                    .text_color(theme.text_muted)
                    .child(div().flex_1().truncate().child(format!(
                        "{title} · Next shell in {}",
                        self.directory.display()
                    )))
                    .child(if offset > 0 {
                        format!("↑{offset}")
                    } else {
                        String::new()
                    })
                    .child(div().max_w(px(320.)).truncate().child(status))
                    .child(
                        div()
                            .id("shell-action")
                            .track_focus(&self.action_focus)
                            .border_1()
                            .border_color(if self.action_focus.is_focused(window) {
                                theme.accent_primary
                            } else {
                                theme.bg_tertiary
                            })
                            .cursor_pointer()
                            .text_sm()
                            .text_color(theme.accent_primary)
                            .child(match self.status {
                                Status::Running | Status::Starting => "Terminate",
                                Status::Stopping => "Stopping…",
                                _ => "Restart",
                            })
                            .on_click(cx.listener(|view, _, window, cx| {
                                view.activate_shell_action(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("terminal-content")
                    .flex_1()
                    .p_2()
                    .overflow_hidden()
                    .on_scroll_wheel(cx.listener(Self::scroll))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
                    .on_mouse_move(cx.listener(Self::mouse_move))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|view, event: &gpui::MouseUpEvent, _, _| {
                            if !view.is_selecting {
                                view.mouse_report(event.position, 0, true, event.modifiers.shift);
                            }
                            view.is_selecting = false;
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _, cx| {
                                view.update(cx, |view, _| view.layout(bounds));
                                view
                            },
                            |_, view, window, cx| {
                                view.update(cx, |view, cx| view.paint(window, cx))
                            },
                        )
                        .size_full(),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_sequences_follow_shell_modes() {
        assert_eq!(
            key_bytes("up", TermMode::NONE, Modifiers::default()).unwrap(),
            b"\x1b[A"
        );
        assert_eq!(
            key_bytes("up", TermMode::APP_CURSOR, Modifiers::default()).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(
            key_bytes("c", TermMode::NONE, Modifiers::control()).unwrap(),
            key_codes::CTRL_C
        );
        assert_eq!(
            key_bytes("d", TermMode::NONE, Modifiers::control()).unwrap(),
            key_codes::CTRL_D
        );
    }

    #[test]
    fn modified_keys_match_xterm_256color() {
        for (key, mods, expected) in [
            ("left", Modifiers::control(), "\x1b[1;5D"),
            ("right", Modifiers::alt(), "\x1b[1;3C"),
            ("delete", Modifiers::control(), "\x1b[3;5~"),
            ("f1", Modifiers::shift(), "\x1b[1;2P"),
            ("f5", Modifiers::control(), "\x1b[15;5~"),
            ("tab", Modifiers::shift(), "\x1b[Z"),
            ("[", Modifiers::control(), "\x1b"),
            ("]", Modifiers::control(), "\x1d"),
        ] {
            for mode in [TermMode::NONE, TermMode::APP_CURSOR] {
                assert_eq!(
                    key_bytes(key, mode, mods).unwrap(),
                    expected.as_bytes(),
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn indexed_and_true_color_match() {
        let theme = theme_colors();
        let palette = Colors::default();
        assert_eq!(
            color(Color::Indexed(196), &palette, &theme),
            gpui::rgb(0xff0000)
        );
        assert_eq!(
            color(
                Color::Spec(alacritty_terminal::vte::ansi::Rgb {
                    r: 0x12,
                    g: 0x34,
                    b: 0x56
                }),
                &palette,
                &theme
            ),
            gpui::rgb(0x123456)
        );
    }
}
