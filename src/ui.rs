//! Drawing. Every frame rewrites each row in full inside a synchronized update, so there
//! is no flicker and no stale text.

use std::io::{self, Write};

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, CheckoutHit, Focus, Prompt, View};
use crate::diff::Kind;
use crate::editor::Part;
use crate::grep::RowKind;
use crate::highlight::Tok;

const TAB: &str = "    ";
/// Share of the panel width the tree takes when it shows, and its bounds in columns.
const TREE_PCT: usize = 40;
const TREE_MIN: usize = 24;
const TREE_MAX: usize = 60;
const LINE_NO_WIDTH: usize = 5;
/// Rows above the text: the tab bar. The header row comes after it.
pub const TAB_BAR_ROWS: u16 = 1;
/// The tab bar button that shows or hides the tree.
const TREE_BUTTON: &str = " ≡ tree ";
/// The tab bar button that maximizes the pane over its tab, or puts it back.
const EXPAND_BUTTON: &str = " ⤢ ";
/// Columns left free on each side of the comment box.
const COMMENT_BOX_MARGIN: usize = 1;
/// Text rows the comment box shows before it scrolls.
const COMMENT_TEXT_ROWS: usize = 4;
/// Background of the comment box, a little lighter than the pane.
const COMMENT_BG: Color = Color::Rgb { r: 40, g: 46, b: 58 };
/// Columns of a diff row before its text: two line numbers and their spaces.
pub const GUTTER: usize = 2 * LINE_NO_WIDTH + 2;
/// Columns of a file row before its text: the line number and a space.
const FILE_GUTTER: usize = LINE_NO_WIDTH + 1;
/// Rows that are not text: the tab bar, the header row and the status bar.
const DIFF_CHROME_ROWS: u16 = 3;
pub const MIN_WIDTH: u16 = 20;
const MIN_HEIGHT: u16 = 3;

const ADD_BG: Color = Color::Rgb {
    r: 0x1c,
    g: 0x36,
    b: 0x26,
};
const DEL_BG: Color = Color::Rgb {
    r: 0x40,
    g: 0x1c,
    b: 0x22,
};
const SEL_BG: Color = Color::Rgb {
    r: 0x2b,
    g: 0x33,
    b: 0x45,
};
const BAR_BG: Color = Color::Rgb {
    r: 0x22,
    g: 0x26,
    b: 0x30,
};
const DIM: Color = Color::DarkGrey;
/// Background of the text the find bar found, and of its current match.
const FIND_BG: Color = Color::Rgb {
    r: 0x5a,
    g: 0x4a,
    b: 0x14,
};
const FIND_CUR_BG: Color = Color::Yellow;
const ACCENT: Color = Color::Cyan;
/// The letters a search matched: text hits and the filtered worktree list.
const MATCH_ST: St = St { fg: Some(Color::Yellow), bg: None, bold: true };

const DIFF_HELP: [(&str, &str); 35] = [
    ("[ ] / click a tab", "previous / next tab: Diff, then the open files"),
    ("x / click the ×", "close the shown file tab"),
    ("enter / click", "keep a preview tab (no ×) open"),
    ("t / ≡ tree", "show or hide the file tree on the right"),
    ("/", "search the repo's file names in the tree"),
    ("tree: j k enter l h", "move, open a file or folder, close a folder"),
    ("search: type enter esc", "filter, open the hit, close the search"),
    ("search: tab", "file names / text (git grep; `fn main *.rs`)"),
    ("text: enter → ←", "open or fold a file's matches; enter on a match opens it"),
    ("z / ⤢", "maximize the pane over the tab, or back to the split"),
    ("", ""),
    ("ctrl-f", "find a text in the shown file or diff: enter ↓ next, ↑ previous, esc"),
    ("v j k c / drag", "select lines, then comment: goes to the agent input"),
    ("click a line number", "comment on that line (shift+drag selects text)"),
    ("esc", "cancel the line selection or the comment"),
    ("", ""),
    ("tab / click the header", "open the changed files; j k move, enter closes"),
    ("{ }", "previous / next changed file"),
    ("j k / arrows", "scroll"),
    ("ctrl-d ctrl-u", "half page down / up"),
    ("space b / pgdn pgup", "page down / up"),
    ("g G", "top / bottom"),
    ("n N", "next / previous hunk"),
    ("h l / arrows", "scroll sideways"),
    ("f", "toggle whole file / hunks only"),
    ("a", "follow the agent of this tab again, into its worktree"),
    ("w", "list the main checkout and worktrees; enter shows one and stops following"),
    ("worktrees: type ↑ ↓ esc", "filter by branch or path, move; esc clears the text, then closes"),
    ("e", "open the file in $MOATER_EDITOR in a split"),
    ("r", "refresh now"),
    ("?", "this help: j k pgdn pgup scroll, other keys close"),
    ("q / ctrl-c", "quit"),
    ("", ""),
    ("maximized", "comments add to the agent input; moater keeps the focus"),
    (
        "safety",
        "never stages or commits; types only a comment you send, no Enter",
    ),
];

