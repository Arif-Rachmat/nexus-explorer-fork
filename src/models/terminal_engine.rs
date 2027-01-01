//! Headless VT state. The PTY owns processes, this module only consumes bytes.
use super::{TerminalCursor, TerminalSettings};
use alacritty_terminal::vte::ansi::CursorShape;
use alacritty_terminal::{
    event::{Event, EventListener},
    term::{test::TermSize, Config, Osc52, TermMode},
    vte::ansi::Processor,
    Term,
};
use portable_pty::PtySize;

pub(crate) struct Listener(flume::Sender<Event>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if matches!(
            event,
            Event::PtyWrite(_) | Event::Title(_) | Event::ResetTitle
        ) {
            let _ = self.0.send(event);
        }
    }
}

pub(crate) struct TerminalEngine {
    pub term: Term<Listener>,
    parser: Processor,
    events: flume::Receiver<Event>,
    pub title: Option<String>,
}

impl TerminalEngine {
    pub fn new(size: PtySize, settings: &TerminalSettings) -> Self {
        let (sender, events) = flume::unbounded();
        let mut config = Config {
            osc52: Osc52::Disabled,
            scrolling_history: settings.scrollback.min(100_000),
            ..Config::default()
        };
        config.default_cursor_style.shape = match settings.cursor {
            TerminalCursor::Block => CursorShape::Block,
            TerminalCursor::Beam => CursorShape::Beam,
            TerminalCursor::Underline => CursorShape::Underline,
        };
        Self {
            term: Term::new(config, &dimensions(size), Listener(sender)),
            parser: Processor::new(),
            events,
            title: None,
        }
    }

    pub fn resize(&mut self, size: PtySize) {
        self.term.resize(dimensions(size));
    }

    /// Replies are generated only by the engine, never by interpreting a title or path.
    pub fn advance(&mut self, bytes: &[u8]) -> String {
        self.parser.advance(&mut self.term, bytes);
        let mut reply = String::new();
        for event in self.events.try_iter() {
            match event {
                Event::PtyWrite(s) => reply.push_str(&s),
                Event::Title(s) => {
                    self.title = Some(s.chars().filter(|c| !c.is_control()).take(128).collect())
                }
                Event::ResetTitle => self.title = None,
                _ => (),
            }
        }
        reply
    }

    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    pub fn finish(&mut self) {
        self.parser.stop_sync(&mut self.term);
    }

    pub fn paste(&self, text: &str) -> String {
        // Embedded ESC/CSI must never be able to end bracketed paste early.
        let text = text.replace(['\x1b', '\u{9b}', '\0'], "");
        if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
            format!("\x1b[200~{text}\x1b[201~")
        } else {
            text.replace("\r\n", "\r").replace('\n', "\r")
        }
    }
}

