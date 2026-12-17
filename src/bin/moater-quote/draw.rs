//! Drawing: each popup is a bordered box on a plain background. The screen is built as a
//! grid of cells first, so a popup can sit on top of another one (the comment box over the
//! viewer), then written in one synchronized update.

use std::io::{self, Write};

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use unicode_width::UnicodeWidthChar;

use crate::editor::Part;
use crate::highlight::Tok;
use crate::viewer::Viewer;
use crate::App;

const SEL_BG: Color = Color::Rgb {
    r: 0x2b,
    g: 0x4b,
    b: 0x75,
};
/// Background of the viewer's cursor line, fainter than a marked line.
const CURSOR_BG: Color = Color::Rgb {
    r: 0x26,
    g: 0x2c,
    b: 0x38,
};
const ACCENT: Color = Color::Cyan;
/// Background of the comment box, a little lighter than the popup.
const BOX_BG: Color = Color::Rgb {
    r: 40,
    g: 46,
    b: 58,
};
const DIM: Color = Color::DarkGrey;

/// Cells between the screen edge and a big popup (the lists and the viewer).
const BIG_MARGIN_X: usize = 2;
const BIG_MARGIN_Y: usize = 1;
/// Cells between a popup border and its content: the border and a space.
const PAD_X: usize = 2;
/// Widest comment popup; a wider box is hard to read.
const COMMENT_BOX_W: usize = 100;
/// Quote lines the comment popup shows before the "+N more lines" note.
const QUOTE_PREVIEW_ROWS: usize = 6;
/// Text rows the comment box shows before it scrolls.
const COMMENT_ROWS: usize = 4;
/// The comment box hint; Esc goes back to the viewer.
const COMMENT_HINT: &str = "enter: put in agent input (not sent) · alt-enter: new line · esc: back";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct St {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    reverse: bool,
}

fn fg(c: Color) -> St {
    St {
        fg: Some(c),
        ..St::default()
    }
}

