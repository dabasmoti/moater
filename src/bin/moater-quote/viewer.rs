//! The viewer of a file from the `files` list: line numbers, syntax colours, scrolling, and a marked line range to quote to the agent.

use std::io::Read;
use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};

use unicode_width::UnicodeWidthStr;

use crate::highlight::{self, Lang, Tok};
use crate::quote;

/// A jump puts the target line this fraction of a page below the top, so the lines
/// before it give context.
const JUMP_CONTEXT_DIV: usize = 3;
/// Most bytes of a file the viewer reads, so a huge log cannot stall the popup.
const MAX_VIEW_BYTES: usize = 4 * 1024 * 1024;
/// Columns one h or l press scrolls.
const H_SCROLL_COLS: usize = 8;

/// What a viewer key asks the caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewStep {
    Stay,
    /// Back to the list.
    Back,
    /// Close moater-quote.
    Close,
    /// Open the comment popup for the marked lines.
    Comment,
}

pub struct Viewer {
    /// The path as the title and the quote header show it.
    pub shown: String,
    pub lines: Vec<String>,
    pub colored: Vec<Vec<(String, Tok)>>,
    /// Why the text is not the whole file, if it is not.
    pub note: Option<String>,
    pub cursor: usize,
    pub top: usize,
    /// First text column on screen.
    pub left: usize,
    pub mark: Option<usize>,
    /// Text rows and text columns on screen.
    pub rows: usize,
    pub cols: usize,
    /// Width of the widest line.
    widest: usize,
    /// The line a mouse drag started on, and whether it started on the line numbers.
    drag: Option<(usize, bool)>,
}

impl Viewer {
    pub fn new(shown: String, lines: Vec<String>, lang: Lang) -> Self {
        let mut state = highlight::State::default();
        let colored = lines.iter().map(|l| highlight::line(lang, l, &mut state)).collect();
        let widest = lines.iter().map(|l| l.width()).max().unwrap_or(0);
        Self {
            shown,
            lines,
            colored,
            note: None,
            cursor: 0,
            top: 0,
            left: 0,
            mark: None,
            rows: 1,
            cols: 1,
            widest,
            drag: None,
        }
    }

    /// The file at `path`, its first `MAX_VIEW_BYTES` only. A file that cannot be shown
    /// (missing, unreadable, binary) gives an empty viewer with a note that says why.
    pub fn open(path: &Path, shown: String) -> Self {
        let mut bytes = Vec::new();
        let read = std::fs::File::open(path)
            .and_then(|f| f.take(MAX_VIEW_BYTES as u64).read_to_end(&mut bytes));
        let (note, readable) = match read {
            Err(e) => (Some(format!("cannot read the file: {e}")), false),
            Ok(_) if bytes.contains(&0) => (Some("binary file".to_string()), false),
            Ok(n) if n == MAX_VIEW_BYTES => (Some(format!("only the first {MAX_VIEW_BYTES} bytes")), true),
            Ok(_) => (None, true),
        };
        let lines = if readable {
            quote::lines(&String::from_utf8_lossy(&bytes))
        } else {
            Vec::new()
        };
        Self {
            note,
            ..Self::new(shown, lines, highlight::lang_for(path))
        }
    }

    /// Width of the line-number column, with the space after it.
    pub fn gutter(&self) -> usize {
        self.lines.len().max(1).to_string().len() + 1
    }