fn dimensions(size: PtySize) -> TermSize {
    TermSize::new(usize::from(size.cols.max(2)), usize::from(size.rows.max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::{
        grid::{Dimensions, Scroll},
        index::{Column, Line, Point, Side},
        selection::{Selection, SelectionType},
        term::cell::Flags,
        vte::ansi::{Color, Rgb},
    };

    fn engine() -> TerminalEngine {
        TerminalEngine::new(
            PtySize::default(),
            &TerminalSettings {
                scrollback: 10,
                ..Default::default()
            },
        )
    }

    #[test]
    fn applications_can_override_default_cursor() {
        let mut vt = TerminalEngine::new(
            PtySize::default(),
            &TerminalSettings {
                cursor: TerminalCursor::Beam,
                ..Default::default()
            },
        );
        assert_eq!(vt.term.cursor_style().shape, CursorShape::Beam);
        vt.advance(b"\x1b[4 q");
        assert_eq!(vt.term.cursor_style().shape, CursorShape::Underline);
    }

    #[test]
    fn split_utf8_and_wide_selection() {
        let mut vt = engine();
        for byte in "界e\u{301}😀".as_bytes() {
            vt.advance(&[*byte]);
        }
        let grid = vt.term.grid();
        assert_eq!(grid.cursor.point.column, Column(5));
        assert!(grid[Line(0)][Column(1)]
            .flags
            .contains(Flags::WIDE_CHAR_SPACER));
        assert_eq!(grid[Line(0)][Column(2)].zerowidth(), Some(&['\u{301}'][..]));
        let mut selection = Selection::new(
            SelectionType::Simple,
            Point::new(Line(0), Column(0)),
            Side::Left,
        );
        selection.update(Point::new(Line(0), Column(2)), Side::Right);
        vt.term.selection = Some(selection);
        assert_eq!(vt.term.selection_to_string().unwrap(), "界e\u{301}");
    }

    #[test]
    fn colors_and_styles_survive_packet_boundaries() {
        let mut vt = engine();
        vt.advance(b"\x1b[1;3;4;38;2;12;");
        vt.advance(b"34;56;48;5;202mA\x1b[0mB");
        let row = &vt.term.grid()[Line(0)];
        assert_eq!(
            row[Column(0)].fg,
            Color::Spec(Rgb {
                r: 12,
                g: 34,
                b: 56
            })
        );
        assert_eq!(row[Column(0)].bg, Color::Indexed(202));
        assert!(row[Column(0)]
            .flags
            .contains(Flags::BOLD_ITALIC | Flags::UNDERLINE));
        assert!(!row[Column(1)].flags.contains(Flags::BOLD));
    }

    #[test]
    fn alternate_screen_restores_prompt() {
        let mut vt = engine();
        vt.advance(b"prompt\x1b[?1049h\x1b[Heditor\x1b[?1h");
        assert!(vt
            .term
            .mode()
            .contains(TermMode::ALT_SCREEN | TermMode::APP_CURSOR));
        assert_eq!(vt.term.grid()[Line(0)][Column(0)].c, 'e');
        vt.advance(b"\x1b[?1049l");
        assert_eq!(vt.term.grid()[Line(0)][Column(0)].c, 'p');
    }

    #[test]
    fn replies_and_clipboard_boundaries() {
        let mut vt = engine();
        assert_eq!(vt.advance(b"\x1b[6n"), "\x1b[1;1R");
        assert!(vt
            .advance(b"\x1b]52;c;?\x07\x1b]52;c;ZGF0YQ==\x07")
            .is_empty());
        assert_eq!(vt.paste("a\r\nb"), "a\rb");
        vt.advance(b"\x1b[?2004h");
        assert_eq!(vt.paste("a\x1b[201~b"), "\x1b[200~a[201~b\x1b[201~");
    }

    #[test]
    fn bounded_history_and_visible_rows_only() {
        let mut vt = engine();
        vt.resize(PtySize {
            rows: 3,
            cols: 5,
            ..Default::default()
        });
        for _ in 0..100 {
            vt.advance(b"abc\r\n");
        }
        assert_eq!(vt.term.history_size(), 10);
        vt.term.scroll_display(Scroll::Top);
        assert_eq!(vt.term.grid().display_offset(), 10);
        assert_eq!(vt.term.renderable_content().display_iter.count(), 15);
    }

    #[test]
    fn sustained_output_preserves_history_limit_and_final_text() {
        use alacritty_terminal::grid::Dimensions;
        let mut vt = TerminalEngine::new(PtySize::default(), &TerminalSettings::default());
        let packet = "\x1b[32mgreen\x1b[0m 界 e\u{301}\r\n".repeat(128);
        let start = std::time::Instant::now();
        for _ in 0..128 {
            assert!(vt.advance(packet.as_bytes()).is_empty());
        }
        eprintln!(
            "Parsed {} bytes in {:?}",
            packet.len() * 128,
            start.elapsed()
        );
        assert_eq!(vt.term.history_size(), 10_000);
        vt.advance(b"done");
        assert_eq!(vt.term.grid()[vt.term.bottommost_line()][Column(0)].c, 'd');
    }

    #[test]
    fn exit_flushes_incomplete_synchronized_update() {
        let mut vt = engine();
        vt.advance(b"\x1b[?2026hfinal");
        assert!(vt.sync_deadline().is_some());
        vt.finish();
        assert!(vt.sync_deadline().is_none());
        assert_eq!(vt.term.grid()[Line(0)][Column(4)].c, 'l');
    }
}
