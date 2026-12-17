//! The tab bar of the side panel: the Diff tab, then the open file tabs, which files stay
//! open, where each was scrolled, and how the bar is laid out (shared by the draw and the
//! mouse).

use std::path::{Path, PathBuf};

use unicode_width::UnicodeWidthStr;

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
}

/// One tab in the bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub width: usize,
    pub label: String,
    pub target: Target,
    pub current: bool,
}

impl Span {
    /// Column `col` is on the tab's `×` (or the space after it).
    pub fn on_close(&self, col: usize) -> bool {
        matches!(self.target, Target::File(_)) && col + CLOSE.width() >= self.start + self.width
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
    /// tab always shows; file tabs are dropped from the left until the current one fits.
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
        let room = width.saturating_sub(DIFF_LABEL.width());
        let widths: Vec<usize> = items.iter().map(|(l, ..)| l.width()).collect();
        let cur = items.iter().position(|(_, _, c)| *c).unwrap_or(0);
        let mut first = 0;
        while first < cur && widths[first..=cur].iter().sum::<usize>() > room {
            first += 1;
        }
        let mut spans = vec![Span {
            start: 0,
            width: DIFF_LABEL.width(),
            label: DIFF_LABEL.to_string(),
            target: Target::Diff,
            current: shown.is_none(),
        }];
        let mut start = DIFF_LABEL.width();
        for ((label, target, current), w) in items.into_iter().zip(widths).skip(first) {
            spans.push(Span {
                start,
                width: w,
                label,
                target,
                current,
            });
            start += w;
        }
        spans
    }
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
        // " a1.rs × " is 9 columns and " Diff " 6: 26 columns fit Diff and two file tabs,
        // so the current third one pushes the first out; Diff stays.
        let bar = t.bar(Some(&p("/a3.rs")), 26);
        assert_eq!(
            bar.iter().map(|s| s.target).collect::<Vec<_>>(),
            [Target::Diff, Target::File(1), Target::File(2)]
        );
        assert_eq!(bar[1].start, DIFF_LABEL.width());
    }
}