fn on(bg: Option<Color>, st: St) -> St {
    St {
        bg: bg.or(st.bg),
        ..st
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    /// The content area inside the border and padding.
    fn inner(self) -> Rect {
        Rect {
            x: self.x + PAD_X,
            y: self.y + 1,
            w: self.w.saturating_sub(2 * PAD_X),
            h: self.h.saturating_sub(2),
        }
    }
}

fn big_rect(w: usize, h: usize) -> Rect {
    Rect {
        x: BIG_MARGIN_X.min(w / 2),
        y: BIG_MARGIN_Y.min(h / 2),
        w: w.saturating_sub(2 * BIG_MARGIN_X).max(1),
        h: h.saturating_sub(2 * BIG_MARGIN_Y).max(1),
    }
}

/// A `bw` by `bh` box in the middle of a `w` by `h` screen, cut to fit.
#[cfg(test)]
fn centered(w: usize, h: usize, bw: usize, bh: usize) -> Rect {
    let (bw, bh) = (bw.min(w), bh.min(h));
    Rect {
        x: (w - bw) / 2,
        y: (h - bh) / 2,
        w: bw,
        h: bh,
    }
}

/// The rows of the files list on a `w` by `h` screen.
pub fn list_area(w: usize, h: usize) -> Rect {
    let r = big_rect(w, h).inner();
    Rect { h: r.h.max(1), ..r }
}

/// The text area of the viewer, line numbers included.
pub fn viewer_area(w: usize, h: usize) -> Rect {
    let r = big_rect(w, h).inner();
    Rect { h: r.h.max(1), ..r }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cell {
    ch: char,
    st: St,
    /// The right half of a wide char; nothing is printed for it.
    tail: bool,
}

const BLANK: Cell = Cell {
    ch: ' ',
    st: St {
        fg: None,
        bg: None,
        bold: false,
        reverse: false,
    },
    tail: false,
};

/// Columns `ch` takes on screen; a control char is never printed.
fn char_cols(ch: char) -> usize {
    if ch.is_control() { 0 } else { ch.width().unwrap_or(0) }
}

struct Grid {
    w: usize,
    h: usize,
    cells: Vec<Cell>,
}

impl Grid {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            cells: vec![BLANK; w * h],
        }
    }

    /// Set one cell. A wide char cut in half by this write loses its other half, so no
    /// half char is ever printed.
    fn set(&mut self, x: usize, y: usize, cell: Cell) {
        let i = y * self.w + x;
        if !cell.tail && self.cells[i].tail && x > 0 {
            self.cells[i - 1].ch = ' ';
        }
        if x + 1 < self.w && self.cells[i + 1].tail {
            self.cells[i + 1] = Cell {
                tail: false,
                ch: ' ',
                ..self.cells[i + 1]
            };
        }
        self.cells[i] = cell;
    }

    /// Write `text` from column `x`, not past column `end`; return the column after it.
    fn put(&mut self, x: usize, y: usize, text: &str, st: St, end: usize) -> usize {
        let mut x = x;
        for ch in text.chars() {
            match self.put_char(x, y, ch, st, end) {
                Some(next) => x = next,
                None => break,
            }
        }
        x
    }

    /// Write one char at column `x`: the column after it, or `None` when it does not fit
    /// before `end` (or `y` is off the grid). A zero-width or control char takes no cell.
    fn put_char(&mut self, x: usize, y: usize, ch: char, st: St, end: usize) -> Option<usize> {
        let end = end.min(self.w);
        if y >= self.h {
            return None;
        }
        let cw = char_cols(ch);
        if cw == 0 {
            return Some(x);
        }
        if x + cw > end {
            return None;
        }
        {
            self.set(
                x,
                y,
                Cell {
                    ch,
                    st,
                    tail: false,
                },
            );
            if cw == 2 {
                self.set(
                    x + 1,
                    y,
                    Cell {
                        ch: ' ',
                        st,
                        tail: true,
                    },
                );
            }
        }
        Some(x + cw)
    }

    fn fill(&mut self, x: usize, y: usize, end: usize, st: St) {
        let end = end.min(self.w);
        if y < self.h && x < end {
            self.put(x, y, &" ".repeat(end - x), st, end);
        }
    }

    fn write(&self, out: &mut impl Write) -> io::Result<()> {
        for y in 0..self.h {
            queue!(
                out,
                MoveTo(0, y as u16),
                SetAttribute(Attribute::Reset),
                ResetColor
            )?;
            let mut cur = St::default();
            for cell in &self.cells[y * self.w..(y + 1) * self.w] {
                if cell.tail {
                    continue;
                }
                if cell.st != cur {
                    cur = cell.st;
                    queue!(out, SetAttribute(Attribute::Reset), ResetColor)?;
                    if let Some(c) = cur.fg {
                        queue!(out, SetForegroundColor(c))?;
                    }
                    if let Some(c) = cur.bg {
                        queue!(out, SetBackgroundColor(c))?;
                    }
                    if cur.bold {
                        queue!(out, SetAttribute(Attribute::Bold))?;
                    }
                    if cur.reverse {
                        queue!(out, SetAttribute(Attribute::Reverse))?;
                    }
                }
                queue!(out, Print(cell.ch))?;
            }
        }
        queue!(out, SetAttribute(Attribute::Reset), ResetColor)
    }
}