const REPOS_HELP: [(&str, &str); 14] = [
    ("j k / arrows", "move in the list"),
    ("enter", "go to the agent's pane (on a repo: its first agent) and close"),
    ("s", "start claude in the selected repo: pick the account, new tab"),
    ("x", "on a claude row: move its session to another account, same pane"),
    ("+", "new worktree in .claude/worktrees from main, then pick the account"),
    ("o", "worktree for an existing branch, then pick the account"),
    ("D", "remove the selected worktree (git refuses uncommitted work)"),
    ("w", "scope: this repo -> tab -> workspace -> all"),
    ("r", "refresh now"),
    ("?", "this help: j k pgdn pgup scroll, other keys close"),
    ("esc / q / ctrl-c", "close"),
    ("", ""),
    ("dim rows", "worktrees nobody works in: their files load when selected"),
    ("safety", "never stages or commits; the worktree keys ask first"),
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct St {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
}

fn fg(c: Color) -> St {
    St {
        fg: Some(c),
        ..St::default()
    }
}

impl St {
    fn on(self, c: Color) -> St {
        St {
            bg: Some(c),
            ..self
        }
    }
    fn bold(self) -> St {
        St { bold: true, ..self }
    }
}

type Seg = (String, St);

fn seg(text: impl Into<String>, st: St) -> Seg {
    (text.into(), st)
}

/// Rows of the screen the help leaves for its lines: its title and the footer take two.
const HELP_CHROME_ROWS: usize = 2;

/// The help of the view `app` shows.
fn help_keys(app: &App) -> &'static [(&'static str, &'static str)] {
    match app.view {
        View::Diff => &DIFF_HELP,
        View::Repos => &REPOS_HELP,
    }
}

/// Lines of the help on screen. `diff_rows` is set from the pane height before each draw.
pub fn help_rows(app: &App) -> usize {
    (app.diff_rows + usize::from(DIFF_CHROME_ROWS)).saturating_sub(HELP_CHROME_ROWS).max(1)
}

/// The largest `help_scroll`: the last help line at the bottom of the screen.
pub fn help_max_scroll(app: &App) -> usize {
    help_keys(app).len().saturating_sub(help_rows(app))
}

pub fn diff_rows(height: u16) -> usize {
    usize::from(height.saturating_sub(DIFF_CHROME_ROWS))
}

/// Columns of line text in a pane `w` wide: the shown tab less its line numbers (and the
/// sign column of a diff).
pub fn text_cols(app: &App, w: usize) -> usize {
    let sign = usize::from(app.viewing.is_none());
    layout(app, w).content.saturating_sub(gutter(app) + sign).max(1)
}

pub fn draw(out: &mut impl Write, app: &App, width: u16, height: u16) -> io::Result<()> {
    queue!(out, BeginSynchronizedUpdate)?;
    if width < MIN_WIDTH || height < MIN_HEIGHT {
        row(
            out,
            0,
            0,
            usize::from(width),
            &[seg("window too small", St::default())],
            St::default(),
        )?;
    } else {
        let (w, body) = (usize::from(width), usize::from(height - 1));
        if app.view == View::Repos {
            if app.help {
                draw_help(out, app, w, body)?;
            } else {
                draw_repos(out, app, w, body)?;
            }
        } else if app.help {
            draw_help(out, app, w, body)?;
        } else {
            let lay = layout(app, w);
            draw_tab_bar(out, app, w)?;
            let below = body - usize::from(TAB_BAR_ROWS);
            draw_content(out, app, lay.content, below)?;
            if let Some(x) = lay.tree_x {
                for y in 0..below {
                    queue!(
                        out,
                        MoveTo(lay.content as u16, TAB_BAR_ROWS + y as u16),
                        SetForegroundColor(DIM),
                        Print('│'),
                        ResetColor
                    )?;
                }
                draw_tree(out, app, x as u16, w - x, below)?;
            }
        }
        draw_status(out, app, w, height - 1)?;
    }
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

/// Where the parts of the diff view go in a pane `w` columns wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Columns of the shown tab, from column 0.
    pub content: usize,
    /// First column of the tree, after a separator column; `None` when it is hidden.
    pub tree_x: Option<usize>,
}

pub fn layout(app: &App, w: usize) -> Layout {
    if !app.tree_shown {
        return Layout {
            content: w,
            tree_x: None,
        };
    }
    let tree = (w * TREE_PCT / 100).clamp(TREE_MIN, TREE_MAX).min(w / 2);
    let content = w.saturating_sub(tree + 1);
    Layout {
        content,
        tree_x: Some(content + 1),
    }
}

/// The buttons at the right end of the tab bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Tree,
    Expand,
}

/// Columns of the tab bar left for the tabs, before the buttons.
pub fn tabs_width(w: usize) -> usize {
    w.saturating_sub(TREE_BUTTON.width() + EXPAND_BUTTON.width())
}

/// The button under column `col` of the tab bar, if any.
pub fn bar_button(col: usize, w: usize) -> Option<Button> {
    let tree_at = tabs_width(w);
    let expand_at = tree_at + TREE_BUTTON.width();
    if col >= expand_at && col < w {
        Some(Button::Expand)
    } else if col >= tree_at && col < expand_at {
        Some(Button::Tree)
    } else {
        None
    }
}

/// Columns before the text of the shown tab: two line numbers in a diff, one in a file.
pub fn gutter(app: &App) -> usize {
    if app.viewing.is_some() { FILE_GUTTER } else { GUTTER }
}

/// Rows of the changed-files list open over the Diff tab.
pub fn files_list_rows(app: &App) -> usize {
    app.repo().map_or(0, |r| r.files.len()).min(app.diff_rows)
}

fn draw_tab_bar(out: &mut impl Write, app: &App, w: usize) -> io::Result<()> {
    let text_focused = matches!(app.focus, Focus::Diff | Focus::Files);
    let mut segs = Vec::new();
    for s in app.tabs.bar(app.viewing.as_deref(), tabs_width(w)) {
        let st = if s.current {
            fg(Color::Black)
                .on(if text_focused { ACCENT } else { Color::Grey })
                .bold()
        } else if matches!(s.target, crate::tabs::Target::More(_)) {
            fg(ACCENT).on(BAR_BG)
        } else {
            St::default().on(BAR_BG)
        };
        segs.push(seg(s.label, st));
    }
    let used: usize = segs.iter().map(|(t, _)| text_width(t)).sum();
    segs.push(seg(" ".repeat(tabs_width(w).saturating_sub(used)), St::default()));
    let tree_st = if app.tree_shown {
        fg(Color::Black).on(ACCENT).bold()
    } else {
        fg(ACCENT).on(BAR_BG)
    };
    segs.push(seg(TREE_BUTTON, tree_st));
    segs.push(seg(EXPAND_BUTTON, fg(ACCENT).on(BAR_BG)));
    row(out, 0, 0, w, &segs, St::default())
}

