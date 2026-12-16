//! Drawing. Every frame rewrites each row in full inside a synchronized update, so there
//! is no flicker and no stale text.

use std::io::{self, Write};

use crossterm::cursor::MoveTo;
use crossterm::queue;
use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use unicode_width::UnicodeWidthChar;

use crate::app::{App, EXPLORER_HEAD_ROWS, Focus, Mode};
use crate::diff::Kind;
use crate::editor::Part;
use crate::highlight::Tok;

const TAB: &str = "    ";
const LEFT_PCT: usize = 35;
const LEFT_MIN: usize = 28;
const LEFT_MAX: usize = 64;
/// The repo list takes at most this share of the left column, so the file list stays visible.
const REPOS_MAX_PCT: usize = 40;
const REPOS_MIN_ROWS: usize = 3;
const LINE_NO_WIDTH: usize = 5;
/// Columns left free on each side of the comment box.
const COMMENT_BOX_MARGIN: usize = 1;
/// Text rows the comment box shows before it scrolls.
const COMMENT_TEXT_ROWS: usize = 4;
/// Background of the comment box, a little lighter than the pane.
const COMMENT_BG: Color = Color::Rgb { r: 40, g: 46, b: 58 };
/// Columns of a right-side row before its text: two line numbers and their spaces.
pub const GUTTER: usize = 2 * LINE_NO_WIDTH + 2;
/// Rows that are not diff text: the diff title row and the status bar.
const DIFF_CHROME_ROWS: u16 = 2;
const MIN_WIDTH: u16 = 20;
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
const ACCENT: Color = Color::Cyan;

const HELP: [(&str, &str); 28] = [
    ("t", "switch between the diff and the Explorer"),
    ("explorer: / ", "search file names (esc closes, enter opens)"),
    ("explorer: enter l h", "open a folder or file (focus stays) / close a folder"),
    ("explorer: click", "open a folder or show a file; wheel scrolls"),
    ("explorer: [ ] x", "previous / next open file, close it; click a tab"),
    ("esc", "explorer: back to the tree; diff: close a shown file"),
    ("v j k c / drag", "select lines, then comment: goes to the agent input"),
    ("click a line number", "comment on that line (shift+drag selects text)"),
    ("", ""),
    ("tab / shift-tab", "focus next / previous panel"),
    ("enter", "repos -> files -> diff"),
    ("enter on an agent", "go to that agent's pane in herdr"),
    ("j k / arrows", "move selection, or scroll in the diff"),
    ("[ ]", "previous / next file"),
    ("ctrl-d ctrl-u", "diff half page down / up"),
    ("space b / pgdn pgup", "diff page down / up"),
    ("g G", "diff top / bottom"),
    ("n N", "next / previous hunk"),
    ("h l / arrows", "scroll the diff sideways"),
    ("f", "toggle whole file / hunks only"),
    ("z", "zoom: hide the left column"),
    ("w", "scope: this repo -> tab -> workspace -> all"),
    ("e", "open the file in $MOATER_EDITOR in a split"),
    ("r", "refresh now"),
    ("?", "this help (any key closes)"),
    ("q / ctrl-c", "quit"),
    ("", ""),
    (
        "safety",
        "never stages or commits; types only a comment you send, no Enter",
    ),
];

#[derive(Debug, Clone, Copy, Default)]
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

pub fn diff_rows(height: u16) -> usize {
    usize::from(height.saturating_sub(DIFF_CHROME_ROWS))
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
        let left = left_width(app, w);
        let right_x = if left > 0 { left + 1 } else { 0 };
        if left > 0 {
            draw_left(out, app, left, body)?;
            for y in 0..body {
                queue!(
                    out,
                    MoveTo(left as u16, y as u16),
                    SetForegroundColor(DIM),
                    Print('│'),
                    ResetColor
                )?;
            }
        }
        draw_right(out, app, right_x as u16, w - right_x, body)?;
        draw_status(out, app, w, height - 1)?;
    }
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