    fn last(&self) -> usize {
        self.lines.len().saturating_sub(1)
    }

    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(self.rows)
    }

    /// Set the text area to `rows` by `cols` cells, and keep the view inside the file.
    pub fn set_size(&mut self, rows: usize, cols: usize) {
        self.rows = rows.max(1);
        self.cols = cols.max(1);
        self.top = self.top.min(self.max_top());
        self.left = self.left.min(self.widest.saturating_sub(self.cols));
        self.show_cursor();
    }

    fn show_cursor(&mut self) {
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + self.rows {
            self.top = self.cursor + 1 - self.rows;
        }
    }

    fn go(&mut self, line: usize) {
        self.cursor = line.min(self.last());
        self.show_cursor();
    }

    /// Put the cursor on 1-based `line`, with some lines above it for context.
    pub fn jump(&mut self, line: u32) {
        self.cursor = (line as usize).saturating_sub(1).min(self.last());
        self.top = self
            .cursor
            .saturating_sub(self.rows / JUMP_CONTEXT_DIV)
            .min(self.max_top());
    }

    /// Scroll the page `n` lines; the cursor moves with it only to stay on screen.
    pub fn scroll(&mut self, down: bool, n: usize) {
        self.top = if down {
            (self.top + n).min(self.max_top())
        } else {
            self.top.saturating_sub(n)
        };
        self.cursor = self
            .cursor
            .clamp(self.top, (self.top + self.rows).saturating_sub(1).min(self.last()));
    }

    pub fn on_key(&mut self, k: KeyEvent) -> ViewStep {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let half = (self.rows / 2).max(1);
        let line = self.cursor;
        match k.code {
            KeyCode::Esc if self.mark.is_some() => self.mark = None,
            KeyCode::Esc => return ViewStep::Back,
            KeyCode::Char('q') => return ViewStep::Close,
            KeyCode::Char('d') if ctrl => self.go(line + half),
            KeyCode::Char('u') if ctrl => self.go(line.saturating_sub(half)),
            KeyCode::Char('j') | KeyCode::Down => self.go(line + 1),
            KeyCode::Char('k') | KeyCode::Up => self.go(line.saturating_sub(1)),
            KeyCode::PageDown => self.go(line + self.rows),
            KeyCode::PageUp => self.go(line.saturating_sub(self.rows)),
            KeyCode::Char('g') | KeyCode::Home => self.go(0),
            KeyCode::Char('G') | KeyCode::End => self.go(self.last()),
            KeyCode::Char('h') | KeyCode::Left => {
                self.left = self.left.saturating_sub(H_SCROLL_COLS)
            }
            KeyCode::Char('l') | KeyCode::Right => {
                self.left = (self.left + H_SCROLL_COLS).min(self.widest.saturating_sub(self.cols))
            }
            KeyCode::Char('v') => {
                self.mark = if self.mark.is_some() { None } else { Some(self.cursor) }
            }
            KeyCode::Char('c') if !self.lines.is_empty() => return ViewStep::Comment,
            _ => {}
        }
        ViewStep::Stay
    }

    /// A mouse event at text-area `row` (negative above it) and `col` (from the left edge
    /// of the line numbers). A drag marks lines and letting go opens the comment, as in
    /// moater's diff; a click on a line number comments on that one line.
    pub fn on_mouse(&mut self, kind: MouseEventKind, row: isize, col: usize) -> ViewStep {
        let line = |v: &Self| (v.top + row.clamp(0, v.rows as isize - 1) as usize).min(v.last());
        match kind {
            MouseEventKind::Down(MouseButton::Left)
                if row >= 0 && (row as usize) < self.rows && !self.lines.is_empty() =>
            {
                self.cursor = line(self);
                self.mark = None;
                self.drag = Some((self.cursor, col < self.gutter()));
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                let Some((anchor, _)) = self.drag else {
                    return ViewStep::Stay;
                };
                // Dragging past the top or bottom row scrolls.
                if row < 0 {
                    self.scroll(false, 1);
                } else if row as usize >= self.rows {
                    self.scroll(true, 1);
                }
                self.cursor = line(self);
                self.mark = Some(anchor);
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let Some((anchor, on_gutter)) = self.drag.take() else {
                    return ViewStep::Stay;
                };
                if self.mark.is_some_and(|m| m != self.cursor) {
                    return ViewStep::Comment;
                }
                self.mark = None;
                if on_gutter && col < self.gutter() && line(self) == anchor {
                    return ViewStep::Comment;
                }
            }
            _ => {}
        }
        ViewStep::Stay
    }

    /// The marked lines (or the cursor line), first and last index.
    pub fn range(&self) -> (usize, usize) {
        let a = self.mark.unwrap_or(self.cursor);
        (a.min(self.cursor), a.max(self.cursor))
    }

    /// The quote of the marked lines: the header `path:first-last` (1-based) and the lines without the indent they share. Blank lines stay, so the
    /// header range stays true.
    pub fn quote(&self) -> (Option<String>, Vec<String>) {
        let (lo, hi) = self.range();
        let picked = self.lines.get(lo..=hi).unwrap_or(&[]);
        let quote = quote::dedent_keep(picked);
        let header = if lo == hi {
            format!("{}:{}", self.shown, lo + 1)
        } else {
            format!("{}:{}-{}", self.shown, lo + 1, hi + 1)
        };
        (Some(header), quote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(n: usize) -> Viewer {
        let lines = (1..=n).map(|i| format!("line {i}")).collect();
        let mut v = Viewer::new("src/a.rs".into(), lines, Lang::Plain);
        v.set_size(10, 20);
        v
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn jump_puts_the_line_on_screen_with_context_above() {
        let mut v = viewer(100);
        v.jump(50);
        assert_eq!(v.cursor, 49);
        assert_eq!(v.top, 49 - v.rows / JUMP_CONTEXT_DIV);
        // Past the end goes to the last line, and the page does not scroll past the end.
        v.jump(500);
        assert_eq!((v.cursor, v.top), (99, 90));
        v.jump(1);
        assert_eq!((v.cursor, v.top), (0, 0));
    }

    #[test]
    fn keys_move_and_stay_inside_the_file() {
        let mut v = viewer(100);
        v.on_key(key(KeyCode::Char('j')));
        v.on_key(key(KeyCode::Down));
        assert_eq!(v.cursor, 2);
        v.on_key(ctrl('d'));
        assert_eq!(v.cursor, 7);
        v.on_key(key(KeyCode::PageDown));
        assert_eq!((v.cursor, v.top), (17, 8));
        v.on_key(key(KeyCode::Char('G')));
        assert_eq!((v.cursor, v.top), (99, 90));
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!(v.cursor, 99);
        v.on_key(ctrl('u'));
        assert_eq!(v.cursor, 94);
        v.on_key(key(KeyCode::Char('g')));
        assert_eq!((v.cursor, v.top), (0, 0));
        v.on_key(key(KeyCode::Up));
        assert_eq!(v.cursor, 0);
    }

    #[test]
    fn a_short_file_never_scrolls() {
        let mut v = viewer(3);
        v.scroll(true, 5);
        v.on_key(key(KeyCode::Char('G')));
        assert_eq!((v.cursor, v.top), (2, 0));
    }

    #[test]
    fn wheel_scrolls_the_page_and_takes_the_cursor_along() {
        let mut v = viewer(100);
        v.scroll(true, 3);
        assert_eq!((v.top, v.cursor), (3, 3));
        v.scroll(true, 1000);
        assert_eq!((v.top, v.cursor), (90, 90));
        v.scroll(false, 1000);
        assert_eq!((v.top, v.cursor), (0, 9));
    }

    #[test]
    fn horizontal_scroll_only_as_far_as_the_widest_line() {
        let mut v = Viewer::new("a".into(), vec!["x".repeat(30), "y".into()], Lang::Plain);
        v.set_size(10, 20);
        v.on_key(key(KeyCode::Char('l')));
        assert_eq!(v.left, H_SCROLL_COLS);
        v.on_key(key(KeyCode::Char('l')));
        assert_eq!(v.left, 10);
        v.on_key(key(KeyCode::Char('h')));
        v.on_key(key(KeyCode::Char('h')));
        assert_eq!(v.left, 0);
        let mut v = viewer(3);
        v.on_key(key(KeyCode::Char('l')));
        assert_eq!(v.left, 0);
    }

    fn mouse(kind: MouseEventKind, row: isize, col: usize) -> (MouseEventKind, isize, usize) {
        (kind, row, col)
    }

    #[test]
    fn a_drag_marks_lines_and_letting_go_opens_the_comment() {
        let mut v = viewer(30);
        v.set_size(10, 40);
        let text = v.gutter() + 2;
        let left = MouseButton::Left;
        for (kind, row, col) in [
            mouse(MouseEventKind::Down(left), 2, text),
            mouse(MouseEventKind::Drag(left), 4, text),
        ] {
            assert_eq!(v.on_mouse(kind, row, col), ViewStep::Stay);
        }
        assert_eq!(v.range(), (2, 4));
        assert_eq!(v.on_mouse(MouseEventKind::Up(left), 4, text), ViewStep::Comment);
        // A drag past the bottom row scrolls and takes the mark along.
        v.mark = None;
        v.on_mouse(MouseEventKind::Down(left), 8, text);
        v.on_mouse(MouseEventKind::Drag(left), 12, text);
        assert_eq!(v.top, 1);
        assert_eq!(v.range(), (8, 10));
        // A click on the text only moves the cursor; a click on a line number quotes it.
        v.on_mouse(MouseEventKind::Up(left), 12, text);
        v.mark = None;
        v.on_mouse(MouseEventKind::Down(left), 3, text);
        assert_eq!(v.on_mouse(MouseEventKind::Up(left), 3, text), ViewStep::Stay);
        assert_eq!((v.cursor, v.mark), (4, None));
        v.on_mouse(MouseEventKind::Down(left), 5, 0);
        assert_eq!(v.on_mouse(MouseEventKind::Up(left), 5, 0), ViewStep::Comment);
        assert_eq!(v.range(), (6, 6));
    }

    #[test]
    fn mark_and_comment_quote_the_line_range() {
        let mut v = Viewer::new(
            "src/a.rs".into(),
            vec![
                "fn a() {".into(),
                "    let x = 1;".into(),
                "".into(),
                "    x".into(),
                "}".into(),
            ],
            Lang::Rust,
        );
        v.set_size(10, 20);
        // No mark: the cursor line alone.
        assert_eq!(
            v.quote(),
            (Some("src/a.rs:1".to_string()), vec!["fn a() {".to_string()])
        );
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!(v.on_key(key(KeyCode::Char('v'))), ViewStep::Stay);
        v.on_key(key(KeyCode::Char('j')));
        v.on_key(key(KeyCode::Char('j')));
        assert_eq!(v.on_key(key(KeyCode::Char('c'))), ViewStep::Comment);
        // The shared indent goes; the blank line inside stays, so the header range holds.
        let lines: Vec<String> = ["let x = 1;", "", "x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(v.quote(), (Some("src/a.rs:2-4".to_string()), lines));
        // A mark upwards gives the same range in text order.
        v.on_key(key(KeyCode::Esc));
        assert_eq!(v.mark, None);
        v.on_key(key(KeyCode::Char('v')));
        v.on_key(key(KeyCode::Char('k')));
        v.on_key(key(KeyCode::Char('k')));
        assert_eq!(v.quote().0.as_deref(), Some("src/a.rs:2-4"));
    }

    #[test]
    fn esc_goes_back_and_q_closes() {
        let mut v = viewer(3);
        assert_eq!(v.on_key(key(KeyCode::Esc)), ViewStep::Back);
        assert_eq!(v.on_key(key(KeyCode::Char('q'))), ViewStep::Close);
    }

    #[test]
    fn open_reads_lines_and_notes_binary_and_missing_files() {
        let dir = std::env::temp_dir().join(format!("moater-viewer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text = dir.join("a.rs");
        std::fs::write(&text, "fn a() {}\r\n\tx\n").unwrap();
        let v = Viewer::open(&text, "a.rs".into());
        assert_eq!(v.lines, ["fn a() {}", "    x"]);
        assert_eq!(v.note, None);
        assert!(v.colored[0].iter().any(|(_, t)| *t == Tok::Keyword));
        let bin = dir.join("b.bin");
        std::fs::write(&bin, b"a\0b").unwrap();
        let v = Viewer::open(&bin, "b.bin".into());
        assert!(v.lines.is_empty() && v.note.is_some());
        let v = Viewer::open(&dir.join("gone"), "gone".into());
        assert!(v.lines.is_empty() && v.note.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