/// The header row of the Diff tab: the repo, branch and base, then the shown file with
/// its counts; a click on it opens the changed-files list.
fn diff_header(app: &App) -> Vec<Seg> {
    let Some(r) = app.repo() else {
        return vec![seg(
            format!(" {}", app.herdr_error.as_deref().unwrap_or("no git repo here")),
            fg(DIM),
        )];
    };
    let mut segs = vec![
        seg(format!(" {}", r.name), St::default().bold()),
        seg(format!(" {}", r.branch), fg(Color::Magenta)),
        seg(
            match &r.base {
                Some((_, branch)) => format!(" vs {branch}"),
                None => " vs HEAD".to_string(),
            },
            fg(DIM),
        ),
    ];
    if !r.loaded {
        segs.push(seg(" · loading…", fg(DIM)));
        return segs;
    }
    let Some(f) = app.file() else {
        let text = if r.error.is_none() {
            " · clean: no uncommitted changes"
        } else {
            " · git failed for this repo"
        };
        segs.push(seg(text, fg(DIM)));
        return segs;
    };
    let focused = app.focus == Focus::Files;
    segs.push(seg(
        format!("  ▾ {}/{} ", app.file_sel + 1, r.files.len()),
        title_style(focused),
    ));
    segs.push(seg(&f.path, title_style(true)));
    if let Some(orig) = &f.orig_path {
        segs.push(seg(format!(" (from {orig})"), fg(DIM)));
    }
    segs.extend(counts(f));
    let (hunk, hunks) = app.hunk_position();
    let mode = if app.full { "whole file" } else { "hunks" };
    segs.push(seg(format!("  {mode} · hunk {hunk}/{hunks}"), fg(DIM)));
    segs
}

/// ` +a -r` of a changed file, or ` bin`.
fn counts(f: &crate::git::FileChange) -> Vec<Seg> {
    match (f.added, f.removed) {
        (Some(a), Some(r)) => vec![
            seg(format!(" +{a}"), fg(Color::Green)),
            seg(format!(" -{r}"), fg(Color::Red)),
        ],
        _ => vec![seg(" bin", fg(DIM))],
    }
}

/// The changed-files list, open over the top of the Diff tab's text.
fn draw_files_list(out: &mut impl Write, app: &App, width: usize) -> io::Result<()> {
    let files = app.repo().map_or(&[][..], |r| &r.files[..]);
    let offset = app.files_offset();
    for y in 0..files_list_rows(app) {
        let i = offset + y;
        let Some(f) = files.get(i) else { break };
        let selected = i == app.file_sel;
        let fill = if selected {
            St::default().on(SEL_BG)
        } else {
            St::default().on(BAR_BG)
        };
        let letter_st = match f.letter() {
            'A' | '?' => fg(Color::Green),
            'D' => fg(Color::Red),
            'R' | 'C' => fg(ACCENT),
            _ => fg(Color::Yellow),
        };
        let tail = counts(f);
        let counts_w: usize = tail.iter().map(|(t, _)| text_width(t)).sum();
        // Marker, letter and a space before the path.
        let path_w = width.saturating_sub(3 + counts_w);
        let mut segs = vec![
            seg(if selected { "▌" } else { " " }, fg(ACCENT)),
            seg(f.letter().to_string(), letter_st),
            seg(" ", St::default()),
            seg(pad(&tail_fit(&f.path, path_w), path_w), St::default()),
        ];
        segs.extend(tail);
        let y = usize::from(TAB_BAR_ROWS) + 1 + y;
        row(out, 0, y as u16, width, &segs, fill)?;
    }
    Ok(())
}

/// Rows of the worktree list open over the Diff tab.
pub fn checkout_list_rows(app: &App) -> usize {
    app.checkout_hits().len().min(app.diff_rows)
}

/// The worktree list, open over the top of the shown tab's text, like the changed files.
fn draw_checkouts(out: &mut impl Write, app: &App, width: usize) -> io::Result<()> {
    let rows = app.checkout_hits();
    let offset = app.checkouts_offset();
    let sel = app.checkouts.as_ref().map(|c| c.sel);
    for (y, r) in rows.iter().enumerate().skip(offset).take(checkout_list_rows(app)) {
        let selected = sel == Some(y);
        let fill = St::default().on(if selected { SEL_BG } else { BAR_BG });
        let at = usize::from(TAB_BAR_ROWS) + 1 + y - offset;
        row(out, 0, at as u16, width, &checkout_segs(r, selected), fill)?;
    }
    Ok(())
}

/// One row of the worktree list: the selection marker, `●` on the shown checkout, the
/// branch and the path from the main checkout, with the letters the filter matched
/// marked. A checkout whose folder is gone is dim.
fn checkout_segs(h: &CheckoutHit, selected: bool) -> Vec<Seg> {
    let r = &h.row;
    let (label_st, mark_st) = if r.gone { (fg(DIM), fg(DIM)) } else { (St::default().bold(), fg(ACCENT)) };
    let mut segs = vec![
        seg(if selected { "▌" } else { " " }, fg(ACCENT)),
        seg(if r.current { "●" } else { " " }, mark_st),
        seg(" ", St::default()),
    ];
    segs.extend(marked_segs(&r.label, &h.label_marks, label_st));
    segs.push(seg("  ", St::default()));
    segs.extend(marked_segs(&r.rel, &h.rel_marks, fg(DIM)));
    segs.push(seg(if r.gone { "  (folder gone)" } else { "" }, fg(DIM)));
    segs
}

