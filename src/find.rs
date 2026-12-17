//! Find in the shown file or diff (`ctrl+f`): every place a literal text occurs, in the
//! text as the screen shows it, and the step from one match to the next.

use unicode_width::UnicodeWidthChar;

use crate::grep;

/// One occurrence: the index of its line and its byte range in the shown line text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// Every occurrence of `text` in `lines` (index and shown text), in order. Smart case:
/// a text with no capital letter matches any case.
pub fn find_all<'a>(lines: impl Iterator<Item = (usize, &'a str)>, text: &str) -> Vec<Match> {
    if text.is_empty() {
        return Vec::new();
    }
    let matcher = grep::Matcher::new(text);
    lines
        .flat_map(|(line, shown)| {
            matcher
                .ranges(shown)
                .into_iter()
                .map(move |(start, end)| Match { line, start, end })
        })
        .collect()
}

/// The indexes of the matches on line `line`. `matches` is in line order, as `find_all`
/// gives it, so a binary search finds them: each drawn row asks, every frame.
pub fn on_line(matches: &[Match], line: usize) -> std::ops::Range<usize> {
    let from = matches.partition_point(|m| m.line < line);
    from..from + matches[from..].partition_point(|m| m.line == line)
}

/// The first match on line `top` or after it; the first match when none is.
pub fn first_from(matches: &[Match], top: usize) -> usize {
    matches.iter().position(|m| m.line >= top).unwrap_or(0)
}

/// The next (or previous) match after `cur` of `len`, wrapping at both ends.
pub fn step(cur: usize, len: usize, forward: bool) -> usize {
    match (len, forward) {
        (0, _) => 0,
        (_, true) => (cur + 1) % len,
        (_, false) => (cur + len - 1) % len,
    }
}

/// Display columns of a byte range of `shown`: a wide char takes two.
pub fn columns(shown: &str, start: usize, end: usize) -> (usize, usize) {
    let width = |s: &str| -> usize { s.chars().map(|c| c.width().unwrap_or(0)).sum() };
    let before = width(&shown[..start]);
    (before, before + width(&shown[start..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_matches_of_a_line_are_found_without_a_scan() {
        let m = |line| Match { line, start: 0, end: 1 };
        let all = [m(1), m(3), m(3), m(3), m(7)];
        assert_eq!(on_line(&all, 3), 1..4);
        assert_eq!(on_line(&all, 1), 0..1);
        assert_eq!(on_line(&all, 2), 1..1);
        assert_eq!(on_line(&all, 9), 5..5);
        assert_eq!(on_line(&[], 0), 0..0);
    }

    fn found(lines: &[&str], text: &str) -> Vec<(usize, usize, usize)> {
        find_all(lines.iter().copied().enumerate(), text)
            .into_iter()
            .map(|m| (m.line, m.start, m.end))
            .collect()
    }

    #[test]
    fn lower_case_matches_any_case_and_capitals_match_exactly() {
        let lines = ["Foo foo", "FOO"];
        assert_eq!(found(&lines, "foo"), [(0, 0, 3), (0, 4, 7), (1, 0, 3)]);
        assert_eq!(found(&lines, "Foo"), [(0, 0, 3)]);
        assert_eq!(found(&lines, ""), []);
    }

    #[test]
    fn several_matches_in_a_line_and_wide_chars() {
        assert_eq!(found(&["abab ab"], "ab"), [(0, 0, 2), (0, 2, 4), (0, 5, 7)]);
        // "日本" is 6 bytes and 4 columns wide.
        let m = found(&["日本 x 日本"], "日本");
        assert_eq!(m, [(0, 0, 6), (0, 9, 15)]);
        assert_eq!(columns("日本 x 日本", 9, 15), (7, 11));
    }

    #[test]
    fn steps_wrap_and_the_first_match_is_at_or_after_the_top() {
        assert_eq!(step(2, 3, true), 0);
        assert_eq!(step(0, 3, false), 2);
        assert_eq!(step(0, 0, true), 0);
        let m = found(&["x", "", "x", "x"], "x");
        let m: Vec<Match> = m
            .into_iter()
            .map(|(line, start, end)| Match { line, start, end })
            .collect();
        assert_eq!(first_from(&m, 1), 1);
        assert_eq!(first_from(&m, 3), 2);
        assert_eq!(first_from(&m, 9), 0);
    }
}