/// Clear `r` and draw its rounded border with `title` in the top edge and `footer` in the
/// bottom edge.
fn frame(g: &mut Grid, r: Rect, title: &str, footer: &str) {
    if r.w < 2 || r.h < 2 {
        return;
    }
    let end = r.x + r.w;
    for y in r.y..r.y + r.h {
        g.fill(r.x, y, end, St::default());
    }
    let border = fg(ACCENT);
    let edge = |g: &mut Grid, y: usize, left: &str, right: &str, label: &str, st: St| {
        let x = g.put(r.x, y, left, border, end);
        let x = if label.is_empty() {
            x
        } else {
            g.put(x, y, &format!(" {label} "), st, end - 1)
        };
        g.put(
            x,
            y,
            &"─".repeat(end.saturating_sub(x + 1)),
            border,
            end - 1,
        );
        g.put(end - 1, y, right, border, end);
    };
    edge(
        g,
        r.y,
        "╭─",
        "╮",
        title,
        St {
            bold: true,
            ..fg(ACCENT)
        },
    );
    edge(g, r.y + r.h - 1, "╰─", "╯", footer, fg(DIM));
    for y in r.y + 1..r.y + r.h - 1 {
        g.put(r.x, y, "│", border, end);
        g.put(end - 1, y, "│", border, end);
    }
}

pub fn draw(out: &mut impl Write, app: &App) -> io::Result<()> {
    let (w, h) = app.size;
    let mut g = Grid::new(w, h);
    paint(&mut g, app);
    queue!(out, BeginSynchronizedUpdate)?;
    g.write(out)?;
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

/// Fill the grid with the popups, back to front.
fn paint(g: &mut Grid, app: &App) {
    match &app.viewer {
        Some(v) => viewer(g, v),
        None => list(g, app),
    }
    if let (Some(c), Some(v)) = (&app.comment, &app.viewer) {
        let a = viewer_area(g.w, g.h);
        let (lo, hi) = v.range();
        let on_screen = |i: usize| a.y + i.saturating_sub(v.top).min(a.h.saturating_sub(1));
        comment(g, &app.target, c, on_screen(lo), on_screen(hi));
    }
}

fn list(g: &mut Grid, app: &App) {
    let a = list_area(g.w, g.h);
    let end = a.x + a.w;
    let title = format!("files in the output of {} ({})", app.target, app.items.len());
    frame(
        g,
        big_rect(g.w, g.h),
        &title,
        "enter or click: view  j k move  esc close",
    );
    if app.items.is_empty() {
        g.put(a.x, a.y, "no existing file paths in the agent output", fg(DIM), end);
        return;
    }
    let pick = app.pick;
    for (row, f) in app.items.iter().enumerate().skip(pick.top).take(a.h) {
        let y = a.y + row - pick.top;
        let selected = row == pick.sel;
        let bg = selected.then_some(SEL_BG);
        g.fill(a.x, y, end, on(bg, St::default()));
        let x = g.put(
            a.x,
            y,
            if selected { "▌" } else { " " },
            on(bg, fg(ACCENT)),
            end,
        );
        let x = g.put(x, y, &f.shown, on(bg, St::default()), end);
        if let Some(n) = f.line {
            g.put(x, y, &format!(":{n}"), on(bg, fg(DIM)), end);
        }
    }
}

fn tok_style(t: Tok) -> St {
    match t {
        Tok::Plain => St::default(),
        Tok::Comment => fg(DIM),
        Tok::Str => fg(Color::Green),
        Tok::Number => fg(Color::Yellow),
        Tok::Keyword => fg(Color::Magenta),
        Tok::Type => fg(Color::Cyan),
        Tok::Key => fg(Color::Blue),
    }
}

fn viewer(g: &mut Grid, v: &Viewer) {
    let mut title = v.shown.clone();
    if let Some(n) = &v.note {
        title += &format!(" ({n})");
    }
    if v.mark.is_some() {
        let (lo, hi) = v.range();
        title += &format!("  marked {}-{}", lo + 1, hi + 1);
    }
    let footer = if v.mark.is_some() {
        "j k extend  c comment  esc unmark  q close"
    } else {
        "j k ^d ^u g G move  h l scroll  v or drag mark  c comment  esc back  q close"
    };
    frame(g, big_rect(g.w, g.h), &title, footer);
    let a = viewer_area(g.w, g.h);
    let end = a.x + a.w;
    let gutter = v.gutter();
    let marked = v.mark.map(|_| v.range());
    for (i, pieces) in v.colored.iter().enumerate().skip(v.top).take(a.h) {
        let y = a.y + i - v.top;
        let bg = if marked.is_some_and(|(lo, hi)| lo <= i && i <= hi) {
            Some(SEL_BG)
        } else if i == v.cursor {
            Some(CURSOR_BG)
        } else {
            None
        };
        g.fill(a.x, y, end, on(bg, St::default()));
        let num_st = if i == v.cursor { fg(ACCENT) } else { fg(DIM) };
        let num = format!("{:>width$} ", i + 1, width = gutter - 1);
        let mut x = g.put(a.x, y, &num, on(bg, num_st), end);
        // Skip the first `left` columns of the line for the horizontal scroll, and stop at
        // the right edge: a long line costs only the columns on screen.
        let mut col = 0;
        'line: for (text, tok) in pieces {
            let st = on(bg, tok_style(*tok));
            for ch in text.chars() {
                if col >= v.left {
                    match g.put_char(x, y, ch, st, end) {
                        Some(next) => x = next,
                        None => break 'line,
                    }
                }
                col += ch.width().unwrap_or(0);
            }
        }
    }
}