/// `text` in style `base`, the chars at the sorted indexes `marks` in the match style.
fn marked_segs(text: &str, marks: &[usize], base: St) -> Vec<Seg> {
    let mut out: Vec<Seg> = Vec::new();
    for (i, c) in text.chars().enumerate() {
        let st = if marks.binary_search(&i).is_ok() { MATCH_ST } else { base };
        match out.last_mut() {
            Some((t, s)) if *s == st => t.push(c),
            _ => out.push((c.to_string(), st)),
        }
    }
    out
}

fn title_style(focused: bool) -> St {
    if focused { fg(ACCENT).bold() } else { fg(DIM) }
}

fn status_style(status: &str) -> (char, St) {
    match status {
        "working" => ('●', fg(Color::Yellow)),
        "blocked" | "waiting" => ('●', fg(Color::Red)),
        "idle" | "done" => ('✓', fg(Color::Green)),
        _ => ('○', fg(DIM)),
    }
}

/// The repos view: every repo and worktree in scope, each with its agent rows.
fn draw_repos(out: &mut impl Write, app: &App, width: usize, rows: usize) -> io::Result<()> {
    let mut lines: Vec<(Vec<Seg>, St)> = Vec::new();
    let mut sel_line = 0;
    for (i, r) in app.repos.iter().enumerate() {
        let selected = i == app.repo_sel;
        if selected {
            sel_line = lines.len();
        }
        let (added, removed) = r.totals();
        let fill = if selected && app.agent_sel.is_none() {
            St::default().on(SEL_BG)
        } else {
            St::default()
        };
        let mut segs = vec![
            seg(if selected { "▌" } else { " " }, fg(ACCENT)),
            // A worktree row hangs under its main checkout.
            seg(if r.root == r.main_root { "" } else { "└ " }, fg(DIM)),
            // A worktree nobody works in is dimmed.
            seg(&r.name, if r.loaded { St::default().bold() } else { St::default() }),
            seg(format!(" {} ", r.branch), fg(Color::Magenta)),
        ];
        if r.loaded {
            segs.extend([
                seg(format!("{}f ", r.files.len()), fg(DIM)),
                seg(format!("+{added}"), fg(Color::Green)),
                seg(format!(" -{removed}"), fg(Color::Red)),
            ]);
        }
        lines.push((segs, fill));
        if let Some(e) = &r.error {
            lines.push((
                vec![seg("   ", St::default()), seg(e, fg(Color::Red))],
                St::default(),
            ));
        }
        for (j, p) in r.agents.iter().enumerate() {
            let (dot, st) = status_style(&p.status);
            let on_agent = selected && app.agent_sel == Some(j);
            if on_agent {
                sel_line = lines.len();
            }
            let fill = if on_agent { St::default().on(SEL_BG) } else { St::default() };
            lines.push((
                vec![
                    seg(format!("   {dot} "), st),
                    seg(
                        format!("{} ", p.agent.as_deref().unwrap_or("")),
                        fg(Color::Yellow),
                    ),
                    seg(&p.title, fg(DIM)),
                ],
                fill,
            ));
        }
    }
    if lines.is_empty() {
        let text = app
            .herdr_error
            .as_deref()
            .unwrap_or("no git repo in scope: press w to widen");
        lines.push((vec![seg(format!(" {text}"), fg(DIM))], St::default()));
    }

    let list_rows = rows.saturating_sub(1);
    row(
        out,
        0,
        0,
        width,
        &[
            seg(format!(" Repos ({}) · {}", app.repos.len(), app.scope.label()), title_style(true)),
            seg("  enter go to agent · s claude · + new worktree · ? keys · esc close", fg(DIM)),
        ],
        St::default(),
    )?;
    let offset = (sel_line + 1).saturating_sub(list_rows);
    for y in 0..list_rows {
        let (segs, fill) = lines
            .get(offset + y)
            .map_or((&[][..], St::default()), |(s, f)| (&s[..], *f));
        row(out, 0, (1 + y) as u16, width, segs, fill)?;
    }
    Ok(())
}

/// The key list of the shown view, from its `help_scroll` line.
fn draw_help(out: &mut impl Write, app: &App, width: usize, rows: usize) -> io::Result<()> {
    let keys = help_keys(app);
    let max = help_max_scroll(app);
    let offset = app.help_scroll.min(max);
    let mut title = vec![seg(" moaterminal keys", fg(ACCENT).bold())];
    if max > 0 {
        title.push(seg(format!("  {}-{} of {} · j k pgup pgdn scroll", offset + 1, (offset + help_rows(app)).min(keys.len()), keys.len()), fg(DIM)));
    }
    row(out, 0, 0, width, &title, St::default())?;
    for y in 0..rows.saturating_sub(1) {
        let segs = keys.get(offset + y).map(|(k, d)| {
            vec![
                seg(format!("  {k:<22}"), fg(Color::Yellow)),
                seg(*d, St::default()),
            ]
        });
        row(out, 0, (1 + y) as u16, width, segs.as_deref().unwrap_or(&[]), St::default())?;
    }
    Ok(())
}

