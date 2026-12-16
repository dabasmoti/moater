//! A small multi-line text editor for the comment: a char buffer and a cursor, its keys,
//! and its layout in a box. moater-quote and moater share this file.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use unicode_width::UnicodeWidthChar;

/// What a key did to the comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditKey {
    Edited,
    /// Enter: send the comment.
    Submit,
    /// Esc: close the comment box.
    Cancel,
}

#[derive(Debug, Default)]
pub struct Editor {
    text: Vec<char>,
    /// Char index the next typed char goes to; `0..=text.len()`.
    cur: usize,
}

/// The kind of a piece of a comment box row, for the caller to colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Border,
    Text,
    /// The one cell under the cursor.
    Cursor,
    Hint,
}

pub type BoxRow = Vec<(String, Part)>;

/// Cells on each side of the text inside the box: the border and a space.
const BOX_SIDE: usize = 2;

/// The longest prefix of `s` that fits in `cells`, and its width.
fn fit(s: &str, cells: usize) -> (String, usize) {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > cells {
            break;
        }
        out.push(c);
        used += w;
    }
    (out, used)
}

/// `[border, text..., border]` with `text` padded to `inner` cells.
fn boxed(mut pieces: BoxRow, used: usize, inner: usize) -> BoxRow {
    pieces.insert(0, ("│ ".into(), Part::Border));
    pieces.push((" ".repeat(inner.saturating_sub(used)), Part::Text));
    pieces.push((" │".into(), Part::Border));
    pieces
}

impl Editor {
    /// The comment drawn as a small box `width` cells wide: a border, at most `max_rows`
    /// text rows scrolled to the cursor, a `hint` row, a border.
    pub fn box_rows(&self, width: usize, max_rows: usize, hint: &str) -> Vec<BoxRow> {
        let width = width.max(2 * BOX_SIDE + 1);
        let inner = width - 2 * BOX_SIDE;
        let line = "─".repeat(width - 2);
        let mut out = vec![vec![(format!("╭{line}╮"), Part::Border)]];
        let (rows, crow, ccol) = self.layout(inner);
        let first = (crow + 1).saturating_sub(max_rows.max(1));
        for (r, text) in rows.iter().enumerate().skip(first).take(max_rows.max(1)) {
            if r != crow {
                let (t, used) = fit(text, inner);
                out.push(boxed(vec![(t, Part::Text)], used, inner));
                continue;
            }
            let (before, bw) = fit(text, ccol);
            let rest: String = text.chars().skip(before.chars().count()).collect();
            let mut rest_chars = rest.chars();
            let under = rest_chars.next().map_or(" ".to_string(), |c| c.to_string());
            let uw = under.chars().next().and_then(|c| c.width()).unwrap_or(1).max(1);
            let (after, aw) = fit(rest_chars.as_str(), inner.saturating_sub(bw + uw));
            let pieces = vec![(before, Part::Text), (under, Part::Cursor), (after, Part::Text)];
            out.push(boxed(pieces, bw + uw + aw, inner));
        }
        let (h, used) = fit(hint, inner);
        out.push(boxed(vec![(h, Part::Hint)], used, inner));
        out.push(vec![(format!("╰{line}╯"), Part::Border)]);
        out
    }

    /// Apply key `k`. Enter submits; alt-Enter, shift-Enter and ctrl-j add a new line.
    pub fn on_key(&mut self, k: KeyEvent) -> EditKey {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Esc => return EditKey::Cancel,
            KeyCode::Enter if alt || k.modifiers.contains(KeyModifiers::SHIFT) => self.insert("\n"),
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Enter => return EditKey::Submit,
            KeyCode::Backspace if alt || ctrl => self.delete_word(),
            KeyCode::Char('w') if ctrl => self.delete_word(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Left if alt || ctrl => self.word_left(),
            KeyCode::Right if alt || ctrl => self.word_right(),
            KeyCode::Char('b') if alt => self.word_left(),
            KeyCode::Char('f') if alt => self.word_right(),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Up => self.vertical(false),
            KeyCode::Down => self.vertical(true),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            KeyCode::Char('a') if ctrl => self.home(),
            KeyCode::Char('e') if ctrl => self.end(),
            KeyCode::Char('u') if ctrl => self.delete_to_line_start(),
            KeyCode::Char(c) if !ctrl => self.insert(&c.to_string()),
            _ => {}
        }
        EditKey::Edited
    }

    /// The text wrapped into rows of at most `width` cells, and the cursor's row and cell.
    /// A cursor at the end of a full row goes to the start of the next one.
    pub fn layout(&self, width: usize) -> (Vec<String>, usize, usize) {
        let width = width.max(1);
        let mut rows = vec![String::new()];
        let mut col = 0;
        let mut cursor = (0, 0);
        for i in 0..=self.text.len() {
            if i == self.cur {
                if col >= width {
                    rows.push(String::new());
                    col = 0;
                }
                cursor = (rows.len() - 1, col);
            }
            let Some(&c) = self.text.get(i) else { break };
            if c == '\n' {
                rows.push(String::new());
                col = 0;
                continue;
            }
            let w = c.width().unwrap_or(0);
            if col + w > width {
                rows.push(String::new());
                col = 0;
            }
            rows.last_mut().expect("rows starts non-empty").push(c);
            col += w;
        }
        (rows, cursor.0, cursor.1)
    }

    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    #[cfg(test)]
    pub fn cursor(&self) -> usize {
        self.cur
    }

    pub fn insert(&mut self, s: &str) {
        for c in s.chars() {
            self.text.insert(self.cur, c);
            self.cur += 1;
        }
    }

