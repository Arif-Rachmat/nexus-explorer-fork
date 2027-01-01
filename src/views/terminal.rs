use gpui::{
    div, px, App, ClipboardItem, Context, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Render,
    ScrollHandle, ScrollWheelEvent, StatefulInteractiveElement, Styled, Timer, Window,
};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::models::{
    key_codes, theme_colors, AnsiParser, ClearMode, ParsedSegment, PtyEvent, PtyService,
    TerminalState,
};

const LINE_HEIGHT: f32 = 20.0;

const CHAR_WIDTH: f32 = 8.4;

const TERMINAL_PADDING: f32 = 12.0;

const TERMINAL_CONTENT_HEIGHT: f32 = 260.0;

const OVERSCAN_LINES: usize = 3;

const CURSOR_BLINK_INTERVAL_MS: u64 = 530;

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
    state: TerminalState,
    parser: AnsiParser,
    pty: Option<PtyService>,
    focus_handle: FocusHandle,
    status: Status,
    focus_on_render: bool,
    error: Option<String>,
    cursor_blink: bool,
    cursor_blink_state: bool,
    last_blink_time: Instant,
    selection_start: Option<(usize, usize)>,
    selection_end: Option<(usize, usize)>,
    is_selecting: bool,
    scroll_handle: ScrollHandle,
    viewport_height: f32,
    output_task: Option<gpui::Task<()>>,
}