/// The shown tab below the tab bar: its header row, then the diff or file lines.
fn draw_content(out: &mut impl Write, app: &App, width: usize, rows: usize) -> io::Result<()> {
    let top = TAB_BAR_ROWS;
    let text_rows = rows.saturating_sub(1);
    let title = if let Some(list) = &app.checkouts {
        vec![
            seg(" worktrees ", fg(Color::Black).on(ACCENT).bold()),
            seg(" / ", fg(ACCENT).bold()),
            seg(&list.query, St::default()),
            seg("▏", fg(ACCENT)),
            seg(format!("  {}/{}", app.checkout_hits().len(), app.checkout_rows().len()), fg(DIM)),
            seg("  ↑ ↓ move · enter show · esc clear / close", fg(DIM)),
        ]
    } else if app.comment.is_none() && app.selection.is_some() {
        vec![seg(
            " select lines: j k extend · c or enter comment · esc cancel",
            fg(Color::Black).on(ACCENT).bold(),
        )]
    } else if let Some(path) = &app.viewing {
        let shown = path.strip_prefix(app.panel_root()).unwrap_or(path);
        let pinned = app.tabs.find(path).is_some();
        vec![
            seg(format!(" {}", shown.display()), title_style(app.focus == Focus::Diff)),
            seg(format!("  {} lines", app.diff.len()), fg(DIM)),
            seg(
                if pinned { "" } else { "  preview · enter keeps it open" },
                fg(DIM),
            ),
        ]
    } else {
        diff_header(app)
    };
    row(out, 0, top, width, &title, St::default())?;

    let file = app.viewing.is_some();
    let sel = app.selection.map(|(a, c)| (a.min(c), a.max(c)));
    for y in 0..text_rows {
        let at = top + 1 + y as u16;
        let Some(line) = app.diff.get(app.scroll + y) else {
            row(out, 0, at, width, &[], St::default())?;
            continue;
        };
        let (sign, text_st, fill) = match line.kind {
            Kind::Add => ("+", fg(Color::Green), St::default().on(ADD_BG)),
            Kind::Del => ("-", fg(Color::Red), St::default().on(DEL_BG)),
            Kind::Hunk => ("", fg(ACCENT), St::default()),
            Kind::Meta => ("", fg(DIM), St::default()),
            Kind::Context => (" ", St::default(), St::default()),
        };
        let num = |n: Option<u32>| {
            n.map_or_else(
                || " ".repeat(LINE_NO_WIDTH),
                |n| format!("{n:>LINE_NO_WIDTH$}"),
            )
        };
        let selected = sel.is_some_and(|(lo, hi)| (lo..=hi).contains(&(app.scroll + y)));
        let marked = app.cursor_line == Some(app.scroll + y);
        let fill = if selected {
            St::default().on(SEL_BG)
        } else if marked {
            St::default().on(BAR_BG)
        } else {
            fill
        };
        let gutter = if selected { fg(ACCENT).on(SEL_BG).bold() } else { fg(DIM) };
        let mut segs = if file {
            vec![seg(format!("{} ", num(line.new)), gutter)]
        } else {
            vec![
                seg(format!("{} {} ", num(line.old), num(line.new)), gutter),
                seg(sign, text_st),
            ]
        };
        let text = match app.colored.get(app.scroll + y).filter(|_| file) {
            Some(pieces) => colored_segs(pieces, app.hscroll),
            None => vec![seg(skip_cols(&clean(&line.text), app.hscroll), text_st)],
        };
        segs.extend(found_marks(app, app.scroll + y, &line.text, text));
        row(out, 0, at, width, &segs, fill)?;
    }
    if file && app.diff.is_empty() {
        row(out, 0, top + 2, width, &[seg("  nothing to show", fg(DIM))], St::default())?;
    }
    if app.focus == Focus::Files && !file {
        draw_files_list(out, app, width)?;
    }
    if app.checkouts.is_some() {
        draw_checkouts(out, app, width)?;
    }
    if let (Some(c), Some((lo, hi))) = (&app.comment, sel) {
        draw_comment_box(out, app, c, (lo, hi), width, text_rows)?;
    }
    Ok(())
}