    pub fn backspace(&mut self) {
        if self.cur > 0 {
            self.cur -= 1;
            self.text.remove(self.cur);
        }
    }

    pub fn delete(&mut self) {
        if self.cur < self.text.len() {
            self.text.remove(self.cur);
        }
    }

    pub fn left(&mut self) {
        self.cur = self.cur.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cur = (self.cur + 1).min(self.text.len());
    }

    /// Start of the word before the cursor.
    fn word_start(&self) -> usize {
        let mut i = self.cur;
        while i > 0 && self.text[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.text[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    pub fn word_left(&mut self) {
        self.cur = self.word_start();
    }

    pub fn word_right(&mut self) {
        let n = self.text.len();
        while self.cur < n && self.text[self.cur].is_whitespace() {
            self.cur += 1;
        }
        while self.cur < n && !self.text[self.cur].is_whitespace() {
            self.cur += 1;
        }
    }

    pub fn delete_word(&mut self) {
        let start = self.word_start();
        self.text.drain(start..self.cur);
        self.cur = start;
    }

    fn line_start(&self, at: usize) -> usize {
        self.text[..at]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self, at: usize) -> usize {
        self.text[at..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.text.len(), |i| at + i)
    }

    pub fn home(&mut self) {
        self.cur = self.line_start(self.cur);
    }

    pub fn end(&mut self) {
        self.cur = self.line_end(self.cur);
    }

    /// Delete from the line start to the cursor.
    pub fn delete_to_line_start(&mut self) {
        let start = self.line_start(self.cur);
        self.text.drain(start..self.cur);
        self.cur = start;
    }

    /// Move to the same column on the line above or below; stay when there is none.
    pub fn vertical(&mut self, down: bool) {
        let start = self.line_start(self.cur);
        let col = self.cur - start;
        let target = if down {
            let end = self.line_end(self.cur);
            if end == self.text.len() {
                return;
            }
            end + 1
        } else {
            if start == 0 {
                return;
            }
            self.line_start(start - 1)
        };
        self.cur = (target + col).min(self.line_end(target));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_wraps_and_places_the_cursor() {
        let mut e = Editor::default();
        e.insert("ab\ncdef");
        assert_eq!(e.layout(3), (vec!["ab".into(), "cde".into(), "f".into()], 2, 1));
        let mut e = Editor::default();
        e.insert("abc");
        assert_eq!(e.layout(3), (vec!["abc".into(), String::new()], 1, 0));
        e.home();
        assert_eq!(e.layout(3).1, 0);
    }

    #[test]
    fn box_rows_frame_text_cursor_and_hint() {
        let mut e = Editor::default();
        e.insert("hi");
        let rows = e.box_rows(12, 3, "enter send this");
        let text = |r: &BoxRow| r.iter().map(|(t, _)| t.as_str()).collect::<String>();
        let shown: Vec<String> = rows.iter().map(text).collect();
        assert_eq!(shown, ["╭──────────╮", "│ hi       │", "│ enter se │", "╰──────────╯"]);
        assert!(rows[1].contains(&(" ".to_string(), Part::Cursor)));
        // Only the rows near the cursor show when the text is longer than `max_rows`.
        e.insert("\n2\n3\n4");
        let shown: Vec<String> = e.box_rows(12, 2, "").iter().map(text).collect();
        assert_eq!(shown[1..3], ["│ 3        │", "│ 4        │"]);
    }

    #[test]
    fn keys_submit_cancel_and_new_line() {
        let key = |c, m| KeyEvent::new(c, m);
        let mut e = Editor::default();
        assert_eq!(e.on_key(key(KeyCode::Char('h'), KeyModifiers::NONE)), EditKey::Edited);
        assert_eq!(e.on_key(key(KeyCode::Enter, KeyModifiers::ALT)), EditKey::Edited);
        assert_eq!(e.on_key(key(KeyCode::Char('j'), KeyModifiers::CONTROL)), EditKey::Edited);
        assert_eq!(e.text(), "h\n\n");
        assert_eq!(e.on_key(key(KeyCode::Enter, KeyModifiers::NONE)), EditKey::Submit);
        assert_eq!(e.on_key(key(KeyCode::Esc, KeyModifiers::NONE)), EditKey::Cancel);
    }

    fn ed(s: &str, cur: usize) -> Editor {
        Editor {
            text: s.chars().collect(),
            cur,
        }
    }

    #[test]
    fn insert_and_delete_at_cursor() {
        let mut e = ed("ac", 1);
        e.insert("b");
        assert_eq!((e.text(), e.cursor()), ("abc".into(), 2));
        e.backspace();
        e.delete();
        assert_eq!((e.text(), e.cursor()), ("a".into(), 1));
    }

    #[test]
    fn word_moves_and_delete_word() {
        let mut e = ed("one two  three", 14);
        e.word_left();
        assert_eq!(e.cursor(), 9);
        e.word_left();
        assert_eq!(e.cursor(), 4);
        e.word_right();
        assert_eq!(e.cursor(), 7);
        e.delete_word();
        assert_eq!((e.text(), e.cursor()), ("one   three".into(), 4));
    }

    #[test]
    fn lines_home_end_and_vertical() {
        let mut e = ed("ab\nlonger\nc", 5);
        e.vertical(false);
        assert_eq!(e.cursor(), 2);
        e.vertical(true);
        e.vertical(true);
        assert_eq!(e.cursor(), 11);
        e.vertical(true);
        assert_eq!(e.cursor(), 11);
        e.home();
        assert_eq!(e.cursor(), 10);
        e.vertical(false);
        e.end();
        assert_eq!(e.cursor(), 9);
        e.delete_to_line_start();
        assert_eq!(e.text(), "ab\n\nc");
    }
}
