//! moater-quote: quote text from an agent pane, add a comment, and put both into the
//! agent's input box. It types into the target pane only when you press Enter on the
//! comment, and it never presses Enter there: you read the message and submit it yourself.
//!
//! herdr starts it through `herdr/quote.sh`, which sets:
//!   MOATER_QUOTE_TARGET     the agent pane id to read from and type into (required)
//!   MOATER_QUOTE_SELECTION  a file with text you selected in herdr (optional; skips the picker)

mod editor;
mod files;
mod quote;
mod send;

use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crossterm::cursor::{self, MoveTo};
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{self, BeginSynchronizedUpdate, EndSynchronizedUpdate};
use crossterm::{execute, queue};
use unicode_width::UnicodeWidthChar;

use editor::{BoxRow, EditKey, Editor, Part};
use quote::Pos;

/// Lines of the agent's recent output the picker offers.
const READ_LINES: &str = "2000";
/// Rows that are not content: the title row and the key bar.
const CHROME_ROWS: usize = 2;
/// Columns before the text of a picker row: the cursor-line marker.
const GUTTER: usize = 1;
/// Lines one mouse wheel step scrolls.
const WHEEL_LINES: usize = 3;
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
const ACCENT: Color = Color::Cyan;
/// Background of the comment box, a little lighter than the pane.
const BOX_BG: Color = Color::Rgb { r: 40, g: 46, b: 58 };
/// Text rows the comment box shows before it scrolls.
const COMMENT_ROWS: usize = 4;
const DIM: Color = Color::DarkGrey;

#[derive(Debug, Clone, Copy, Default)]
struct St {
    fg: Option<Color>,
    bg: Option<Color>,
    bold: bool,
    reverse: bool,
}

type Seg = (String, St);

fn fg(c: Color) -> St {
    St {
        fg: Some(c),
        ..St::default()
    }
}

enum Mode {
    Pick,
    Comment,
    /// The file picker: paths from the agent output that exist on disk.
    Files,
}

/// A file the picker offers: where it is, how to show it, and the line written after it.
struct FileItem {
    path: PathBuf,
    shown: String,
    line: Option<u32>,
}

struct App {
    target: String,
    lines: Vec<String>,
    cursor: Pos,
    anchor: Option<Pos>,
    /// First picker line on screen.
    top: usize,
    /// The left button is down and dragging a selection.
    dragging: bool,
    /// The quote; set when the picker is done, or at start from a herdr selection.
    quote: Vec<String>,
    comment: Editor,
    files: Vec<FileItem>,
    file_sel: usize,
    mode: Mode,
    /// Content rows on screen, set before each draw.
    rows: usize,
}

enum Step {
    Stay,
    Cancel,
    Send,
    Open,
}

impl App {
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