/// The tree on the right of the panel, from v0.1.0's Explorer: the search line, then the
/// tree rows or the search hits.
fn draw_tree(out: &mut impl Write, app: &App, x: u16, width: usize, rows: usize) -> io::Result<()> {
    let Some(ex) = &app.explorer else {
        return Ok(());
    };
    let top = TAB_BAR_ROWS;
    let focused = app.focus == Focus::Tree;
    let root = ex.tree.root.file_name().map_or_else(
        || ex.tree.root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let search_line = match &ex.search {
        Some(s) => {
            let count = if !s.text {
                format!("  {} files", s.hits.len())
            } else if s.searching {
                "  searching…".to_string()
            } else if s.capped {
                format!("  first {} lines", s.text_hits.len())
            } else {
                format!("  {} lines", s.text_hits.len())
            };
            vec![
                seg(
                    if s.text { " text " } else { " files " },
                    fg(Color::Black).on(ACCENT).bold(),
                ),
                seg(" / ", fg(ACCENT).bold()),
                seg(&s.query, St::default()),
                seg("▏", fg(ACCENT)),
                seg(count, fg(DIM)),
                seg("  tab files/text", fg(DIM)),
            ]
        }
        None => vec![
            seg(format!(" {root}"), title_style(focused)),
            seg("  / search   t close", fg(DIM)),
        ],
    };
    row(out, x, top, width, &search_line, St::default())?;
    let list_rows = rows.saturating_sub(1);
    let sel = ex.list_sel();
    // Parsed once per frame, not per row.
    let matcher = ex.search.as_ref().filter(|s| s.text).map(|s| crate::grep::Matcher::new(&crate::grep::parse(&s.query).text));
    for y in 0..list_rows {
        let i = ex.top + y;
        let selected = i == sel;
        let fill = if selected && focused {
            St::default().on(SEL_BG)
        } else {
            St::default()
        };
        let marker = seg(if selected { "▌" } else { " " }, fg(ACCENT));
        let segs = match &ex.search {
            Some(s) if s.text => s.text_rows.get(i).zip(matcher.as_ref()).map(|(r, matcher)| {
                let mut segs = vec![marker, seg("  ".repeat(r.depth), St::default())];
                match &r.kind {
                    RowKind::Dir(name) => segs.push(seg(name, fg(Color::Blue).bold())),
                    RowKind::File {
                        name,
                        first,
                        count,
                        open,
                        ..
                    } => {
                        let fold = match (*count > 1, *open) {
                            (false, _) => "  ",
                            (true, true) => "▾ ",
                            (true, false) => "▸ ",
                        };
                        segs.push(seg(fold, fg(DIM)));
                        segs.push(seg(name, St::default()));
                        if *count > 1 {
                            segs.push(seg(format!(" ({count})"), fg(DIM)));
                        }
                        // The first match beside the name, while the matches are folded.
                        if !*open {
                            segs.push(seg("  ", St::default()));
                            segs.extend(hit_segs(&s.text_hits[*first].text, matcher, fg(DIM)));
                        }
                    }
                    RowKind::Match(h) => {
                        let h = &s.text_hits[*h];
                        segs.push(seg(format!("{}: ", h.line), fg(DIM)));
                        segs.extend(hit_segs(&h.text, matcher, St::default()));
                    }
                }
                segs
            }),
            Some(s) => s.hits.get(i).map(|&h| {
                let path = tail_fit(&s.files[h], width.saturating_sub(2));
                let (dir, name) = path
                    .rsplit_once('/')
                    .map_or((String::new(), path.clone()), |(d, n)| {
                        (format!("{d}/"), n.to_string())
                    });
                vec![marker, seg(dir, fg(DIM)), seg(name, St::default())]
            }),
            None => ex.tree.rows.get(i).map(|n| {
                let icon = match (n.dir, n.open) {
                    (true, true) => "▾ ",
                    (true, false) => "▸ ",
                    _ => "  ",
                };
                let st = match (n.ignored, n.dir) {
                    (true, _) => fg(DIM),
                    (false, true) => fg(Color::Blue).bold(),
                    (false, false) => St::default(),
                };
                vec![
                    marker,
                    seg(format!("{}{icon}", "  ".repeat(n.depth)), fg(DIM)),
                    seg(&n.name, st),
                ]
            }),
        };
        let at = top + 1 + y as u16;
        row(out, x, at, width, &segs.unwrap_or_default(), fill)?;
    }
    Ok(())
}

/// The comment box over the text: under the selected lines, or above them when
/// there is no room below, the lines themselves staying in view where they fit.
fn draw_comment_box(
    out: &mut impl Write,
    app: &App,
    c: &crate::app::CommentBox,
    (lo, hi): (usize, usize),
    width: usize,
    text_rows: usize,
) -> io::Result<()> {
    let hint = format!("enter: put in {} input (not sent) · alt-enter: new line · esc: cancel", c.agent);
    let inner = width.saturating_sub(2 * COMMENT_BOX_MARGIN);
    let boxed = c.editor.box_rows(inner, COMMENT_TEXT_ROWS, &hint);
    let n = boxed.len();
    // Screen rows (after the title row) of the first and last selected line, clamped.
    let first = lo.saturating_sub(app.scroll).min(text_rows);
    let last = hi.saturating_sub(app.scroll).min(text_rows.saturating_sub(1));
    let top = if last + 1 + n <= text_rows {
        last + 1
    } else if first >= n {
        first - n
    } else {
        text_rows.saturating_sub(n)
    };
    let on_box = |st: St| st.on(COMMENT_BG);
    for (k, r) in boxed.into_iter().enumerate() {
        let mut segs = vec![seg(" ".repeat(COMMENT_BOX_MARGIN), St::default())];
        segs.extend(r.into_iter().map(|(text, part)| {
            let st = match part {
                Part::Border => on_box(fg(ACCENT)),
                Part::Text => on_box(St::default()),
                Part::Cursor => fg(Color::Black).on(Color::White),
                Part::Hint => on_box(fg(DIM)),
            };
            seg(text, st)
        }));
        let y = usize::from(TAB_BAR_ROWS) + 1 + top + k;
        row(out, 0, y as u16, width, &segs, St::default())?;
    }
    Ok(())
}

fn draw_status(out: &mut impl Write, app: &App, width: usize, y: u16) -> io::Result<()> {
    let bar = St::default().on(BAR_BG);
    let updated = app.updated.map_or_else(
        || "loading…".to_string(),
        |t| format!("updated {}s ago", t.elapsed().as_secs()),
    );
    let mut segs = vec![
        seg(" moaterminal ", fg(Color::Black).on(ACCENT).bold()),
        seg(format!(" {updated} "), fg(DIM)),
        seg(if app.view == View::Repos { " ? help  esc close " } else { " ? help  ctrl+f find  q quit " }, fg(DIM)),
    ];
    if let Some(p) = &app.prompt {
        let (question, typed) = p.text();
        let hint = if matches!(p, Prompt::Remove(..)) { "" } else { "▏ enter ok · esc cancel" };
        let segs = [
            seg(format!(" {question}"), fg(Color::Black).on(ACCENT).bold()),
            seg(format!(" {typed}"), St::default().bold()),
            seg(hint, fg(DIM)),
        ];
        return row(out, 0, y, width, &segs, bar);
    }
    if let Some(f) = &app.find {
        let count = match f.matches.len() {
            0 if f.text.is_empty() => String::new(),
            0 => "  no match".to_string(),
            n => format!("  {}/{n}", f.cur + 1),
        };
        let segs = [
            seg(" find: ", fg(Color::Black).on(ACCENT).bold()),
            seg(format!(" {}", f.text), St::default().bold()),
            seg("▏", fg(ACCENT)),
            seg(count, St::default()),
            seg("   enter ↓ next · ↑ previous · esc close", fg(DIM)),
        ];
        return row(out, 0, y, width, &segs, bar);
    }
    if app.comments_sent > 0 {
        let note = crate::app::comments_note(app.comments_sent, &app.comments_to);
        segs.push(seg(format!(" {note} "), fg(Color::Black).on(Color::Yellow).bold()));
    }
    if let Some((text, is_error)) = &app.message {
        segs.push(seg(
            format!(" {text}"),
            fg(if *is_error { Color::Red } else { Color::Green }),
        ));
    }
    row(out, 0, y, width, &segs, bar)
}

/// Write one screen row of exactly `width` columns: the segments, cut at the edge, then
/// spaces in the fill style. A segment without its own background takes the fill's.
fn row(
    out: &mut impl Write,
    x: u16,
    y: u16,
    width: usize,
    segs: &[Seg],
    fill: St,
) -> io::Result<()> {
    queue!(out, MoveTo(x, y))?;
    let mut used = 0;
    for (text, st) in segs {
        if used >= width {
            break;
        }
        let (s, w) = fit(&clean(text), width - used);
        paint(out, *st, fill)?;
        queue!(out, Print(s))?;
        used += w;
    }
    if used < width {
        paint(out, fill, fill)?;
        queue!(out, Print(" ".repeat(width - used)))?;
    }
    queue!(out, SetAttribute(Attribute::Reset), ResetColor)
}

fn paint(out: &mut impl Write, st: St, fill: St) -> io::Result<()> {
    queue!(out, SetAttribute(Attribute::Reset), ResetColor)?;
    if let Some(c) = st.fg {
        queue!(out, SetForegroundColor(c))?;
    }
    if let Some(c) = st.bg.or(fill.bg) {
        queue!(out, SetBackgroundColor(c))?;
    }
    if st.bold {
        queue!(out, SetAttribute(Attribute::Bold))?;
    }
    Ok(())
}

fn char_width(c: char) -> usize {
    c.width().unwrap_or(0)
}

pub fn text_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Printable text: tabs expanded and control characters replaced, so widths are predictable
/// and file content can never send escape sequences to the terminal.
/// A text hit's line in style `base`, with the matches of `text` highlighted (smart case,
/// as git grep searched).
fn hit_segs(line: &str, matcher: &crate::grep::Matcher, base: St) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut at = 0;
    for (a, b) in matcher.ranges(line) {
        out.push(seg(&line[at..a], base));
        out.push(seg(&line[a..b], MATCH_ST));
        at = b;
    }
    out.push(seg(&line[at..], base));
    out
}

