//! The tab bar of the side panel: the Diff tab, then the open file tabs, which files stay
//! open, where each was scrolled, and how the bar is laid out (shared by the draw and the
//! mouse).

use std::path::{Path, PathBuf};

use unicode_width::UnicodeWidthChar;

// The draw measures labels with this function too: the spans must be as wide as what is drawn.
use crate::ui::text_width;

/// Text after a file tab's name that closes it when clicked.
pub const CLOSE: &str = " ×";
/// Label of the first tab, which shows the diff of the changed files.
pub const DIFF_LABEL: &str = " Diff ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTab {
    pub path: PathBuf,
    pub scroll: usize,
    pub hscroll: usize,
}

#[derive(Debug, Default)]
pub struct Tabs {
    pub open: Vec<OpenTab>,
}

/// What a tab in the bar shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Diff,
    /// Open file tab `i`.
    File(usize),
    /// The shown file when it is not kept open: no `×`, replaced by the next preview.
    Preview,
    /// The mark for file tabs that do not fit; a click shows file tab `i`, the nearest of them.
    More(usize),
}

/// One tab in the bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub width: usize,
    pub label: String,
    pub target: Target,
    pub current: bool,
    /// The label was cut to fit: its `×` is not drawn, so no column of it closes the tab.
    pub cut: bool,
}

impl Span {
    /// Column `col` is on the tab's `×` (or the space after it).
    pub fn on_close(&self, col: usize) -> bool {
        matches!(self.target, Target::File(_))
            && !self.cut
            && col + text_width(CLOSE) >= self.start + self.width
    }
}

impl Tabs {
    pub fn find(&self, path: &Path) -> Option<usize> {
        self.open.iter().position(|t| t.path == path)
    }

    /// Keep `path` open; a new tab goes right after the current one.
    pub fn pin(&mut self, path: &Path, current: Option<&Path>) {
        if self.find(path).is_some() {
            return;
        }
        let at = current
            .and_then(|c| self.find(c))
            .map_or(self.open.len(), |i| i + 1);
        self.open.insert(
            at,
            OpenTab {
                path: path.to_path_buf(),
                scroll: 0,
                hscroll: 0,
            },
        );
    }

    /// Close tab `i`; returns the tab to show next (the one that took its place, else the
    /// one before), or `None` when no file tab is left.
    pub fn close(&mut self, i: usize) -> Option<PathBuf> {
        if i >= self.open.len() {
            return None;
        }
        self.open.remove(i);
        let next = i.min(self.open.len().checked_sub(1)?);
        Some(self.open[next].path.clone())
    }

