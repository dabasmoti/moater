//! The text part of moater-quote: the quoted lines, the selection and the message it builds.
//! Nothing here does I/O, so all of it is tested.

use unicode_width::UnicodeWidthChar;

/// Bracketed-paste markers. Inside them the receiving app takes newlines as text, so the
/// message lands in the agent's input box and is not submitted line by line.
pub const PASTE_START: &str = "\x1b[200~";
pub const PASTE_END: &str = "\x1b[201~";

/// Text that is safe to type into another pane: newlines kept, tabs expanded, every other
/// control character (ESC above all) removed. Without this, quoted text that holds
/// `ESC[201~` could end the paste early and send the rest as live keys.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The pane text as lines, without trailing spaces and without the blank lines at the end.
pub fn lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = sanitize(text)
        .lines()
        .map(|l| l.trim_end().to_string())
        .collect();
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines
}

/// A place in the pane text: line index and char index in that line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Pos {
    pub line: usize,
    pub col: usize,
}

/// `(a, b)` in text order.
pub fn ordered(a: Pos, b: Pos) -> (Pos, Pos) {
    if a <= b { (a, b) } else { (b, a) }
}

/// The text from `a` to `b` (any order, both chars included). The first line is cut at its
/// start char; the other lines lose the indent they share; blank lines at both ends go.
pub fn extract(lines: &[String], a: Pos, b: Pos) -> Vec<String> {
    let (lo, hi) = ordered(a, b);
    let mut picked: Vec<String> = Vec::new();
    let picked_lines = lines
        .iter()
        .enumerate()
        .skip(lo.line)
        .take(hi.line + 1 - lo.line);
    for (i, text) in picked_lines {
        let chars: Vec<char> = text.chars().collect();
        let start = if i == lo.line {
            lo.col.min(chars.len())
        } else {
            0
        };
        let end = if i == hi.line {
            (hi.col + 1).min(chars.len())
        } else {
            chars.len()
        };
        picked.push(chars[start..end.max(start)].iter().collect());
    }
    let Some((first, rest)) = picked.split_first() else {
        return Vec::new();
    };
    let mut out = vec![first.trim().to_string()];
    out.extend(dedent_keep(rest));
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    let lead = out.iter().position(|l| !l.is_empty()).unwrap_or(out.len());
    out.drain(..lead);
    out
}

/// The char index under display column `x` of `line` (the last char when `x` is past it).
pub fn char_at_col(line: &str, x: usize) -> usize {
    let mut used = 0;
    for (i, c) in line.chars().enumerate() {
        used += c.width().unwrap_or(0);
        if used > x {
            return i;
        }
    }
    line.chars().count().saturating_sub(1)
}

/// Remove the indent that all non-blank lines share; keep blank lines.
pub fn dedent_keep(lines: &[String]) -> Vec<String> {
    let indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|l| l.get(indent..).unwrap_or("").trim_end().to_string())
        .collect()
}

/// Remove the indent that all non-blank lines share, and the blank lines at both ends.
pub fn dedent(lines: &[String]) -> Vec<String> {
    let indent = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out: Vec<String> = lines
        .iter()
        .map(|l| l.get(indent..).unwrap_or("").trim_end().to_string())
        .collect();
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    let first = out.iter().position(|l| !l.is_empty()).unwrap_or(out.len());
    out.drain(..first);
    out
}