fn tok_style(tok: Tok) -> St {
    match tok {
        Tok::Plain => St::default(),
        Tok::Comment => fg(DIM),
        Tok::Str => fg(Color::Green),
        Tok::Number => fg(Color::Yellow),
        Tok::Keyword => fg(Color::Magenta),
        Tok::Type => fg(Color::Cyan),
        Tok::Key => fg(Color::Blue),
    }
}

/// The text segments of line `i` with what the find bar found on it marked, the current
/// match stronger.
fn found_marks(app: &App, i: usize, raw: &str, text: Vec<Seg>) -> Vec<Seg> {
    let Some(f) = &app.find else {
        return text;
    };
    let on = crate::find::on_line(&f.matches, i);
    if on.is_empty() {
        return text;
    }
    let shown = clean(raw);
    let marks: Vec<(usize, usize, St)> = f.matches[on.clone()]
        .iter()
        .zip(on)
        .map(|(m, k)| {
            let (a, b) = crate::find::columns(&shown, m.start, m.end);
            let st = if k == f.cur {
                fg(Color::Black).on(FIND_CUR_BG).bold()
            } else {
                St::default().on(FIND_BG)
            };
            (a.saturating_sub(app.hscroll), b.saturating_sub(app.hscroll), st)
        })
        .filter(|(_, b, _)| *b > 0)
        .collect();
    if marks.is_empty() {
        return text;
    }
    mark_cols(text, &marks)
}

/// `segs` with the columns of each mark `(from, to, style)` drawn in the mark's style;
/// a mark keeps the text's colour unless it sets its own.
fn mark_cols(segs: Vec<Seg>, marks: &[(usize, usize, St)]) -> Vec<Seg> {
    let mut out: Vec<Seg> = Vec::new();
    let mut col = 0;
    for (text, st) in segs {
        for c in text.chars() {
            let style = match marks.iter().find(|(a, b, _)| (*a..*b).contains(&col)) {
                Some((_, _, m)) => St {
                    fg: m.fg.or(st.fg),
                    bg: m.bg,
                    bold: m.bold || st.bold,
                },
                None => st,
            };
            match out.last_mut() {
                Some((t, s)) if *s == style => t.push(c),
                _ => out.push((c.to_string(), style)),
            }
            col += char_width(c);
        }
    }
    out
}

/// Coloured pieces of one line as segments, with the first `cols` columns scrolled away.
fn colored_segs(pieces: &[(String, Tok)], cols: usize) -> Vec<Seg> {
    let mut left = cols;
    let mut out = Vec::new();
    for (text, tok) in pieces {
        let text = clean(text);
        let width = text_width(&text);
        if left >= width {
            left -= width;
            continue;
        }
        out.push(seg(skip_cols(&text, left), tok_style(*tok)));
        left = 0;
    }
    out
}

pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str(TAB),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// The longest prefix of `s` that fits in `max` columns, and its width.
fn fit(s: &str, max: usize) -> (String, usize) {
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = char_width(c);
        if w + cw > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    (out, w)
}

/// `s` without its first `cols` columns, for horizontal scroll.
fn skip_cols(s: &str, cols: usize) -> String {
    let mut w = 0;
    for (i, c) in s.char_indices() {
        if w >= cols {
            return s[i..].to_string();
        }
        w += char_width(c);
    }
    String::new()
}

/// `s` cut from the left to fit `max` columns, with `…` marking the cut.
fn tail_fit(s: &str, max: usize) -> String {
    if text_width(s) <= max {
        return s.to_string();
    }
    let mut tail = Vec::new();
    let mut w = 1;
    for c in s.chars().rev() {
        if w + char_width(c) > max {
            break;
        }
        w += char_width(c);
        tail.push(c);
    }
    std::iter::once('…').chain(tail.into_iter().rev()).collect()
}