    /// Short label: the file name, with its folder when another tab has the same name.
    fn label(&self, path: &Path) -> String {
        let name = |p: &Path| {
            p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            )
        };
        let own = name(path);
        let clash = self
            .open
            .iter()
            .any(|t| t.path != path && name(&t.path) == own);
        match path.parent().and_then(|d| d.file_name()).filter(|_| clash) {
            Some(dir) => format!("{}/{own}", dir.to_string_lossy()),
            None => own,
        }
    }

    /// The bar for `width` columns with `shown` current (`None`: the Diff tab). The Diff
    /// tab always shows, then as many file tabs around the current one as fit: tabs before
    /// it first, so it sits at the right end, then tabs after it. Tabs left out are counted
    /// by a mark at that end (`‹ 3`, `2 ›`) whose click shows the nearest of them. The
    /// spans never pass `width`, so whatever is drawn after the bar keeps its place.
    pub fn bar(&self, shown: Option<&Path>, width: usize) -> Vec<Span> {
        let mut items: Vec<(String, Target, bool)> = self
            .open
            .iter()
            .enumerate()
            .map(|(i, t)| {
                (
                    format!(" {}{CLOSE} ", self.label(&t.path)),
                    Target::File(i),
                    shown == Some(t.path.as_path()),
                )
            })
            .collect();
        if let Some(p) = shown.filter(|p| self.find(p).is_none()) {
            items.push((format!(" {} ", self.label(p)), Target::Preview, true));
        }
        let mut spans = vec![Span {
            start: 0,
            width: text_width(DIFF_LABEL).min(width),
            label: DIFF_LABEL.to_string(),
            target: Target::Diff,
            current: shown.is_none(),
            cut: false,
        }];
        if items.is_empty() {
            return spans;
        }
        let room = width.saturating_sub(text_width(DIFF_LABEL));
        let widths: Vec<usize> = items.iter().map(|(l, ..)| text_width(l)).collect();
        let len = items.len();
        // The shown file tabs are `first..end`.
        let marks = |first: usize, end: usize| {
            left_mark(first).map_or(0, |m| text_width(&m)) + right_mark(len - end).map_or(0, |m| text_width(&m))
        };
        let fits = |first: usize, end: usize| widths[first..end].iter().sum::<usize>() + marks(first, end) <= room;
        // With the Diff tab current no file tab must show, so none is cut.
        let cur = items.iter().position(|(_, _, c)| *c);
        let (mut first, mut end) = cur.map_or((0, 0), |c| (c, c + 1));
        while first > 0 && fits(first - 1, end) {
            first -= 1;
        }
        while end < len && fits(first, end + 1) {
            end += 1;
        }
        // Only a current tab wider than the room is cut; any other tab shows whole or not.
        // A mark the room cannot hold is dropped: the spans must never pass `width`.
        let (keep_marks, cut) = if fits(first, end) {
            (true, None)
        } else if cur.is_none() {
            (false, None)
        } else if marks(first, end) < room {
            (true, Some(room - marks(first, end)))
        } else {
            (false, Some(room))
        };
        let mut start = spans[0].width;
        let mut push = |label: String, w: usize, target: Target, current: bool, cut: bool| {
            if w == 0 {
                return;
            }
            spans.push(Span {
                start,
                width: w,
                label: if cut { fit(&label, w) } else { label },
                target,
                current,
                cut,
            });
            start += w;
        };
        if let Some(m) = left_mark(first).filter(|_| keep_marks) {
            let w = text_width(&m);
            push(m, w, Target::More(first - 1), false, false);
        }
        for (i, (label, target, current)) in items.into_iter().enumerate().take(end).skip(first) {
            let w = cut.map_or(widths[i], |c| widths[i].min(c));
            push(label, w, target, current, w < widths[i]);
        }
        if let Some(m) = right_mark(len - end).filter(|_| keep_marks) {
            let w = text_width(&m);
            push(m, w, Target::More(end), false, false);
        }
        spans
    }
}

/// The mark for `n` tabs left out before the shown ones; `None` when there are none.
fn left_mark(n: usize) -> Option<String> {
    (n > 0).then(|| format!(" ‹ {n} "))
}

/// The mark for `n` tabs left out after the shown ones; `None` when there are none.
fn right_mark(n: usize) -> Option<String> {
    (n > 0).then(|| format!(" {n} › "))
}