/// The message for the agent: the header line (where the quote is from, e.g.
/// `src/app.rs:31-33`) when given, the quote as markdown `> ` lines, a blank line, the
/// comment.
pub fn message(header: Option<&str>, quote: &[String], comment: &str) -> String {
    let mut msg = header.map_or(String::new(), |h| format!("{h}\n"));
    msg += &quote
        .iter()
        .map(|l| {
            if l.is_empty() {
                ">".to_string()
            } else {
                format!("> {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let comment = comment.trim();
    if !comment.is_empty() {
        msg.push_str("\n\n");
        msg.push_str(comment);
    }
    msg
}

/// `message` as a list of inputs for Claude Code: each line as its own small paste, with a
/// raw newline between the lines. Claude Code collapses a large paste into a
/// `[Pasted text]` block, and on submit it sends that block apart from the typed text, so
/// the quote moves out of place. Small pastes stay inline. A raw newline is a new line in
/// Claude's input but Enter in a shell, so send these only to a Claude pane that is not
/// waiting for an answer.
pub fn line_inputs(header: Option<&str>, quote: &[String], comment: &str) -> Vec<String> {
    let msg = sanitize(&message(header, quote, comment));
    let mut out = vec!["\n".to_string()];
    for (i, line) in msg.split('\n').enumerate() {
        if i > 0 {
            out.push("\n".into());
        }
        if !line.is_empty() {
            out.push(format!("{PASTE_START}{line}{PASTE_END}"));
        }
    }
    out
}

/// `message` made safe and wrapped as one paste. It starts with a newline: the agent's input
/// can already hold text, and a `> ` quote is only a quote at the start of a line. On an
/// empty input the extra line is leading whitespace, which the agent trims on submit.
/// `separate` adds a second newline, a blank line after a comment already in the input.
pub fn paste(header: Option<&str>, quote: &[String], comment: &str, separate: bool) -> String {
    let gap = if separate { "\n\n" } else { "\n" };
    format!(
        "{PASTE_START}{gap}{}{PASTE_END}",
        sanitize(&message(header, quote, comment))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lines_drop_trailing_space_and_blank_tail() {
        assert_eq!(lines("a  \n  b\n\n  \n"), v(&["a", "  b"]));
    }

    #[test]
    fn extract_cuts_at_chars_in_any_order() {
        let all = v(&["say hello world", "    one", "      two", "", "x"]);
        let p = |line, col| Pos { line, col };
        assert_eq!(extract(&all, p(0, 4), p(0, 8)), v(&["hello"]));
        assert_eq!(
            extract(&all, p(2, 99), p(0, 10)),
            v(&["world", "one", "  two"])
        );
        assert_eq!(extract(&all, p(3, 0), p(3, 0)), Vec::<String>::new());
        assert_eq!(extract(&all, p(0, 0), p(4, 0)).last().unwrap(), "x");
    }

    #[test]
    fn char_at_col_counts_wide_chars() {
        assert_eq!(char_at_col("ab", 1), 1);
        assert_eq!(char_at_col("日本", 2), 1);
        assert_eq!(char_at_col("ab", 9), 1);
        assert_eq!(char_at_col("", 3), 0);
    }

    #[test]
    fn message_quotes_then_comment() {
        let q = v(&["first", "", "second"]);
        assert_eq!(message(None, &q, "  why?  "), "> first\n>\n> second\n\nwhy?");
        assert_eq!(message(Some("src/a.rs:3-5"), &q, "why?"), "src/a.rs:3-5\n> first\n>\n> second\n\nwhy?");
        assert_eq!(message(None, &q, " "), "> first\n>\n> second");
    }

    #[test]
    fn line_inputs_keep_order_and_paste_each_line() {
        let q = v(&["one \x1b[201~", "", "two"]);
        let parts = line_inputs(None, &q, "c1\nc2");
        let wrap = |s: &str| format!("{PASTE_START}{s}{PASTE_END}");
        let expected = vec![
            "\n".to_string(),
            wrap("> one [201~"),
            "\n".into(),
            wrap(">"),
            "\n".into(),
            wrap("> two"),
            "\n".into(),
            "\n".into(),
            wrap("c1"),
            "\n".into(),
            wrap("c2"),
        ];
        assert_eq!(parts, expected);
    }

    #[test]
    fn paste_cannot_be_ended_by_the_quoted_text() {
        let q = v(&["evil \x1b[201~\r rm -rf"]);
        let p = paste(None, &q, "ok\x07", false);
        assert!(p.starts_with(PASTE_START) && p.ends_with(PASTE_END));
        let inner = &p[PASTE_START.len()..p.len() - PASTE_END.len()];
        assert!(!inner.contains('\x1b') && !inner.contains('\r') && !inner.contains('\x07'));
        assert_eq!(inner, "\n> evil [201~ rm -rf\n\nok");
    }
}