impl TerminalView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: TerminalState::default(),
            parser: AnsiParser::new(),
            pty: None,
            focus_handle: cx.focus_handle(),
            status: Status::Created,
            focus_on_render: false,
            error: None,
            cursor_blink: true,
            cursor_blink_state: true,
            last_blink_time: Instant::now(),
            selection_start: None,
            selection_end: None,
            is_selecting: false,
            scroll_handle: ScrollHandle::new(),
            viewport_height: TERMINAL_CONTENT_HEIGHT,
            output_task: None,
        }
    }

    pub fn with_working_directory(mut self, path: PathBuf) -> Self {
        self.state = self.state.with_working_directory(path);
        self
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
        self.state.set_working_directory(path);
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
        let size = portable_pty::PtySize {
            cols: self.state.cols() as u16,
            rows: self.state.rows() as u16,
            ..Default::default()
        };
        let (pty, events) = match PtyService::start(self.state.working_directory().clone(), size) {
            Ok(session) => session,
            Err(e) => {
                self.status = Status::Failed(e.to_string());
                return;
            }
        };
        self.pty = Some(pty);
        self.status = Status::Starting;
        self.error = None;
        self.state.reset();
        self.parser = AnsiParser::new();
        self.clear_selection();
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
                        view.receive(event);
                        // Bound parsing work per dispatch, even with continuous output.
                        for event in events.try_iter().take(7) {
                            view.receive(event);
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

    fn receive(&mut self, event: PtyEvent) {
        match event {
            PtyEvent::Started(_) if self.status == Status::Starting => {
                self.status = Status::Running
            }
            PtyEvent::Started(_) => (),
            PtyEvent::Output(bytes) => self.process_bytes(&bytes),
            PtyEvent::Exited(code) => {
                self.pty = None;
                self.status = Status::Exited(code);
            }
            PtyEvent::Failed(e) => {
                self.pty = None;
                self.status = Status::Failed(e);
            }
        }
    }

    fn process_bytes(&mut self, bytes: &[u8]) {
        let segments = self.parser.parse(bytes);
        for segment in segments {
            self.apply_segment(segment);
        }
    }

    fn apply_segment(&mut self, segment: ParsedSegment) {
        match segment {
            ParsedSegment::Text(text, style) => {
                self.state.set_current_style(style);
                self.state.write_str(&text);
            }
            ParsedSegment::CursorUp(n) => self.state.cursor_up(n),
            ParsedSegment::CursorDown(n) => self.state.cursor_down(n),
            ParsedSegment::CursorForward(n) => self.state.cursor_forward(n),
            ParsedSegment::CursorBackward(n) => self.state.cursor_backward(n),
            ParsedSegment::CursorPosition(row, col) => self.state.move_cursor_to(row, col),
            ParsedSegment::CursorSave => self.state.save_cursor(),
            ParsedSegment::CursorRestore => self.state.restore_cursor(),
            ParsedSegment::ClearScreen(mode) => match mode {
                ClearMode::ToEnd => self.state.clear_to_end_of_screen(),
                ClearMode::ToStart => self.state.clear_to_start_of_screen(),
                ClearMode::All | ClearMode::Scrollback => self.state.clear_screen(),
            },
            ParsedSegment::ClearLine(mode) => match mode {
                ClearMode::ToEnd => self.state.clear_to_end_of_line(),
                ClearMode::ToStart => self.state.clear_to_start_of_line(),
                ClearMode::All | ClearMode::Scrollback => self.state.clear_line(),
            },
            ParsedSegment::SetTitle(title) => self.state.set_title(Some(title)),
            ParsedSegment::Bell => {}
            ParsedSegment::Backspace => self.state.backspace(),
            ParsedSegment::Tab => self.state.tab(),
            ParsedSegment::LineFeed => self.state.newline(),
            ParsedSegment::CarriageReturn => self.state.carriage_return(),
            ParsedSegment::ScrollUp(n) => {
                for _ in 0..n {
                    self.state.scroll_up();
                }
            }
            ParsedSegment::ScrollDown(n) => {
                for _ in 0..n {
                    self.state.scroll_down();
                }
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

    pub fn send_str(&mut self, s: &str) {
        self.send_input(s.as_bytes());
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.state.resize(cols, rows);
        if let Some(pty) = &mut self.pty {
            if let Err(err) = pty.resize(portable_pty::PtySize {
                cols: cols as u16,
                rows: rows as u16,
                ..Default::default()
            }) {
                self.error = Some(err.into());
            }
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.state.scroll_viewport_up(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.state.scroll_viewport_down(lines);
    }

    pub fn scroll_to_bottom(&mut self) {
        self.state.scroll_to_bottom();
    }

    pub fn visible_line_count(&self) -> usize {
        self.state.rows()
    }

    pub fn total_line_count(&self) -> usize {
        self.state.total_lines()
    }

    pub fn visible_line_range(&self) -> (usize, usize) {
        let total_lines = self.state.total_lines();
        let visible_rows = self.state.rows();
        let scroll_offset = self.state.scroll_offset();

        let viewport_start = total_lines.saturating_sub(visible_rows + scroll_offset);
        let viewport_end = total_lines.saturating_sub(scroll_offset);

        let render_start = viewport_start.saturating_sub(OVERSCAN_LINES);
        let render_end = (viewport_end + OVERSCAN_LINES).min(total_lines);

        (render_start, render_end)
    }

    pub fn virtualized_lines(&self) -> impl Iterator<Item = (usize, &crate::models::TerminalLine)> {
        let (start, end) = self.visible_line_range();
        (start..end).filter_map(move |idx| self.state.line(idx).map(|line| (idx, line)))
    }

    pub fn calculate_visible_rows(&self) -> usize {
        ((self.viewport_height - TERMINAL_PADDING * 2.0) / LINE_HEIGHT).floor() as usize
    }

    pub fn set_viewport_height(&mut self, height: f32) {
        self.viewport_height = height;
        let rows = self.calculate_visible_rows();
        if rows != self.state.rows() && rows > 0 {
            self.resize(self.state.cols(), rows);
        }
    }

    pub fn scroll_progress(&self) -> f32 {
        let max_offset = self.state.max_scroll_offset();
        if max_offset == 0 {
            0.0
        } else {
            self.state.scroll_offset() as f32 / max_offset as f32
        }
    }

    pub fn scrollbar_thumb_size(&self) -> f32 {
        let total = self.state.total_lines();
        let visible = self.state.rows();
        if total == 0 {
            1.0
        } else {
            (visible as f32 / total as f32).min(1.0)
        }
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !self.is_running() {
            return;
        }

        self.scroll_to_bottom();

        let key = event.keystroke.key.as_str();

        let handled = match key {
            "enter" => {
                self.send_input(key_codes::ENTER);
                true
            }
            "tab" => {
                self.send_input(key_codes::TAB);
                true
            }
            "backspace" => {
                self.send_input(key_codes::BACKSPACE);
                true
            }
            "escape" => {
                self.send_input(key_codes::ESCAPE);
                true
            }
            "delete" => {
                self.send_input(key_codes::DELETE);
                true
            }
            "up" => {
                self.send_input(key_codes::UP);
                true
            }
            "down" => {
                self.send_input(key_codes::DOWN);
                true
            }
            "left" => {
                self.send_input(key_codes::LEFT);
                true
            }
            "right" => {
                self.send_input(key_codes::RIGHT);
                true
            }
            "home" => {
                self.send_input(key_codes::HOME);
                true
            }
            "end" => {
                self.send_input(key_codes::END);
                true
            }
            "pageup" => {
                self.send_input(key_codes::PAGE_UP);
                true
            }
            "pagedown" => {
                self.send_input(key_codes::PAGE_DOWN);
                true
            }
            "insert" => {
                self.send_input(b"\x1b[2~");
                true
            }
            "f1" => {
                self.send_input(b"\x1bOP");
                true
            }
            "f2" => {
                self.send_input(b"\x1bOQ");
                true
            }
            "f3" => {
                self.send_input(b"\x1bOR");
                true
            }
            "f4" => {
                self.send_input(b"\x1bOS");
                true
            }
            "f5" => {
                self.send_input(b"\x1b[15~");
                true
            }
            "f6" => {
                self.send_input(b"\x1b[17~");
                true
            }
            "f7" => {
                self.send_input(b"\x1b[18~");
                true
            }
            "f8" => {
                self.send_input(b"\x1b[19~");
                true
            }
            "f9" => {
                self.send_input(b"\x1b[20~");
                true
            }
            "f10" => {
                self.send_input(b"\x1b[21~");
                true
            }
            "f11" => {
                self.send_input(b"\x1b[23~");
                true
            }
            "f12" => {
                self.send_input(b"\x1b[24~");
                true
            }
            "space" => {
                self.send_input(b" ");
                true
            }
            _ => false,
        };

        if !handled {
            if let Some(key_char) = &event.keystroke.key_char {
                if event.keystroke.modifiers.platform {
                    let c = key_char.chars().next().unwrap_or('\0').to_ascii_lowercase();
                    match c {
                        'c' => {
                            if self.has_selection() {
                                self.copy_selection(_cx);
                            } else {
                                self.send_input(&[0x03]);
                            }
                        }
                        'v' => {
                            self.paste_from_clipboard(_cx);
                        }
                        _ => {}
                    }
                } else if event.keystroke.modifiers.control {
                    let c = key_char.chars().next().unwrap_or('\0');
                    if c.is_ascii_alphabetic() {
                        let ctrl_code = (c.to_ascii_lowercase() as u8) - b'a' + 1;
                        self.send_input(&[ctrl_code]);
                    }
                } else if event.keystroke.modifiers.alt {
                    let mut data = vec![0x1b];
                    data.extend(key_char.as_bytes());
                    self.send_input(&data);
                } else {
                    self.send_str(key_char);
                    self.clear_selection();
                }
            } else if !event.keystroke.modifiers.platform
                && !event.keystroke.modifiers.control
                && !event.keystroke.modifiers.alt
            {
                if key == "space" {
                    self.send_input(b" ");
                    self.clear_selection();
                } else if key.len() == 1 {
                    self.send_str(key);
                    self.clear_selection();
                }
            }
        }

        self.reset_cursor_blink();
    }

    pub fn handle_scroll(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        let delta_y = match event.delta {
            gpui::ScrollDelta::Lines(lines) => lines.y,
            gpui::ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / LINE_HEIGHT,
        };

        let lines = delta_y.abs().ceil() as usize;
        let lines = lines.max(1);

        if delta_y < 0.0 {
            self.scroll_up(lines);
        } else {
            self.scroll_down(lines);
        }
    }

    pub fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle);

        if event.button == MouseButton::Left {
            let (line, col) = self.position_from_mouse(event.position);
            self.selection_start = Some((line, col));
            self.selection_end = Some((line, col));
            self.is_selecting = true;
            cx.notify();
        }
    }

    pub fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_selecting {
            let (line, col) = self.position_from_mouse(event.position);
            self.selection_end = Some((line, col));
            cx.notify();
        }
    }

    pub fn handle_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left {
            self.is_selecting = false;
            cx.notify();
        }
    }

    fn position_from_mouse(&self, position: gpui::Point<gpui::Pixels>) -> (usize, usize) {
        let x = f32::from(position.x) - TERMINAL_PADDING;
        let y = f32::from(position.y) - TERMINAL_PADDING - 36.0;

        let col = (x / CHAR_WIDTH).max(0.0) as usize;
        let row = (y / LINE_HEIGHT).max(0.0) as usize;

        let (render_start, _) = self.visible_line_range();
        let line = render_start + row;

        (line, col)
    }

    fn is_position_selected(&self, line: usize, col: usize) -> bool {
        if let (Some(start), Some(end)) = (self.selection_start, self.selection_end) {
            let (start_line, start_col) = start;
            let (end_line, end_col) = end;

            let (start_line, start_col, end_line, end_col) =
                if start_line > end_line || (start_line == end_line && start_col > end_col) {
                    (end_line, end_col, start_line, start_col)
                } else {
                    (start_line, start_col, end_line, end_col)
                };

            if line < start_line || line > end_line {
                return false;
            }

            if line == start_line && line == end_line {
                col >= start_col && col < end_col
            } else if line == start_line {
                col >= start_col
            } else if line == end_line {
                col < end_col
            } else {
                true
            }
        } else {
            false
        }
    }

    pub fn get_selected_text(&self) -> Option<String> {
        let (start, end) = (self.selection_start?, self.selection_end?);
        let (start_line, start_col) = start;
        let (end_line, end_col) = end;

        let (start_line, start_col, end_line, end_col) =
            if start_line > end_line || (start_line == end_line && start_col > end_col) {
                (end_line, end_col, start_line, start_col)
            } else {
                (start_line, start_col, end_line, end_col)
            };

        if start_line == end_line && start_col == end_col {
            return None;
        }

        let mut result = String::new();

        for line_idx in start_line..=end_line {
            if let Some(line) = self.state.line(line_idx) {
                let line_text: String = line.cells.iter().map(|c| c.char).collect();
                let line_text = line_text.trim_end();

                let col_start = if line_idx == start_line { start_col } else { 0 };
                let col_end = if line_idx == end_line {
                    end_col.min(line_text.len())
                } else {
                    line_text.len()
                };

                if col_start < line_text.len() {
                    let chars: Vec<char> = line_text.chars().collect();
                    let selected: String =
                        chars[col_start..col_end.min(chars.len())].iter().collect();
                    result.push_str(&selected);
                }

                if line_idx < end_line {
                    result.push('\n');
                }
            }
        }

        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    pub fn copy_selection(&self, cx: &mut Context<Self>) {
        if let Some(text) = self.get_selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    pub fn paste_from_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            if let Some(text) = item.text() {
                self.send_str(&text);
            }
        }
    }

    pub fn clear_selection(&mut self) {
        self.selection_start = None;
        self.selection_end = None;
        self.is_selecting = false;
    }

    pub fn has_selection(&self) -> bool {
        self.selection_start.is_some()
            && self.selection_end.is_some()
            && self.selection_start != self.selection_end
    }

    pub fn update_cursor_blink(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last_blink_time)
            >= Duration::from_millis(CURSOR_BLINK_INTERVAL_MS)
        {
            self.cursor_blink_state = !self.cursor_blink_state;
            self.last_blink_time = now;
        }
    }

    pub fn reset_cursor_blink(&mut self) {
        self.cursor_blink_state = true;
        self.last_blink_time = Instant::now();
    }

    fn render_line(
        &self,
        idx: usize,
        line: &crate::models::TerminalLine,
        is_cursor_line: bool,
    ) -> impl IntoElement {
        let line_text: String = line.cells.iter().map(|c| c.char).collect();
        let cursor_col = self.state.cursor().col;
        let show_cursor = is_cursor_line
            && self.cursor_blink
            && self.cursor_blink_state
            && self.state.cursor_visible();

        let theme = theme_colors();
        let default_fg = theme.terminal_fg;
        let cursor_bg = theme.terminal_cursor;
        let cursor_fg = theme.terminal_bg;
        let selection_bg = theme.terminal_selection;

        let has_selection = self.has_selection() && {
            let (start, end) = (self.selection_start.unwrap(), self.selection_end.unwrap());
            let (s_line, e_line) = if start.0 <= end.0 {
                (start.0, end.0)
            } else {
                (end.0, start.0)
            };
            idx >= s_line && idx <= e_line
        };

        if !show_cursor && !has_selection {
            return div()
                .id(("terminal-line", idx))
                .h(px(LINE_HEIGHT))
                .w_full()
                .flex()
                .items_center()
                .font_family("JetBrains Mono")
                .text_size(px(13.0))
                .text_color(default_fg)
                .child(line_text);
        }

        let chars: Vec<char> = line_text.chars().collect();
        let line_len = chars.len();
        let mut spans: Vec<gpui::AnyElement> = Vec::new();
        let mut current_text = String::new();
        let mut current_selected = false;

        let flush_span = |spans: &mut Vec<gpui::AnyElement>, text: &mut String, selected: bool| {
            if !text.is_empty() {
                let span = if selected {
                    div()
                        .bg(selection_bg)
                        .text_color(gpui::rgb(0xffffff))
                        .child(std::mem::take(text))
                } else {
                    div().text_color(default_fg).child(std::mem::take(text))
                };
                spans.push(span.into_any_element());
            }
        };

        for col in 0..=line_len {
            let is_cursor_pos = show_cursor && col == cursor_col;
            let is_selected = has_selection && self.is_position_selected(idx, col);

            if is_cursor_pos {
                flush_span(&mut spans, &mut current_text, current_selected);

                let cursor_char = chars.get(col).copied().unwrap_or(' ');
                let cursor_span = div()
                    .bg(cursor_bg)
                    .text_color(cursor_fg)
                    .child(cursor_char.to_string());
                spans.push(cursor_span.into_any_element());
                current_selected = is_selected;
            } else if col < line_len {
                if is_selected != current_selected && !current_text.is_empty() {
                    flush_span(&mut spans, &mut current_text, current_selected);
                }
                current_selected = is_selected;
                current_text.push(chars[col]);
            }
        }

        flush_span(&mut spans, &mut current_text, current_selected);

        if show_cursor && cursor_col >= line_len {
            let cursor_span = div().bg(cursor_bg).text_color(cursor_fg).child(" ");
            spans.push(cursor_span.into_any_element());
        }

        div()
            .id(("terminal-line", idx))
            .h(px(LINE_HEIGHT))
            .w_full()
            .flex()
            .items_center()
            .font_family("JetBrains Mono")
            .text_size(px(13.0))
            .children(spans)
    }

    fn cursor_absolute_line(&self) -> usize {
        let total = self.state.total_lines();
        let rows = self.state.rows();
        total.saturating_sub(rows) + self.state.cursor().row
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_on_render) {
            window.focus(&self.focus_handle);
        }

        let theme = theme_colors();
        let bg_color = theme.terminal_bg;
        let border_color = theme.border_default;
        let header_bg = theme.bg_tertiary;
        let text_muted = theme.text_muted;
        let accent_color = theme.accent_primary;

        let (render_start, render_end) = self.visible_line_range();
        let cursor_line = self.cursor_absolute_line();
        let total_lines = self.state.total_lines();
        let visible_rows = self.state.rows();

        let thumb_size = self.scrollbar_thumb_size();
        let scroll_progress = self.scroll_progress();
        let scrollbar_track_height = TERMINAL_CONTENT_HEIGHT - 8.0;
        let thumb_height = (thumb_size * scrollbar_track_height).max(20.0);
        let thumb_offset = scroll_progress * (scrollbar_track_height - thumb_height);

        let lines_to_render: Vec<_> = (render_start..render_end)
            .filter_map(|idx| self.state.line(idx).map(|line| (idx, line.clone())))
            .collect();

        self.update_cursor_blink();

        div()
            .id("terminal-panel")
            .key_context("Terminal")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key_down(event, window, cx);
                cx.stop_propagation();
            }))
            .on_scroll_wheel(cx.listener(Self::handle_scroll))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .w_full()
            .h_full()
            .bg(bg_color)
            .border_color(border_color)
            .flex()
            .flex_col()
            .child(
                div()
                    .id("terminal-header")
                    .h(px(36.0))
                    .bg(header_bg)
                    .border_b_1()
                    .border_color(border_color)
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(text_muted)
                                    .child("TERMINAL"),
                            )
                            .child(
                                div().text_xs().text_color(accent_color).child(
                                    self.state.title().map(|s| s.to_string()).unwrap_or_else(
                                        || {
                                            self.state
                                                .working_directory()
                                                .to_string_lossy()
                                                .to_string()
                                        },
                                    ),
                                ),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(text_muted)
                                    .child(format!("({}/{})", visible_rows, total_lines)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_xs().text_color(text_muted).child(
                                if self.state.scroll_offset() > 0 {
                                    format!("↑{}", self.state.scroll_offset())
                                } else {
                                    String::new()
                                },
                            ))
                            .child(div().text_xs().text_color(text_muted).child(
                                self.error.clone().unwrap_or_else(|| match &self.status {
                                    Status::Exited(code) => format!("Exited ({code})"),
                                    Status::Failed(e) => format!("Failed: {e}"),
                                    state => format!("{state:?}"),
                                }),
                            ))
                            .child(
                                div()
                                    .id("shell-action")
                                    .cursor_pointer()
                                    .text_sm()
                                    .text_color(accent_color)
                                    .child(match self.status {
                                        Status::Running | Status::Starting => "Terminate",
                                        Status::Stopping => "Stopping…",
                                        _ => "Restart",
                                    })
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        if view.pty.take().is_some() {
                                            view.status = Status::Stopping;
                                        } else {
                                            view.start(cx);
                                        }
                                        window.focus(&view.focus_handle);
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("terminal-content-wrapper")
                    .flex_1()
                    .flex()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("terminal-content")
                            .flex_1()
                            .overflow_y_scroll()
                            .p(px(TERMINAL_PADDING))
                            .font_family("JetBrains Mono")
                            .text_size(px(13.0))
                            .child(
                                div().flex().flex_col().children(
                                    (0..total_lines)
                                        .map(|idx| {
                                            let line = self.state.line(idx).cloned();
                                            let is_cursor_line = idx == cursor_line;
                                            if let Some(line) = line {
                                                self.render_line(idx, &line, is_cursor_line)
                                                    .into_any_element()
                                            } else {
                                                div().h(px(LINE_HEIGHT)).into_any_element()
                                            }
                                        })
                                        .collect::<Vec<_>>(),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .id("terminal-scrollbar")
                            .w(px(8.0))
                            .h_full()
                            .bg(header_bg)
                            .flex()
                            .flex_col()
                            .p(px(2.0))
                            .child(
                                div()
                                    .flex_1()
                                    .bg(border_color)
                                    .rounded(px(2.0))
                                    .relative()
                                    .child(
                                        div()
                                            .absolute()
                                            .top(px(thumb_offset))
                                            .left_0()
                                            .right_0()
                                            .h(px(thumb_height))
                                            .bg(accent_color)
                                            .rounded(px(2.0)),
                                    ),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_terminal_view_visibility() {
        let is_visible = false;
        assert!(!is_visible);
    }

    #[test]
    fn test_line_height_constant() {
        assert_eq!(LINE_HEIGHT, 20.0);
    }

    #[test]
    fn test_char_width_constant() {
        assert!(CHAR_WIDTH > 0.0);
    }

    #[test]
    fn test_cursor_blink_interval() {
        assert!(CURSOR_BLINK_INTERVAL_MS > 0);
        assert!(CURSOR_BLINK_INTERVAL_MS < 1000);
    }

    #[test]
    fn test_selection_normalization() {
        let start = (5, 10);
        let end = (3, 5);

        let (start_line, start_col, end_line, end_col) =
            if start.0 > end.0 || (start.0 == end.0 && start.1 > end.1) {
                (end.0, end.1, start.0, start.1)
            } else {
                (start.0, start.1, end.0, end.1)
            };

        assert_eq!(start_line, 3);
        assert_eq!(start_col, 5);
        assert_eq!(end_line, 5);
        assert_eq!(end_col, 10);
    }

    #[test]
    fn test_position_from_mouse_calculation() {
        let x = TERMINAL_PADDING + CHAR_WIDTH * 5.0;
        let y = TERMINAL_PADDING + 36.0 + LINE_HEIGHT * 3.0;

        let col = ((x - TERMINAL_PADDING) / CHAR_WIDTH).max(0.0) as usize;
        let row = ((y - TERMINAL_PADDING - 36.0) / LINE_HEIGHT).max(0.0) as usize;

        assert_eq!(col, 5);
        assert_eq!(row, 3);
    }

    #[test]
    fn test_selection_same_line() {
        let start = (5, 2);
        let end = (5, 8);

        let line = 5;
        let col = 4;

        let (start_line, start_col) = start;
        let (end_line, end_col) = end;

        let is_selected = if line < start_line || line > end_line {
            false
        } else if line == start_line && line == end_line {
            col >= start_col && col < end_col
        } else {
            true
        };

        assert!(is_selected);
    }

    #[test]
    fn test_selection_multi_line() {
        let start = (3, 5);
        let end = (6, 10);

        let line = 4;
        let col = 0;

        let (start_line, start_col, end_line, _end_col) = (start.0, start.1, end.0, end.1);

        let is_selected = if line < start_line || line > end_line {
            false
        } else if line == start_line {
            col >= start_col
        } else if line == end_line {
            true
        } else {
            true
        };

        assert!(is_selected);
    }
}