/// Width of the left column; 0 when zoomed.
pub fn left_width(app: &App, w: usize) -> usize {
    if app.zoom {
        0
    } else {
        (w * LEFT_PCT / 100).clamp(LEFT_MIN, LEFT_MAX).min(w / 2)
    }
}

/// Rows of the Explorer list for a terminal `height` rows high.
pub fn explorer_rows(height: u16) -> usize {
    usize::from(height).saturating_sub(1 + EXPLORER_HEAD_ROWS)
}

fn draw_explorer(out: &mut impl Write, app: &App, width: usize, rows: usize) -> io::Result<()> {
    let Some(ex) = &app.explorer else {
        return Ok(());
    };
    let focused = app.focus == Focus::Files;
    let root = ex.tree.root.file_name().map_or_else(|| ex.tree.root.display().to_string(), |n| n.to_string_lossy().into_owned());
    row(out, 0, 0, width, &[seg(format!(" Explorer · {root}"), title_style(focused))], St::default())?;
    let search_line = match &ex.search {
        Some(s) => vec![
            seg(" / ", fg(ACCENT).bold()),
            seg(&s.query, St::default()),
            seg("▏", fg(ACCENT)),
            seg(format!("  {} files", s.hits.len()), fg(DIM)),
        ],
        None => vec![seg(" / search   t diff   ? keys", fg(DIM))],
    };
    row(out, 0, 1, width, &search_line, St::default())?;
    let list_rows = rows.saturating_sub(EXPLORER_HEAD_ROWS);
    let sel = ex.list_sel();
    let offset = ex.top;
    for y in 0..list_rows {
        let i = offset + y;
        let selected = i == sel;
        let fill = if selected && focused { St::default().on(SEL_BG) } else { St::default() };
        let marker = seg(if selected { "▌" } else { " " }, fg(ACCENT));
        let segs = match &ex.search {
            Some(s) => s.hits.get(i).map(|&h| {
                let path = tail_fit(&s.files[h], width.saturating_sub(2));
                let (dir, name) = path.rsplit_once('/').map_or((String::new(), path.clone()), |(d, n)| (format!("{d}/"), n.to_string()));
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
                vec![marker, seg(format!("{}{icon}", "  ".repeat(n.depth)), fg(DIM)), seg(&n.name, st)]
            }),
        };
        row(out, 0, (EXPLORER_HEAD_ROWS + y) as u16, width, &segs.unwrap_or_default(), fill)?;
    }
    Ok(())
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

fn draw_left(out: &mut impl Write, app: &App, width: usize, rows: usize) -> io::Result<()> {
    if app.mode == Mode::Explorer {
        return draw_explorer(out, app, width, rows);
    }
    let repos_focused = app.focus == Focus::Repos;
    let mut lines: Vec<(Vec<Seg>, St)> = Vec::new();
    let mut sel_line = 0;
    for (i, r) in app.repos.iter().enumerate() {
        let selected = i == app.repo_sel;
        if selected {
            sel_line = lines.len();
        }
        let (added, removed) = r.totals();
        let fill = if selected && repos_focused && app.agent_sel.is_none() {
            St::default().on(SEL_BG)
        } else {
            St::default()
        };
        lines.push((
            vec![
                seg(if selected { "▌" } else { " " }, fg(ACCENT)),
                seg(&r.name, St::default().bold()),
                seg(format!(" {} ", r.branch), fg(Color::Magenta)),
                seg(format!("{}f ", r.files.len()), fg(DIM)),
                seg(format!("+{added}"), fg(Color::Green)),
                seg(format!(" -{removed}"), fg(Color::Red)),
            ],
            fill,
        ));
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
            let fill = if on_agent && repos_focused {
                St::default().on(SEL_BG)
            } else {
                St::default()
            };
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

    let repo_rows = lines
        .len()
        .min((rows * REPOS_MAX_PCT / 100).max(REPOS_MIN_ROWS))
        .min(rows.saturating_sub(2));
    let scope = app.scope.label();
    row(
        out,
        0,
        0,
        width,
        &[seg(
            format!(" Repos ({}) · {scope}", app.repos.len()),
            title_style(repos_focused),
        )],
        St::default(),
    )?;
    let offset = (sel_line + 1).saturating_sub(repo_rows);
    for y in 0..repo_rows {
        let (segs, fill) = lines
            .get(offset + y)
            .map_or((&[][..], St::default()), |(s, f)| (&s[..], *f));
        row(out, 0, (1 + y) as u16, width, segs, fill)?;
    }

    let files_y = 1 + repo_rows;
    let file_rows = rows.saturating_sub(files_y + 1);
    let files = app.repo().map_or(&[][..], |r| &r.files[..]);
    let files_focused = app.focus == Focus::Files;
    row(
        out,
        0,
        files_y as u16,
        width,
        &[seg(
            format!(" Files ({}) vs HEAD", files.len()),
            title_style(files_focused),
        )],
        St::default(),
    )?;
    let offset = (app.file_sel + 1).saturating_sub(file_rows);
    for y in 0..file_rows {
        let i = offset + y;
        let Some(f) = files.get(i) else {
            row(out, 0, (files_y + 1 + y) as u16, width, &[], St::default())?;
            continue;
        };
        let selected = i == app.file_sel;
        let fill = if selected && files_focused {
            St::default().on(SEL_BG)
        } else {
            St::default()
        };
        let letter_st = match f.letter() {
            'A' | '?' => fg(Color::Green),
            'D' => fg(Color::Red),
            'R' | 'C' => fg(ACCENT),
            _ => fg(Color::Yellow),
        };
        let (plus, minus) = match (f.added, f.removed) {
            (Some(a), Some(r)) => (format!("+{a}"), format!(" -{r}")),
            _ => ("bin".to_string(), String::new()),
        };
        let counts_w = plus.len() + minus.len();
        // Marker, letter and a space before the path, a space before the counts.
        let path_w = width.saturating_sub(3 + counts_w + 1);
        let path = pad(&tail_fit(&f.path, path_w), path_w);
        let segs = [
            seg(if selected { "▌" } else { " " }, fg(ACCENT)),
            seg(f.letter().to_string(), letter_st),
            seg(" ", St::default()),
            seg(path, St::default()),
            seg(" ", St::default()),
            seg(plus, fg(Color::Green)),
            seg(minus, fg(Color::Red)),
        ];
        row(out, 0, (files_y + 1 + y) as u16, width, &segs, fill)?;
    }
    Ok(())
}

fn draw_right(
    out: &mut impl Write,
    app: &App,
    x: u16,
    width: usize,
    rows: usize,
) -> io::Result<()> {
    let text_rows = rows.saturating_sub(1);
    if app.help {
        row(
            out,
            x,
            0,
            width,
            &[seg(" moaterminal keys", fg(ACCENT).bold())],
            St::default(),
        )?;
        for y in 0..text_rows {
            let segs = HELP.get(y).map(|(k, d)| {
                vec![
                    seg(format!("  {k:<22}"), fg(Color::Yellow)),
                    seg(*d, St::default()),
                ]
            });
            row(
                out,
                x,
                (1 + y) as u16,
                width,
                segs.as_deref().unwrap_or(&[]),
                St::default(),
            )?;
        }
        return Ok(());
    }

    let explorer = app.mode == Mode::Explorer;
    if explorer && app.viewing.is_none() {
        row(out, x, 0, width, &[seg(" File", title_style(app.focus == Focus::Diff))], St::default())?;
        for y in 0..text_rows {
            let segs = if y == 1 {
                vec![seg("  select a file on the left: j k move, enter or click opens, / searches", fg(DIM))]
            } else {
                Vec::new()
            };
            row(out, x, (1 + y) as u16, width, &segs, St::default())?;
        }
        return Ok(());
    }
    let title = if let Some(path) = app.viewing.as_deref().filter(|_| explorer) {
        let focused = app.focus == Focus::Diff;
        let mut segs = Vec::new();
        for s in app.tabs.bar(Some(path), width) {
            // A preview (no `×`) is the shown file not kept open; enter or a click keeps it.
            let st = if s.current {
                fg(Color::Black).on(if focused { ACCENT } else { Color::Grey }).bold()
            } else {
                St::default().on(BAR_BG)
            };
            segs.push(seg(s.label, st));
        }
        segs
    } else if let Some(path) = &app.viewing {
        vec![
            seg(format!(" {}", path.display()), title_style(app.focus == Focus::Diff)),
            seg("  file · esc back to the diff", fg(DIM)),
        ]
    } else {
        let Some(file) = app.file() else {
            let text = match app.repo() {
                Some(r) if r.error.is_none() => "clean: no uncommitted changes",
                Some(_) => "git failed for this repo",
                None => "",
            };
            row(
                out,
                x,
                0,
                width,
                &[seg(" Diff", title_style(app.focus == Focus::Diff))],
                St::default(),
            )?;
            for y in 0..text_rows {
                let segs = if y == 1 {
                    vec![seg(format!("  {text}"), fg(DIM))]
                } else {
                    Vec::new()
                };
                row(out, x, (1 + y) as u16, width, &segs, St::default())?;
            }
            return Ok(());
        };

        let (hunk, hunks) = app.hunk_position();
        let mode = if app.full { "whole file" } else { "hunks" };
        let mut title = vec![seg(
            format!(" {}", file.path),
            title_style(app.focus == Focus::Diff),
        )];
        if let Some(orig) = &file.orig_path {
            title.push(seg(format!(" (from {orig})"), fg(DIM)));
        }
        title.push(seg(format!("  {mode} · hunk {hunk}/{hunks}"), fg(DIM)));
        title
    };
    let mut title = title;
    if app.comment.is_none() && app.selection.is_some() {
        title = vec![seg(" select lines: j k extend · c or enter comment · esc cancel", fg(Color::Black).on(ACCENT).bold())];
    }
    row(out, x, 0, width, &title, St::default())?;

    let sel = app.selection.map(|(a, c)| (a.min(c), a.max(c)));
    for y in 0..text_rows {
        let Some(line) = app.diff.get(app.scroll + y) else {
            row(out, x, (1 + y) as u16, width, &[], St::default())?;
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
        let fill = if selected { St::default().on(SEL_BG) } else { fill };
        let gutter = if selected { fg(ACCENT).on(SEL_BG).bold() } else { fg(DIM) };
        let mut segs = vec![
            seg(format!("{} {} ", num(line.old), num(line.new)), gutter),
            seg(sign, text_st),
        ];
        match app.colored.get(app.scroll + y).filter(|_| app.viewing.is_some()) {
            Some(pieces) => segs.extend(colored_segs(pieces, app.hscroll)),
            None => segs.push(seg(skip_cols(&clean(&line.text), app.hscroll), text_st)),
        }
        row(out, x, (1 + y) as u16, width, &segs, fill)?;
    }
    if let (Some(c), Some((lo, hi))) = (&app.comment, sel) {
        draw_comment_box(out, app, c, (lo, hi), x, width, text_rows)?;
    }
    Ok(())
}

/// The comment box over the right side: under the selected lines, or above them when
/// there is no room below, the lines themselves staying in view where they fit.
fn draw_comment_box(
    out: &mut impl Write,
    app: &App,
    c: &crate::app::CommentBox,
    (lo, hi): (usize, usize),
    x: u16,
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
        row(out, x, (1 + top + k) as u16, width, &segs, St::default())?;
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
        seg(" ? help  q quit ", fg(DIM)),
    ];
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

fn text_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Printable text: tabs expanded and control characters replaced, so widths are predictable
/// and file content can never send escape sequences to the terminal.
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

fn clean(s: &str) -> String {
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
    fn colored_segs_scroll_across_pieces() {
        let pieces = [("let".to_string(), Tok::Keyword), (" x = ".to_string(), Tok::Plain), ("\"s\"".to_string(), Tok::Str)];
        let texts: Vec<String> = colored_segs(&pieces, 5).into_iter().map(|s| s.0).collect();
        assert_eq!(texts, [" = ", "\"s\""]);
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
