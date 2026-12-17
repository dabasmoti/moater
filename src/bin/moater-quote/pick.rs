//! `quote` mode (ctrl+b a), as in v0.1.0: the agent pane's recent output full screen, a
//! text selection in it by mouse drag or keys, then a comment box under the selection. A
//! text selected in herdr skips the selection and goes straight to the comment box.

use std::io::{self, Write};

use crossterm::cursor::MoveTo;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind, MouseButton};
use crossterm::queue;
use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use unicode_width::UnicodeWidthChar;

use crate::editor::{BoxRow, EditKey, Editor, Part};
use crate::quote::{self, Pos};

/// Lines one mouse wheel step scrolls.
const WHEEL_LINES: usize = 3;
/// Rows that are not content: the title row and the key bar.
pub const CHROME_ROWS: usize = 2;
/// Columns before the text of a picker row: the cursor-line marker.
const GUTTER: usize = 1;
const SEL_BG: Color = Color::Rgb {
    r: 0x2b,
    g: 0x4b,
    b: 0x75,
};
const BAR_BG: Color = Color::Rgb {
    r: 0x22,
    g: 0x26,
    b: 0x30,
};
pub const ACCENT: Color = Color::Cyan;
/// Background of the comment box, a little lighter than the pane.
pub const BOX_BG: Color = Color::Rgb { r: 40, g: 46, b: 58 };
/// Text rows the comment box shows before it scrolls.
const COMMENT_ROWS: usize = 4;
pub const DIM: Color = Color::DarkGrey;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct St {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub reverse: bool,
}

pub type Seg = (String, St);

pub fn fg(c: Color) -> St {
    St {
        fg: Some(c),
        ..St::default()
    }
}

enum Mode {
    Pick,
    Comment,
}

pub struct App {
    pub target: String,
    lines: Vec<String>,
    cursor: Pos,
    anchor: Option<Pos>,
    /// First picker line on screen.
    top: usize,
    /// The left button is down and dragging a selection.
    dragging: bool,
    /// The quote; set when the picker is done, or at start from a herdr selection.
    pub quote: Vec<String>,
    pub comment: Editor,
    mode: Mode,
    /// Content rows on screen, set before each draw.
    pub rows: usize,
    /// Comments typed into the agent input in this run, and the agent's name.
    sent: usize,
    agent: String,
    /// The last send error, shown until the next key.
    error: Option<String>,
}

pub enum Step {
    Stay,
    Cancel,
    Send,
}

impl App {
    /// The picker over `lines` (the agent's recent output), with the cursor on the last
    /// line, where the newest output is. A non-empty herdr `selection` is the quote
    /// instead, and the comment box opens at once.
    pub fn new(target: String, lines: Vec<String>, selection: &str) -> Self {
        let selected = quote::dedent(&quote::lines(selection));
        let (lines, mode) = if selected.is_empty() {
            (lines, Mode::Pick)
        } else {
            (Vec::new(), Mode::Comment)
        };
        let last = lines.len().saturating_sub(1);
        Self {
            target,
            lines,
            cursor: Pos { line: last, col: 0 },
            anchor: None,
            top: 0,
            dragging: false,
            quote: selected,
            comment: Editor::default(),
            mode,
            rows: 1,
            sent: 0,
            agent: String::new(),
            error: None,
        }
    }

    /// Put the longer output read later in place of the screen the picker started with.
    /// The new lines end with the old ones, so every place moves down by the lines added.
    pub fn set_lines(&mut self, lines: Vec<String>) {
        let added = lines.len().saturating_sub(self.lines.len());
        if added == 0 {
            return;
        }
        self.lines = lines;
        self.cursor.line += added;
        if let Some(a) = self.anchor.as_mut() {
            a.line += added;
        }
        self.top += added;
    }

    /// The comment is in the `agent` input: back to the picker where it was, with nothing
    /// marked, for the next quote.
    pub fn sent(&mut self, agent: &str) {
        self.sent += 1;
        self.agent = agent.to_string();
        self.anchor = None;
        self.quote.clear();
        self.comment = Editor::default();
        self.mode = Mode::Pick;
    }