    fn show_cursor(&mut self) {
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

    fn on_key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return Step::Cancel;
        }
        match self.mode {
            Mode::Pick => self.pick_key(k, ctrl),
            Mode::Comment => self.comment_key(k),
            Mode::Files => self.files_key(k),
        }
    }

    fn files_key(&mut self, k: KeyEvent) -> Step {
        let last = self.files.len().saturating_sub(1);
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => return Step::Cancel,
            KeyCode::Char('j') | KeyCode::Down => self.file_sel = (self.file_sel + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => self.file_sel = self.file_sel.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.file_sel = 0,
            KeyCode::Char('G') | KeyCode::End => self.file_sel = last,
            KeyCode::Enter if !self.files.is_empty() => return Step::Open,
            _ => {}
        }
        if self.file_sel < self.top {
            self.top = self.file_sel;
        } else if self.file_sel >= self.top + self.rows {
            self.top = self.file_sel + 1 - self.rows;
        }
        Step::Stay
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

    fn on_mouse(&mut self, m: MouseEvent) -> Step {
        match (&self.mode, m.kind) {
            (Mode::Files, MouseEventKind::ScrollDown) => {
                self.top = (self.top + WHEEL_LINES).min(self.files.len().saturating_sub(self.rows))
            }
            (Mode::Files, MouseEventKind::ScrollUp) => {
                self.top = self.top.saturating_sub(WHEEL_LINES)
            }
            // One click on a path opens it.
            (Mode::Files, MouseEventKind::Down(MouseButton::Left)) => {
                let row = usize::from(m.row).checked_sub(1).filter(|r| *r < self.rows);
                if let Some(i) = row.map(|r| self.top + r).filter(|i| *i < self.files.len()) {
                    self.file_sel = i;
                    return Step::Open;
                }
            }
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

fn main() {
    if std::env::args().nth(1).is_some() {
        println!(
            "moater-quote: quote agent output into the agent's input. Start it with ctrl+b a in herdr."
        );
        return;
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));
    let result = run();
    restore_terminal();
    if let Err(e) = result {
        eprintln!("moater-quote: {e}");
        // The overlay closes when this exits; keep the error on screen long enough to read.
        std::thread::sleep(std::time::Duration::from_secs(3));
        std::process::exit(1);
    }
}

fn herdr_bin() -> String {
    std::env::var("HERDR_BIN_PATH")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "herdr".into())
}

fn herdr(args: &[&str]) -> Result<String, String> {
    let out = Command::new(herdr_bin())
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run herdr: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "herdr {} failed: {}",
            args[..2].join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn run() -> Result<(), String> {
    let target = std::env::var("MOATER_QUOTE_TARGET").map_err(|_| "MOATER_QUOTE_TARGET is not set")?;
    if target.is_empty()
        || !target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == ':')
    {
        return Err(format!("bad target pane id {target:?}"));
    }
    let selected = std::env::var("MOATER_QUOTE_SELECTION")
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| quote::dedent(&quote::lines(&t)))
        .filter(|q| !q.is_empty());
    let files_mode = std::env::var("MOATER_QUOTE_MODE").is_ok_and(|m| m == "files");
    let (lines, mode) = match &selected {
        Some(_) if !files_mode => (Vec::new(), Mode::Comment),
        _ => {
            let text = herdr(&[
                "pane", "read", &target, "--source", "recent", "--lines", READ_LINES,
            ])?;
            let mode = if files_mode { Mode::Files } else { Mode::Pick };
            (quote::lines(&text), mode)
        }
    };
    let files = if files_mode {
        let cwd = pane_field(&pane_info(&target)?, "cwd");
        find_files(&lines, Path::new(&cwd))
    } else {
        Vec::new()
    };
    let last = lines.len().saturating_sub(1);
    let mut app = App {
        target,
        lines,
        cursor: Pos { line: last, col: 0 },
        anchor: None,
        top: 0,
        dragging: false,
        quote: selected.unwrap_or_default(),
        comment: Editor::default(),
        files,
        file_sel: 0,
        mode,
        rows: 1,
    };

    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    let mut out = BufWriter::new(io::stdout());
    execute!(
        out,
        terminal::EnterAlternateScreen,
        cursor::Hide,
        EnableMouseCapture,
        EnableBracketedPaste
    )
    .map_err(|e| e.to_string())?;
    let (_, h) = terminal::size().map_err(|e| e.to_string())?;
    app.rows = usize::from(h).saturating_sub(CHROME_ROWS).max(1);
    if !matches!(app.mode, Mode::Files) {
        app.show_cursor();
    }
    loop {
        let (w, h) = terminal::size().map_err(|e| e.to_string())?;
        app.rows = usize::from(h).saturating_sub(CHROME_ROWS).max(1);
        draw(&mut out, &app, usize::from(w), usize::from(h)).map_err(|e| e.to_string())?;
        let step = match event::read().map_err(|e| e.to_string())? {
            Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
            Event::Mouse(m) => app.on_mouse(m),
            Event::Paste(text) if matches!(app.mode, Mode::Comment) => {
                app.comment.insert(&quote::sanitize(&text));
                Step::Stay
            }
            _ => Step::Stay,
        };
        match step {
            Step::Stay => {}
            Step::Cancel => return Ok(()),
            Step::Send => return send(&app),
            Step::Open => return open_in_diff(&app),
        }
    }
}