/// The longest start of `s` that fits in `max` columns, padded with spaces to `max`: a cut
/// through a wide char would leave the label a column short of its span, and every span
/// after it drawn one column left of where a click finds it.
fn fit(s: &str, max: usize) -> String {
    let mut w = 0;
    let mut out: String = s
        .chars()
        .take_while(|c| {
            w += c.width().unwrap_or(0);
            w <= max
        })
        .collect();
    out.push_str(&" ".repeat(max.saturating_sub(text_width(&out))));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn pin_close_and_labels() {
        let mut t = Tabs::default();
        t.pin(&p("/r/a.rs"), None);
        t.pin(&p("/r/b.rs"), Some(&p("/r/a.rs")));
        t.pin(&p("/r/x/c.rs"), Some(&p("/r/a.rs")));
        t.pin(&p("/r/a.rs"), None);
        let paths: Vec<_> = t.open.iter().map(|o| o.path.clone()).collect();
        assert_eq!(paths, [p("/r/a.rs"), p("/r/x/c.rs"), p("/r/b.rs")]);
        assert_eq!(t.close(1), Some(p("/r/b.rs")));
        assert_eq!(t.close(1), Some(p("/r/a.rs")));
        assert_eq!(t.close(0), None);
        assert!(t.open.is_empty());

        t.pin(&p("/r/x/mod.rs"), None);
        t.pin(&p("/r/y/mod.rs"), None);
        let labels: Vec<String> = t.bar(None, 80).into_iter().map(|s| s.label).collect();
        assert_eq!(labels, [DIFF_LABEL, " x/mod.rs × ", " y/mod.rs × "]);
    }

    #[test]
    fn the_diff_tab_comes_first_and_is_current_when_no_file_shows() {
        let mut t = Tabs::default();
        t.pin(&p("/a.rs"), None);
        let bar = t.bar(None, 80);
        assert_eq!(
            bar.iter()
                .map(|s| (s.target, s.current))
                .collect::<Vec<_>>(),
            [(Target::Diff, true), (Target::File(0), false)]
        );
        assert!(
            !bar[0].on_close(bar[0].start + bar[0].width - 1),
            "the Diff tab never closes"
        );
        assert!(bar[1].on_close(bar[1].start + bar[1].width - 1));
    }

    #[test]
    fn bar_marks_preview_and_keeps_current_in_view() {
        let mut t = Tabs::default();
        for f in ["/a1.rs", "/a2.rs", "/a3.rs"] {
            t.pin(&p(f), None);
        }
        let bar = t.bar(Some(&p("/new.rs")), 80);
        assert_eq!(
            bar.last().map(|s| (s.label.as_str(), s.target, s.current)),
            Some((" new.rs ", Target::Preview, true))
        );
        assert_eq!(bar[2].start, bar[1].start + bar[1].width);
        // " a1.rs × " is 9 columns, " Diff " 6 and the mark " ‹ 2 " 5: in 26 columns the
        // current third tab and the mark for the two before it fit; Diff stays.
        let bar = t.bar(Some(&p("/a3.rs")), 26);
        assert_eq!(
            bar.iter().map(|s| s.target).collect::<Vec<_>>(),
            [Target::Diff, Target::More(1), Target::File(2)]
        );
        assert_eq!(bar[1].start, text_width(DIFF_LABEL));
    }

    /// The bar is `width` columns wide at most, so the buttons after it keep their place.
    fn total(bar: &[Span]) -> usize {
        bar.iter().map(|s| s.width).sum()
    }

    fn labels(bar: &[Span]) -> Vec<&str> {
        bar.iter().map(|s| s.label.as_str()).collect()
    }

    #[test]
    fn hidden_tabs_are_counted_at_each_end_and_the_bar_keeps_its_width() {
        // " f0.rs × " is 9 columns and " Diff " 6: 40 columns hold Diff, some tabs and marks.
        const NARROW: usize = 40;
        let mut t = Tabs::default();
        for i in 0..10 {
            t.pin(&p(&format!("/f{i}.rs")), None);
        }
        let bar = t.bar(None, NARROW);
        assert!(total(&bar) <= NARROW, "{:?}", labels(&bar));
        assert_eq!(labels(&bar), [DIFF_LABEL, " f0.rs × ", " f1.rs × ", " f2.rs × ", " 7 › "]);

        let bar = t.bar(Some(&p("/f5.rs")), NARROW);
        assert!(total(&bar) <= NARROW, "{:?}", labels(&bar));
        assert_eq!(labels(&bar), [DIFF_LABEL, " ‹ 4 ", " f4.rs × ", " f5.rs × ", " 4 › "]);
        assert!(bar.iter().any(|s| s.current && s.target == Target::File(5)));

        let bar = t.bar(Some(&p("/f9.rs")), NARROW);
        assert_eq!(labels(&bar), [DIFF_LABEL, " ‹ 7 ", " f7.rs × ", " f8.rs × ", " f9.rs × "]);
        // The spans follow each other with no gap.
        for w in bar.windows(2) {
            assert_eq!(w[1].start, w[0].start + w[0].width);
        }
    }

    #[test]
    fn a_current_tab_wider_than_the_bar_is_cut_to_fit() {
        const NARROW: usize = 20;
        let mut t = Tabs::default();
        t.pin(&p("/a.rs"), None);
        t.pin(&p("/a_very_long_file_name_indeed.rs"), None);
        let bar = t.bar(Some(&p("/a_very_long_file_name_indeed.rs")), NARROW);
        assert!(total(&bar) <= NARROW, "{:?}", labels(&bar));
        assert!(bar.last().is_some_and(|s| s.current && text_width(&s.label) == s.width));
    }

    #[test]
    fn a_cut_tab_has_no_close_area() {
        const NARROW: usize = 20;
        let mut t = Tabs::default();
        let long = p("/a_very_long_file_name_indeed.rs");
        t.pin(&long, None);
        let bar = t.bar(Some(&long), NARROW);
        let cut = bar.iter().find(|s| s.target == Target::File(0)).expect("the current tab shows");
        assert!(!cut.label.contains('×'), "{:?}", labels(&bar));
        for col in cut.start..cut.start + cut.width {
            assert!(!cut.on_close(col), "column {col} of a cut name closes the tab");
        }
    }

    #[test]
    fn with_the_diff_tab_current_no_file_tab_is_cut() {
        const NARROW: usize = 20;
        let mut t = Tabs::default();
        t.pin(&p("/a_very_long_file_name_indeed.rs"), None);
        t.pin(&p("/b.rs"), None);
        let bar = t.bar(None, NARROW);
        assert!(total(&bar) <= NARROW, "{:?}", labels(&bar));
        for s in bar.iter().filter(|s| matches!(s.target, Target::File(_))) {
            assert!(s.label.ends_with(&format!("{CLOSE} ")), "file tab cut: {:?}", labels(&bar));
        }
        assert_eq!(
            bar.iter().map(|s| s.target).collect::<Vec<_>>(),
            [Target::Diff, Target::More(0)],
            "only the mark for the file tabs shows"
        );
    }

    #[test]
    fn marks_are_dropped_when_the_bar_has_no_room_for_them() {
        // The narrowest panel leaves 9 columns for the tabs: Diff and 3 more.
        let width = crate::ui::tabs_width(crate::ui::MIN_WIDTH.into());
        let mut t = Tabs::default();
        for f in ["/a.rs", "/b.rs", "/c.rs"] {
            t.pin(&p(f), None);
        }
        let bar = t.bar(Some(&p("/b.rs")), width);
        assert!(total(&bar) <= width, "{width}: {:?}", labels(&bar));
        assert!(bar.iter().any(|s| s.current && s.target == Target::File(1)), "{:?}", labels(&bar));
        for w in bar.windows(2) {
            assert_eq!(w[1].start, w[0].start + w[0].width);
        }
    }

    #[test]
    fn span_widths_match_the_drawn_width_of_emoji_names() {
        // A ZWJ family and a symbol with VS16: one width function measures what is drawn.
        let mut t = Tabs::default();
        for f in ["/\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}.rs", "/\u{263A}\u{FE0F}.rs"] {
            t.pin(&p(f), None);
        }
        for width in [80, 14, 12] {
            let bar = t.bar(Some(&p("/\u{263A}\u{FE0F}.rs")), width);
            for s in &bar {
                assert_eq!(crate::ui::text_width(&s.label), s.width, "{width}: {:?}", labels(&bar));
            }
        }
    }

    #[test]
    fn a_cut_through_a_wide_char_is_padded_to_its_span() {
        let mut t = Tabs::default();
        // Wide chars only, so a cut at an odd column ends in the middle of one.
        let wide = p("/\u{6F22}\u{5B57}\u{6F22}\u{5B57}\u{6F22}\u{5B57}\u{6F22}\u{5B57}.rs");
        t.pin(&p("/a.rs"), None);
        t.pin(&wide, None);
        for width in 10..20 {
            let bar = t.bar(Some(&wide), width);
            for s in &bar {
                assert_eq!(crate::ui::text_width(&s.label), s.width, "{width}: {:?}", labels(&bar));
            }
        }
    }
}