/// The comment box under the quoted lines, which are on screen rows `lo` to `hi`, or
/// above them when there is no room below.
fn comment(g: &mut Grid, target: &str, c: &crate::Comment, lo: usize, hi: usize) {
    let bw = COMMENT_BOX_W
        .min(g.w.saturating_sub(2 * BIG_MARGIN_X))
        .max(2 * PAD_X + 1);
    let inner = bw - 2 * PAD_X;
    let boxed = c.editor.box_rows(inner, COMMENT_ROWS, COMMENT_HINT);
    let shown = c.quote.len().min(QUOTE_PREVIEW_ROWS);
    let more = c.quote.len() - shown;
    let quote_rows = shown + usize::from(more > 0);
    // Border, quote, a blank row, the comment box, border.
    let bh = 2 + quote_rows + 1 + boxed.len();
    let (bw, bh) = (bw.min(g.w), bh.min(g.h));
    let y = if hi + 1 + bh <= g.h {
        hi + 1
    } else if lo >= bh {
        lo - bh
    } else {
        g.h - bh
    };
    let r = Rect {
        x: (g.w - bw) / 2,
        y,
        w: bw,
        h: bh,
    };
    let title = match &c.header {
        Some(h) => format!("quote {h} to {target}"),
        None => format!("quote to {target}"),
    };
    frame(g, r, &title, "");
    let a = r.inner();
    let end = a.x + a.w;
    let mut y = a.y;
    for line in &c.quote[..shown] {
        let x = g.put(a.x, y, "│ ", fg(DIM), end);
        g.put(x, y, line, fg(DIM), end);
        y += 1;
    }
    if more > 0 {
        let s = if more == 1 { "" } else { "s" };
        g.put(a.x, y, &format!("+{more} more line{s}"), fg(DIM), end);
        y += 1;
    }
    y += 1;
    let box_st = |st: St| St {
        bg: Some(BOX_BG),
        ..st
    };
    for row in boxed {
        if y >= a.y + a.h {
            break;
        }
        let mut x = a.x;
        for (text, part) in row {
            let st = match part {
                Part::Border => box_st(fg(ACCENT)),
                Part::Text => box_st(St::default()),
                Part::Cursor => St {
                    reverse: true,
                    ..box_st(St::default())
                },
                Part::Hint => box_st(fg(DIM)),
            };
            x = g.put(x, y, &text, st, end);
        }
        y += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(g: &Grid, y: usize) -> String {
        g.cells[y * g.w..(y + 1) * g.w]
            .iter()
            .filter(|c| !c.tail)
            .map(|c| c.ch)
            .collect()
    }

    #[test]
    fn a_frame_is_a_centered_box_with_its_title() {
        let mut g = Grid::new(20, 7);
        let r = centered(20, 7, 12, 3);
        assert_eq!(
            r,
            Rect {
                x: 4,
                y: 2,
                w: 12,
                h: 3
            }
        );
        frame(&mut g, r, "hi", "");
        assert_eq!(row(&g, 2), "    ╭─ hi ─────╮    ");
        assert_eq!(row(&g, 3), "    │          │    ");
        assert_eq!(row(&g, 4), "    ╰──────────╯    ");
    }

    #[test]
    fn a_char_that_does_not_fit_is_refused() {
        let mut g = Grid::new(4, 1);
        assert_eq!(g.put_char(0, 0, 'a', St::default(), 4), Some(1));
        assert_eq!(g.put_char(3, 0, '日', St::default(), 4), None);
        assert_eq!(g.put_char(2, 0, '日', St::default(), 4), Some(4));
        // A zero-width char takes no cell.
        assert_eq!(g.put_char(1, 0, '\u{7}', St::default(), 4), Some(1));
        assert_eq!(row(&g, 0), "a 日");
    }

    #[test]
    fn the_viewer_scrolled_sideways_shows_the_columns_from_left() {
        let mut g = Grid::new(30, 10);
        let line = format!("ab日cd{}", "z".repeat(100_000));
        let mut v = crate::viewer::Viewer::new("f".into(), vec![line], crate::highlight::Lang::Plain);
        let a = viewer_area(30, 10);
        v.set_size(a.h, a.w - v.gutter());
        // Column 3 is the right half of 日: the wide char is not shown, as before.
        v.left = 3;
        viewer(&mut g, &v);
        let text = row(&g, a.y);
        let shown = text[..].trim_start_matches(|c: char| c != '1');
        assert!(shown.starts_with("1 cdzzz"), "{text:?}");
    }

    #[test]
    fn writing_over_half_a_wide_char_blanks_the_other_half() {
        let mut g = Grid::new(4, 1);
        g.put(0, 0, "日本", St::default(), 4);
        g.put(1, 0, "x", St::default(), 4);
        assert_eq!(row(&g, 0), " x本");
    }

    #[test]
    fn the_comment_box_opens_under_the_marked_lines() {
        let lines: Vec<String> = (1..=100).map(|i| format!("out {i}")).collect();
        let mut app = crate::App::new("w:p1".into(), Vec::new());
        app.size = (80, 40);
        let mut v = crate::viewer::Viewer::new("src/a.rs".into(), lines, crate::highlight::Lang::Plain);
        let a = viewer_area(80, 40);
        v.set_size(a.h, a.w - v.gutter());
        v.mark = Some(3);
        v.cursor = 5;
        app.viewer = Some(v);
        app.open_comment();
        let mut g = Grid::new(80, 40);
        paint(&mut g, &app);
        let text: Vec<String> = (0..g.h).map(|y| row(&g, y)).collect();
        let last_marked = a.y + 5;
        assert!(text[last_marked].contains("out 6"), "{}", text[last_marked]);
        let top = text.iter().position(|l| l.contains("quote src/a.rs:4-6 to w:p1")).unwrap();
        assert_eq!(top, last_marked + 1);
    }

    #[test]
    fn the_comment_popup_shows_the_first_quote_lines_and_how_many_more() {
        let quote: Vec<String> = (1..=10).map(|i| format!("q{i}")).collect();
        let c = crate::Comment {
            header: Some("src/a.rs:1-10".into()),
            quote,
            editor: crate::Editor::default(),
        };
        let mut g = Grid::new(60, 30);
        comment(&mut g, "w:p1", &c, 0, 0);
        let text: Vec<String> = (0..g.h).map(|y| row(&g, y)).collect();
        assert!(
            text.iter()
                .any(|l| l.contains("quote src/a.rs:1-10 to w:p1"))
        );
        assert!(text.iter().any(|l| l.contains("│ q6")));
        assert!(!text.iter().any(|l| l.contains("│ q7")));
        assert!(text.iter().any(|l| l.contains("+4 more lines")));
    }
}