fn pane_info(pane: &str) -> Result<serde_json::Value, String> {
    serde_json::from_str(&herdr(&["pane", "get", pane])?)
        .map_err(|e| format!("herdr pane get: bad JSON: {e}"))
}

fn pane_field(info: &serde_json::Value, key: &str) -> String {
    info.pointer(&format!("/result/pane/{key}"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Most files the picker lists.
const MAX_FILES: usize = 200;

/// The path candidates in `lines` that are files on disk, newest first. A relative path is
/// tried against the pane's directory, then against its git repo root.
fn find_files(lines: &[String], cwd: &Path) -> Vec<FileItem> {
    let root = Command::new("git")
        .args(["-C", &cwd.to_string_lossy(), "rev-parse", "--show-toplevel"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()));
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let mut out: Vec<FileItem> = Vec::new();
    for c in files::candidates(lines) {
        let tries: Vec<PathBuf> = if let (Some(rest), Some(h)) = (c.path.strip_prefix("~/"), &home) {
            vec![h.join(rest)]
        } else if c.path.starts_with('/') {
            vec![PathBuf::from(&c.path)]
        } else {
            std::iter::once(cwd.join(&c.path)).chain(root.iter().map(|r| r.join(&c.path))).collect()
        };
        let Some(path) = tries.into_iter().find(|p| p.is_file()).and_then(|p| p.canonicalize().ok()) else {
            continue;
        };
        if out.iter().any(|f| f.path == path) {
            continue;
        }
        let base = root.as_deref().unwrap_or(cwd);
        let shown = path.strip_prefix(base).map_or_else(|_| path.display().to_string(), |r| r.display().to_string());
        out.push(FileItem { path, shown, line: c.line });
        if out.len() == MAX_FILES {
            break;
        }
    }
    out
}

/// Where moater pane `pane_id` looks for a file to show. Keep in step with
/// `open_request_path` in src/herdr.rs, which moater reads.
fn open_request_path(pane_id: &str) -> Option<PathBuf> {
    let base = std::env::var("XDG_STATE_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var("HOME").ok().map(|h| Path::new(&h).join(".local/state")))?;
    Some(base.join("moater").join(format!("open-{}", pane_id.replace(':', "_"))))
}

/// Ask the moater pane of the target's tab to show the selected file, and open that pane
/// first when the tab has none. The request file is written whole, then renamed into place,
/// so moater never reads half of it.
fn open_in_diff(app: &App) -> Result<(), String> {
    let item = &app.files[app.file_sel];
    let info = pane_info(&app.target)?;
    let tab = pane_field(&info, "tab_id");
    let list: serde_json::Value = serde_json::from_str(&herdr(&["pane", "list"])?)
        .map_err(|e| format!("herdr pane list: bad JSON: {e}"))?;
    let existing = list
        .pointer("/result/panes")
        .and_then(|p| p.as_array())
        .into_iter()
        .flatten()
        .find(|p| p["label"] == "moater" && p["tab_id"] == tab.as_str())
        .and_then(|p| p["pane_id"].as_str())
        .map(str::to_string);
    let pane = match existing {
        Some(id) => id,
        None => {
            let plugin = std::env::var("MOATER_QUOTE_PLUGIN").map_err(|_| "MOATER_QUOTE_PLUGIN is not set")?;
            let cwd = pane_field(&info, "cwd");
            let opened: serde_json::Value = serde_json::from_str(&herdr(&[
                "plugin", "pane", "open", "--plugin", &plugin, "--entrypoint", "viewer",
                "--placement", "split", "--direction", "right", "--no-focus",
                "--target-pane", &app.target, "--cwd", &cwd,
            ])?)
            .map_err(|e| format!("herdr plugin pane open: bad JSON: {e}"))?;
            opened
                .pointer("/result/plugin_pane/pane/pane_id")
                .and_then(|v| v.as_str())
                .ok_or("herdr plugin pane open: no pane id")?
                .to_string()
        }
    };
    let file = open_request_path(&pane).ok_or("no HOME to put the open request in")?;
    let dir = file.parent().ok_or("bad request path")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let line = item.line.map_or(String::new(), |n| n.to_string());
    let tmp = file.with_extension("tmp");
    std::fs::write(&tmp, format!("{}\n{line}\n", item.path.display()))
        .and_then(|()| std::fs::rename(&tmp, &file))
        .map_err(|e| format!("{}: {e}", file.display()))
}

fn send(app: &App) -> Result<(), String> {
    send::send(&herdr_bin(), &app.target, None, &app.quote, &app.comment.text()).map_err(|e| e.message)
}

fn draw(out: &mut impl Write, app: &App, w: usize, h: usize) -> io::Result<()> {
    queue!(out, BeginSynchronizedUpdate)?;
    let body = h.saturating_sub(CHROME_ROWS);
    let (title, keys) = match app.mode {
        Mode::Pick => (
            format!(" moater-quote · select text from {}", app.target),
            " drag with the mouse, or: hjkl w b move  v mark  enter quote  esc cancel ",
        ),
        Mode::Comment => (
            " moater-quote · your comment".to_string(),
            " type your comment in the box ",
        ),
        Mode::Files => (
            format!(" moater-quote · files in the output of {} ({})", app.target, app.files.len()),
            " click or enter: show in the moater pane  j k move  esc cancel ",
        ),
    };
    let title_st = St {
        bold: true,
        ..fg(ACCENT)
    };
    line(out, 0, w, &[(title, title_st)], None)?;
    let rows = match app.mode {
        Mode::Pick => pick_rows(app, body),
        Mode::Comment => comment_rows(app, w, body),
        Mode::Files => file_rows(app, body),
    };
    for y in 0..body {
        let segs = rows.get(y).map_or(&[][..], |r| &r[..]);
        line(out, 1 + y, w, segs, None)?;
    }
    line(
        out,
        h.saturating_sub(1),
        w,
        &[(keys.to_string(), fg(DIM))],
        Some(BAR_BG),
    )?;
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

fn pick_rows(app: &App, body: usize) -> Vec<Vec<Seg>> {
    let sel = app.anchor.map(|a| quote::ordered(a, app.cursor));
    (app.top..(app.top + body).min(app.lines.len()))
        .map(|i| {
            let mark = if i == app.cursor.line { "▌" } else { " " };
            let mut segs = vec![(mark.to_string(), fg(ACCENT))];
            let chars: Vec<char> = app.lines[i].chars().collect();
            // An empty cursor line still shows the cursor as one cell.
            let n = chars.len().max(usize::from(i == app.cursor.line));
            for (j, c) in (0..n).map(|j| (j, chars.get(j).copied().unwrap_or(' '))) {
                let here = Pos { line: i, col: j };
                let selected = sel.is_some_and(|(lo, hi)| lo <= here && here <= hi);
                let st = St {
                    bg: selected.then_some(SEL_BG),
                    reverse: here == app.cursor,
                    ..St::default()
                };
                segs.push((c.to_string(), st));
            }
            segs
        })
        .collect()
}

fn file_rows(app: &App, body: usize) -> Vec<Vec<Seg>> {
    if app.files.is_empty() {
        return vec![vec![(" no existing file paths in the agent output".into(), fg(DIM))]];
    }
    (app.top..(app.top + body).min(app.files.len()))
        .map(|i| {
            let f = &app.files[i];
            let selected = i == app.file_sel;
            let st = St {
                bg: selected.then_some(SEL_BG),
                ..St::default()
            };
            let mut segs = vec![
                ((if selected { "▌" } else { " " }).to_string(), fg(ACCENT)),
                (f.shown.clone(), st),
            ];
            if let Some(n) = f.line {
                segs.push((format!(":{n}"), St { bg: st.bg, ..fg(DIM) }));
            }
            segs
        })
        .collect()
}

/// Comment box rows as screen segments, one column in from the left edge.
fn box_segs(rows: Vec<BoxRow>) -> Vec<Vec<Seg>> {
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
        (pick_rows(app, body), screen(a.line), screen(b.line))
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
fn line(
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

fn restore_terminal() {
    let _ = terminal::disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        DisableMouseCapture,
        terminal::LeaveAlternateScreen,
        cursor::Show
    );
}