fn pad(s: &str, width: usize) -> String {
    format!("{s}{}", " ".repeat(width.saturating_sub(text_width(s))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::CheckoutRow;

    #[test]
    fn a_gone_worktree_row_is_dimmed_and_the_shown_one_is_marked() {
        let row = |current, gone| CheckoutHit {
            row: CheckoutRow {
                root: "/r/.claude/worktrees/w".into(),
                label: "w".into(),
                rel: ".claude/worktrees/w".into(),
                current,
                gone,
            },
            label_marks: Vec::new(),
            rel_marks: Vec::new(),
        };
        let text = |segs: &[Seg]| segs.iter().map(|(t, _)| t.as_str()).collect::<String>();
        let gone = checkout_segs(&row(false, true), false);
        assert!(text(&gone).contains("gone"), "{}", text(&gone));
        assert!(gone.iter().all(|(t, st)| t.trim().is_empty() || st.fg == Some(DIM)), "{gone:?}");
        let shown = checkout_segs(&row(true, false), true);
        assert!(text(&shown).starts_with("▌● w"), "{}", text(&shown));
        assert!(shown.iter().any(|(t, st)| t == "w" && st.fg != Some(DIM)), "{shown:?}");
        let other = checkout_segs(&row(false, false), false);
        assert_eq!(text(&other), "   w  .claude/worktrees/w");
        // The letters the filter matched stand out, the text stays the same.
        let mut hit = row(false, false);
        hit.rel_marks = vec![1, 2];
        let segs = checkout_segs(&hit, false);
        assert_eq!(text(&segs), "   w  .claude/worktrees/w");
        assert!(segs.iter().any(|(t, st)| t == "cl" && *st == MATCH_ST), "{segs:?}");
    }

    #[test]
    fn many_tabs_leave_the_tree_and_expand_buttons_in_place() {
        const NARROW: usize = 40;
        let mut app = App::new(crate::herdr::Herdr::from_env(), View::Diff);
        for i in 0..10 {
            app.tabs.pin(std::path::Path::new(&format!("/f{i}.rs")), None);
        }
        let mut out = Vec::new();
        draw_tab_bar(&mut out, &app, NARROW).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(TREE_BUTTON) && text.contains(EXPAND_BUTTON), "{text}");
    }

    #[test]
    fn the_help_scrolled_to_its_end_shows_its_last_line() {
        const SHORT_ROWS: usize = 5;
        let mut app = App::new(crate::herdr::Herdr::from_env(), View::Diff);
        app.diff_rows = SHORT_ROWS;
        app.help_scroll = help_max_scroll(&app);
        let mut out = Vec::new();
        draw_help(&mut out, &app, 100, help_rows(&app) + 1).unwrap();
        let text = String::from_utf8(out).unwrap();
        let last = DIFF_HELP[DIFF_HELP.len() - 1].1;
        assert!(text.contains(last), "{text}");
        assert!(!text.contains(DIFF_HELP[0].1), "{text}");
    }

    #[test]
    fn clean_removes_escapes_and_expands_tabs() {
        assert_eq!(clean("a\tb\x1b[31mc"), "a    b [31mc");
    }

    #[test]
    fn fit_respects_wide_chars() {
        assert_eq!(fit("ab日本", 4), ("ab日".to_string(), 4));
        assert_eq!(fit("ab日本", 3), ("ab".to_string(), 2));
    }

    #[test]
    fn marks_restyle_their_columns_and_keep_the_text() {
        let found = St::default().on(FIND_BG);
        let segs = vec![seg("ab", fg(Color::Red)), seg("日c", St::default())];
        let out = mark_cols(segs, &[(1, 4, found)]);
        let red_found = St {
            fg: Some(Color::Red),
            bg: Some(FIND_BG),
            bold: false,
        };
        assert_eq!(
            out,
            [
                seg("a", fg(Color::Red)),
                seg("b", red_found),
                seg("日", found),
                seg("c", St::default()),
            ]
        );
    }

    #[test]
    fn colored_segs_scroll_across_pieces() {
        let pieces = [
            ("let".to_string(), Tok::Keyword),
            (" x = ".to_string(), Tok::Plain),
            ("\"s\"".to_string(), Tok::Str),
        ];
        let texts: Vec<String> = colored_segs(&pieces, 5).into_iter().map(|s| s.0).collect();
        assert_eq!(texts, [" = ", "\"s\""]);
    }

    #[test]
    fn the_buttons_sit_at_the_right_end_of_the_tab_bar() {
        let w = 60;
        let expand = w - EXPAND_BUTTON.width();
        let tree = expand - TREE_BUTTON.width();
        assert_eq!(bar_button(w - 1, w), Some(Button::Expand));
        assert_eq!(bar_button(expand, w), Some(Button::Expand));
        assert_eq!(bar_button(expand - 1, w), Some(Button::Tree));
        assert_eq!(bar_button(tree, w), Some(Button::Tree));
        assert_eq!(bar_button(tree - 1, w), None);
        assert_eq!(tabs_width(w), tree);
    }

    #[test]
    fn skip_and_tail() {
        assert_eq!(skip_cols("abcdef", 2), "cdef");
        assert_eq!(skip_cols("abc", 9), "");
        assert_eq!(tail_fit("src/lib/mod.rs", 8), "…/mod.rs");
        assert_eq!(tail_fit("a.rs", 8), "a.rs");
        assert_eq!(pad("ab", 4), "ab  ");
    }

    #[test]
    fn row_is_exactly_the_width() {
        let mut buf = Vec::new();
        row(
            &mut buf,
            0,
            0,
            6,
            &[seg("abcdefgh", St::default())],
            St::default(),
        )
        .unwrap();
        let printed = String::from_utf8_lossy(&buf);
        assert!(
            printed.contains("abcdef") && !printed.contains("abcdefg"),
            "{printed}"
        );
    }
}