    /// The send failed: the comment box stays open with the comment, and the error shows.
    pub fn failed(&mut self, error: String) {
        self.error = Some(error);
    }

    /// False for a herdr selection, which comes with no output to select in.
    pub fn has_lines(&self) -> bool {
        !self.lines.is_empty()
    }

    /// True when a comment is already in the input, so the next one starts after a blank
    /// line.
    pub fn separate(&self) -> bool {
        self.sent > 0
    }

    /// The status before the keys in the bottom bar: the send error, or how many comments
    /// wait in the agent input.
    pub fn footer(&self) -> String {
        match (&self.error, self.sent) {
            (Some(e), _) => format!(" {e} "),
            (None, 0) => String::new(),
            (None, n) => {
                let s = if n == 1 { "" } else { "s" };
                format!(" {n} comment{s} in {} input, not sent · esc close ", self.agent)
            }
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        if matches!(self.mode, Mode::Comment) {
            self.comment.insert(&quote::sanitize(text));
        }
    }

    fn line_len(&self, line: usize) -> usize {
        self.lines.get(line).map_or(0, |l| l.chars().count())
    }

    fn last_line(&self) -> usize {
        self.lines.len().saturating_sub(1)
    }

    /// Put the cursor on `line`, keeping its column inside the line, and scroll to it.
    fn go_line(&mut self, line: usize) {
        self.cursor.line = line.min(self.last_line());
        self.cursor.col = self
            .cursor
            .col
            .min(self.line_len(self.cursor.line).saturating_sub(1));
        self.show_cursor();
    }

    pub fn show_cursor(&mut self) {
        if self.cursor.line < self.top {
            self.top = self.cursor.line;
        } else if self.cursor.line >= self.top + self.rows {
            self.top = self.cursor.line + 1 - self.rows;
        }
    }

    fn max_top(&self) -> usize {
        self.lines.len().saturating_sub(self.rows)
    }

    /// Take the selection (or the cursor line when nothing is marked) as the quote.
    fn take_quote(&mut self) {
        let (a, b) = match self.anchor {
            Some(a) => (a, self.cursor),
            None => (
                Pos {
                    line: self.cursor.line,
                    col: 0,
                },
                Pos {
                    line: self.cursor.line,
                    col: usize::MAX / 2,
                },
            ),
        };
        self.quote = quote::extract(&self.lines, a, b);
        if !self.quote.is_empty() {
            self.mode = Mode::Comment;
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return Step::Cancel;
        }
        self.error = None;
        match self.mode {
            Mode::Pick => self.pick_key(k, ctrl),
            Mode::Comment => self.comment_key(k),
        }
    }

    fn pick_key(&mut self, k: KeyEvent, ctrl: bool) -> Step {
        let half = (self.rows / 2).max(1);
        let line = self.cursor.line;
        match k.code {
            KeyCode::Esc if self.anchor.is_some() => self.anchor = None,
            KeyCode::Esc | KeyCode::Char('q') => return Step::Cancel,
            KeyCode::Char('d') if ctrl => self.go_line(line + half),
            KeyCode::Char('u') if ctrl => self.go_line(line.saturating_sub(half)),
            KeyCode::Char('j') | KeyCode::Down => self.go_line(line + 1),
            KeyCode::Char('k') | KeyCode::Up => self.go_line(line.saturating_sub(1)),
            KeyCode::PageDown => self.go_line(line + self.rows),
            KeyCode::PageUp => self.go_line(line.saturating_sub(self.rows)),
            KeyCode::Char('g') | KeyCode::Home => self.go_line(0),
            KeyCode::Char('G') | KeyCode::End => self.go_line(self.last_line()),
            KeyCode::Char('h') | KeyCode::Left => {
                self.cursor.col = self.cursor.col.saturating_sub(1)
            }
            KeyCode::Char('l') | KeyCode::Right => {
                self.cursor.col = (self.cursor.col + 1).min(self.line_len(line).saturating_sub(1))
            }
            KeyCode::Char('0') | KeyCode::Char('^') => self.cursor.col = 0,
            KeyCode::Char('$') => self.cursor.col = self.line_len(line).saturating_sub(1),
            KeyCode::Char('w') => self.cursor.col = self.word_jump(true),
            KeyCode::Char('b') => self.cursor.col = self.word_jump(false),
            KeyCode::Char('v') | KeyCode::Char(' ') => {
                self.anchor = if self.anchor.is_some() {
                    None
                } else {
                    Some(self.cursor)
                };
            }
            KeyCode::Enter => self.take_quote(),
            _ => {}
        }
        Step::Stay
    }

    /// Column of the next (or previous) word start on the cursor line.
    fn word_jump(&self, forward: bool) -> usize {
        let chars: Vec<char> = self
            .lines
            .get(self.cursor.line)
            .map_or(Vec::new(), |l| l.chars().collect());
        let is_start =
            |i: usize| !chars[i].is_whitespace() && (i == 0 || chars[i - 1].is_whitespace());
        if forward {
            (self.cursor.col + 1..chars.len())
                .find(|i| is_start(*i))
                .unwrap_or(chars.len().saturating_sub(1))
        } else {
            (0..self.cursor.col)
                .rev()
                .find(|i| is_start(*i))
                .unwrap_or(0)
        }
    }

    fn comment_key(&mut self, k: KeyEvent) -> Step {
        match self.comment.on_key(k) {
            EditKey::Edited => {}
            EditKey::Submit => return Step::Send,
            // Back to the picker, or out when the quote came from a herdr selection.
            EditKey::Cancel if self.lines.is_empty() => return Step::Cancel,
            EditKey::Cancel => self.mode = Mode::Pick,
        }
        Step::Stay
    }

    /// The text position under screen cell (`x`, `y`), if `y` is a picker row.
    fn pos_at(&self, x: u16, y: u16) -> Option<Pos> {
        let row = usize::from(y).checked_sub(1).filter(|r| *r < self.rows)?;
        let line = (self.top + row).min(self.last_line());
        let text = self.lines.get(line)?;
        let col = quote::char_at_col(text, usize::from(x).saturating_sub(GUTTER));
        Some(Pos { line, col })
    }

    pub fn on_mouse(&mut self, m: MouseEvent) -> Step {
        match (&self.mode, m.kind) {
            (Mode::Pick, MouseEventKind::ScrollDown) => {
                self.top = (self.top + WHEEL_LINES).min(self.max_top())
            }
            (Mode::Pick, MouseEventKind::ScrollUp) => {
                self.top = self.top.saturating_sub(WHEEL_LINES)
            }
            (Mode::Pick, MouseEventKind::Down(MouseButton::Left)) => {
                if let Some(p) = self.pos_at(m.column, m.row) {
                    self.cursor = p;
                    self.anchor = Some(p);
                    self.dragging = true;
                }
            }
            (Mode::Pick, MouseEventKind::Drag(MouseButton::Left)) if self.dragging => {
                // Dragging past the top or bottom row scrolls the text.
                if m.row == 0 {
                    self.top = self.top.saturating_sub(1);
                } else if usize::from(m.row) > self.rows {
                    self.top = (self.top + 1).min(self.max_top());
                }
                let row = m.row.clamp(1, self.rows as u16);
                if let Some(p) = self.pos_at(m.column, row) {
                    self.cursor = p;
                }
            }
            (Mode::Pick, MouseEventKind::Up(MouseButton::Left)) if self.dragging => {
                self.dragging = false;
                // A click only moves the cursor; a drag selects and goes to the comment.
                if self.anchor == Some(self.cursor) {
                    self.anchor = None;
                } else {
                    self.take_quote();
                }
            }
            _ => {}
        }
        Step::Stay
    }
}

pub fn draw(out: &mut impl Write, app: &App, w: usize, h: usize) -> io::Result<()> {
    queue!(out, BeginSynchronizedUpdate)?;
    let body = h.saturating_sub(CHROME_ROWS);
    let (title, keys) = match app.mode {
        Mode::Pick => (
            format!(" moater-quote · select text from {}", app.target),
            // After a comment the footer says what Esc does.
            if app.sent > 0 {
                " drag with the mouse, or: hjkl w b move  v mark  enter quote "
            } else {
                " drag with the mouse, or: hjkl w b move  v mark  enter quote  esc cancel "
            },
        ),
        Mode::Comment => (
            " moater-quote · your comment".to_string(),
            " type your comment in the box ",
        ),
    };
    let title_st = St {
        bold: true,
        ..fg(ACCENT)
    };
    line(out, 0, w, &[(title, title_st)], None)?;
    let rows = match app.mode {
        Mode::Pick => pick_rows(app, w, body),
        Mode::Comment => comment_rows(app, w, body),
    };
    for y in 0..body {
        let segs = rows.get(y).map_or(&[][..], |r| &r[..]);
        line(out, 1 + y, w, segs, None)?;
    }
    let status = St {
        bold: true,
        bg: Some(if app.error.is_some() { Color::Red } else { Color::Yellow }),
        ..fg(Color::Black)
    };
    let footer = app.footer();
    let mut bar = vec![(keys.to_string(), fg(DIM))];
    if !footer.is_empty() {
        bar.insert(0, (footer, status));
    }
    line(out, h.saturating_sub(1), w, &bar, Some(BAR_BG))?;
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

/// The picker rows on screen, each cut at `w` columns. Chars of one style share a segment:
/// `line` sets the style once per segment.
fn pick_rows(app: &App, w: usize, body: usize) -> Vec<Vec<Seg>> {
    /// Columns of the cursor mark at the start of each row.
    const MARK_COLS: usize = 1;
    let sel = app.anchor.map(|a| quote::ordered(a, app.cursor));
    (app.top..(app.top + body).min(app.lines.len()))
        .map(|i| {
            let mark = if i == app.cursor.line { "▌" } else { " " };
            let mut segs: Vec<Seg> = vec![(mark.to_string(), fg(ACCENT))];
            let mut used = MARK_COLS;
            // An empty cursor line still shows the cursor as one cell.
            let pad = (i == app.cursor.line && app.lines[i].is_empty()).then_some(' ');
            for (j, c) in app.lines[i].chars().chain(pad).enumerate() {
                let cw = if c.is_control() { 0 } else { c.width().unwrap_or(0) };
                if used + cw > w {
                    break;
                }
                used += cw;
                let here = Pos { line: i, col: j };
                let selected = sel.is_some_and(|(lo, hi)| lo <= here && here <= hi);
                let st = St {
                    bg: selected.then_some(SEL_BG),
                    reverse: here == app.cursor,
                    ..St::default()
                };
                // The mark is a segment of its own, never joined with the text.
                let past_mark = segs.len() > 1;
                match segs.last_mut() {
                    Some((text, last)) if past_mark && *last == st => text.push(c),
                    _ => segs.push((c.to_string(), st)),
                }
            }
            segs
        })
        .collect()
}

/// Comment box rows as screen segments, one column in from the left edge.
pub fn box_segs(rows: Vec<BoxRow>) -> Vec<Vec<Seg>> {
    let on_box = |st: St| St { bg: Some(BOX_BG), ..st };
    rows.into_iter()
        .map(|row| {
            let mut segs = vec![(" ".to_string(), St::default())];
            segs.extend(row.into_iter().map(|(text, part)| {
                let st = match part {
                    Part::Border => on_box(fg(ACCENT)),
                    Part::Text => on_box(St::default()),
                    Part::Cursor => St { reverse: true, ..on_box(St::default()) },
                    Part::Hint => on_box(fg(DIM)),
                };
                (text, st)
            }));
            segs
        })
        .collect()
}

/// Comment mode: the picker (or the quote from a herdr selection) stays on screen and a
/// small comment box opens under the quoted lines, or above them when there is no room.
fn comment_rows(app: &App, w: usize, body: usize) -> Vec<Vec<Seg>> {
    let (mut rows, lo, hi) = if app.lines.is_empty() {
        let quote: Vec<Vec<Seg>> = app.quote.iter().map(|l| vec![(format!(" │ {l}"), fg(DIM))]).collect();
        let n = quote.len().max(1);
        (quote, 0, n - 1)
    } else {
        let (a, b) = app.anchor.map_or((app.cursor, app.cursor), |a| quote::ordered(a, app.cursor));
        let screen = |line: usize| line.saturating_sub(app.top).min(body.saturating_sub(1));
        (pick_rows(app, w, body), screen(a.line), screen(b.line))
    };
    rows.resize(body, Vec::new());
    let hint = "enter: put in agent input (not sent) · alt-enter: new line · esc: back";
    let boxed = box_segs(app.comment.box_rows(w.saturating_sub(2), COMMENT_ROWS, hint));
    let at = if hi + 1 + boxed.len() <= body {
        hi + 1
    } else if lo >= boxed.len() {
        lo - boxed.len()
    } else {
        body.saturating_sub(boxed.len())
    };
    for (k, r) in boxed.into_iter().enumerate() {
        if let Some(row) = rows.get_mut(at + k) {
            *row = r;
        }
    }
    rows.truncate(body);
    rows
}

/// One screen row of exactly `w` columns.
pub fn line(
    out: &mut impl Write,
    y: usize,
    w: usize,
    segs: &[Seg],
    fill: Option<Color>,
) -> io::Result<()> {
    queue!(out, MoveTo(0, y as u16))?;
    let mut used = 0;
    'segs: for (text, st) in segs {
        queue!(out, SetAttribute(Attribute::Reset), ResetColor)?;
        if let Some(c) = st.fg {
            queue!(out, SetForegroundColor(c))?;
        }
        if let Some(c) = st.bg.or(fill) {
            queue!(out, SetBackgroundColor(c))?;
        }
        if st.bold {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        if st.reverse {
            queue!(out, SetAttribute(Attribute::Reverse))?;
        }
        for c in text.chars() {
            let cw = if c.is_control() {
                0
            } else {
                c.width().unwrap_or(0)
            };
            if cw == 0 {
                continue;
            }
            if used + cw > w {
                break 'segs;
            }
            queue!(out, Print(c))?;
            used += cw;
        }
    }
    queue!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    if let Some(c) = fill {
        queue!(out, SetBackgroundColor(c))?;
    }
    queue!(out, Print(" ".repeat(w.saturating_sub(used))), ResetColor)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn picker(lines: &[&str]) -> App {
        let mut app = App::new("w:p1".into(), lines.iter().map(|l| l.to_string()).collect(), "");
        app.rows = 10;
        app.show_cursor();
        app
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn a_long_line_becomes_a_few_segments_cut_at_the_width() {
        const W: usize = 40;
        let long = "x".repeat(10_000);
        let mut app = picker(&[&long, "b"]);
        app.cursor = Pos { line: 1, col: 0 };
        let rows = pick_rows(&app, W, 2);
        // One segment per style run, not one per char, and nothing past the screen.
        assert!(rows[0].len() <= 2, "{} segments", rows[0].len());
        let cols: usize = rows[0].iter().map(|(t, _)| t.chars().count()).sum();
        assert_eq!(cols, W);
        // The cursor cell keeps its own style.
        let rows = pick_rows(&picker(&["abc"]), W, 1);
        let texts: Vec<&str> = rows[0].iter().map(|(t, _)| t.as_str()).collect();
        assert_eq!(texts.concat(), "▌abc");
    }

    #[test]
    fn keys_mark_characters_and_enter_takes_them() {
        let mut app = picker(&["say hello world", "last line"]);
        // The cursor starts on the last line; k goes up, w to the next word.
        for c in ['k', 'w', 'v', 'e'] {
            app.on_key(key(KeyCode::Char(c)));
        }
        for _ in 0..4 {
            app.on_key(key(KeyCode::Char('l')));
        }
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Comment));
        assert_eq!(app.quote, ["hello"]);
        // Esc in the comment goes back to the picker.
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Pick));
        app.on_key(key(KeyCode::Char('$')));
        assert_eq!(app.cursor.col, "say hello world".len() - 1);
        assert!(matches!(app.on_key(key(KeyCode::Char('q'))), Step::Cancel));
    }

    #[test]
    fn a_mouse_drag_selects_and_opens_the_comment() {
        let mut app = picker(&["alpha beta", "gamma"]);
        let left = MouseButton::Left;
        // Row 1 is the first text row; column 1 is after the cursor-line marker.
        app.on_mouse(mouse(MouseEventKind::Down(left), 1 + 6, 1));
        app.on_mouse(mouse(MouseEventKind::Drag(left), 1 + 2, 2));
        app.on_mouse(mouse(MouseEventKind::Up(left), 1 + 2, 2));
        assert!(matches!(app.mode, Mode::Comment));
        assert_eq!(app.quote, ["beta", "gam"]);
    }

    #[test]
    fn after_a_send_the_picker_is_back_for_the_next_comment() {
        let mut app = picker(&["first answer", "second answer"]);
        app.top = 1;
        app.on_key(key(KeyCode::Char('v')));
        app.on_key(key(KeyCode::Char('l')));
        app.on_key(key(KeyCode::Enter));
        for c in "why".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        assert!(matches!(app.on_key(key(KeyCode::Enter)), Step::Send));
        assert!(!app.separate(), "the first comment needs no blank line");
        app.sent("claude");
        assert!(matches!(app.mode, Mode::Pick));
        assert!(app.anchor.is_none() && app.quote.is_empty() && app.comment.text().is_empty());
        assert_eq!((app.top, app.cursor.line), (1, 1), "the view stays where it was");
        assert!(app.separate(), "the next comment starts after a blank line");
        assert_eq!(app.footer(), " 1 comment in claude input, not sent · esc close ");
        app.sent("claude");
        assert_eq!(app.footer(), " 2 comments in claude input, not sent · esc close ");
        // Esc clears a mark first, then closes.
        app.on_key(key(KeyCode::Char('v')));
        assert!(matches!(app.on_key(key(KeyCode::Esc)), Step::Stay));
        assert!(matches!(app.on_key(key(KeyCode::Esc)), Step::Cancel));
    }

    #[test]
    fn a_failed_send_keeps_the_comment_and_shows_the_error() {
        let mut app = picker(&["answer"]);
        app.on_key(key(KeyCode::Enter));
        for c in "keep me".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.failed("w:p1 is not an agent pane".into());
        assert!(matches!(app.mode, Mode::Comment));
        assert_eq!(app.comment.text(), "keep me");
        assert_eq!(app.quote, ["answer"]);
        assert!(app.footer().contains("w:p1 is not an agent pane"));
        // The next key clears the error.
        app.on_key(key(KeyCode::Char('!')));
        assert!(!app.footer().contains("not an agent"));
    }

    #[test]
    fn longer_output_read_later_keeps_the_cursor_and_mark_on_their_text() {
        let mut app = picker(&["screen one", "screen two"]);
        app.on_key(key(KeyCode::Char('v')));
        app.on_key(key(KeyCode::Char('k')));
        app.set_lines(["old", "older", "screen one", "screen two"].map(String::from).to_vec());
        assert_eq!(app.cursor.line, 2);
        assert_eq!(app.anchor.map(|a| a.line), Some(3));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.quote, ["screen one", "s"]);
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('g')));
        assert_eq!(app.cursor.line, 0, "the older lines are there to select");
    }

    #[test]
    fn a_herdr_selection_has_priority_and_esc_closes() {
        let mut app = App::new("w:p1".into(), vec!["output".into()], "  one\n    two\n");
        assert!(matches!(app.mode, Mode::Comment));
        assert_eq!(app.quote, ["one", "  two"]);
        assert!(matches!(app.on_key(key(KeyCode::Esc)), Step::Cancel));
    }
}
