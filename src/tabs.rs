//! Open file tabs of the Explorer: which files stay open, where each was scrolled, and how
//! the tab bar is laid out (shared by the draw and the mouse).

use std::path::{Path, PathBuf};

use unicode_width::UnicodeWidthStr;

/// Text after a tab's name that closes it when clicked.
pub const CLOSE: &str = " ×";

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

/// One tab in the bar. `index` is `None` for the preview: a file shown but not kept open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub width: usize,
    pub label: String,
    pub index: Option<usize>,
    pub current: bool,
}

impl Span {
    /// Column `col` is on the tab's `×` (or the space after it).
    pub fn on_close(&self, col: usize) -> bool {
        self.index.is_some() && col + CLOSE.width() >= self.start + self.width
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
    /// one before), or `None` when no tab is left.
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

    /// The bar for `width` columns with `shown` on the right side. Tabs are dropped from
    /// the left until the current one fits.
    pub fn bar(&self, shown: Option<&Path>, width: usize) -> Vec<Span> {
        let mut items: Vec<(String, Option<usize>, bool)> = self
            .open
            .iter()
            .enumerate()
            .map(|(i, t)| {
                (
                    format!(" {}{CLOSE} ", self.label(&t.path)),
                    Some(i),
                    shown == Some(t.path.as_path()),
                )
            })
            .collect();
        if let Some(p) = shown.filter(|p| self.find(p).is_none()) {
            items.push((format!(" {} ", self.label(p)), None, true));
        }
        let widths: Vec<usize> = items.iter().map(|(l, ..)| l.width()).collect();
        let cur = items.iter().position(|(_, _, c)| *c).unwrap_or(0);
        let mut first = 0;
        while first < cur && widths[first..=cur].iter().sum::<usize>() > width {
            first += 1;
        }
        let mut start = 0;
        items
            .into_iter()
            .zip(widths)
            .skip(first)
            .map(|((label, index, current), w)| {
                let span = Span {
                    start,
                    width: w,
                    label,
                    index,
                    current,
                };
                start += w;
                span
            })
            .collect()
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
        assert_eq!(labels, [" x/mod.rs × ", " y/mod.rs × "]);
    }

    #[test]
    fn bar_marks_preview_and_keeps_current_in_view() {
        let mut t = Tabs::default();
        for f in ["/a1.rs", "/a2.rs", "/a3.rs"] {
            t.pin(&p(f), None);
        }
        let bar = t.bar(Some(&p("/new.rs")), 80);
        assert_eq!(
            bar.last().map(|s| (s.label.as_str(), s.index, s.current)),
            Some((" new.rs ", None, true))
        );
        assert_eq!(bar[1].start, bar[0].width);
        // " a1.rs × " is 9 columns: 20 columns fit two tabs, so the current third one
        // pushes the first out.
        let bar = t.bar(Some(&p("/a3.rs")), 20);
        assert_eq!(
            bar.iter().map(|s| s.index).collect::<Vec<_>>(),
            [Some(1), Some(2)]
        );
        assert_eq!(bar[0].start, 0);
    }
}
