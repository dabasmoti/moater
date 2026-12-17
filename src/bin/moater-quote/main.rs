//! moater-quote: popups over an agent pane that put a quote and a comment into the agent's
//! input. It types into the target pane only when you press Enter on the comment, and it
//! never presses Enter there: you read the message and submit it yourself.
//!
//! herdr starts it through `herdr/quote.sh`, which sets:
//!   MOATER_QUOTE_TARGET     the agent pane id to read from and type into (required)
//!   MOATER_QUOTE_MODE       `quote` (default) or `files`
//!   MOATER_QUOTE_SELECTION  a file with the text you selected in herdr (`quote` mode)
//!
//! - `quote`: a text selected in herdr, or else a text Claude copied from its output, is
//!   the quote and only the comment box opens. With neither, the agent's recent output
//!   opens to select text in, then the comment box.
//! - `files`: the file paths in the agent's recent output; Enter opens one in the viewer,
//!   where `v` marks lines and `c` opens the comment box with them as the quote.

mod draw;
mod editor;
mod clip;
mod files;
// The viewer uses the part of the highlighter that moater's file view also uses.
#[allow(dead_code)]
#[path = "../../highlight.rs"]
mod highlight;
mod pick;
mod quote;
mod send;
mod viewer;

use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::terminal;
use crossterm::{cursor, execute};

use editor::{EditKey, Editor};
use viewer::{ViewStep, Viewer};

/// Lines of the agent's recent output the file list and the picker read.
const READ_LINES: &str = "2000";
/// How long a popup waits for a key before it looks again for the longer output and the
/// size. herdr can resize an overlay before this process listens for the resize signal,
/// and a draw at the old size cuts off the bottom rows.
const SIZE_POLL: std::time::Duration = std::time::Duration::from_millis(50);
/// Lines one mouse wheel step scrolls.
const WHEEL_LINES: usize = 3;
/// Most files the `files` list offers.
const MAX_FILES: usize = 200;

/// A file the `files` list offers: where it is, how to show it, and the line written after it.
struct FileItem {
    path: PathBuf,
    shown: String,
    line: Option<u32>,
}

/// The selected row of a list and the first row on screen.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Pick {
    sel: usize,
    top: usize,
}

impl Pick {
    /// Select row `sel` of `len` rows (clamped) and scroll so it is one of `rows` on screen.
    fn set(&mut self, sel: usize, len: usize, rows: usize) {
        self.sel = sel.min(len.saturating_sub(1));
        let rows = rows.max(1);
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + rows {
            self.top = self.sel + 1 - rows;
        }
    }
}

/// The comment popup: what it quotes and the comment typed so far.
struct Comment {
    /// Where the quote is from (`src/a.rs:3-5`); none for a herdr selection.
    header: Option<String>,
    quote: Vec<String>,
    editor: Editor,
}

/// The `files` popups, back to front: the list, the viewer of its pick, the comment box.
struct App {
    target: String,
    items: Vec<FileItem>,
    pick: Pick,
    viewer: Option<Viewer>,
    comment: Option<Comment>,
    /// Screen size, set before each event.
    size: (usize, usize),
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Stay,
    Cancel,
    Send,
}

impl App {
    fn new(target: String, items: Vec<FileItem>) -> Self {
        Self {
            target,
            items,
            pick: Pick::default(),
            viewer: None,
            comment: None,
            size: (1, 1),
        }
    }

    fn list_rows(&self) -> usize {
        draw::list_area(self.size.0, self.size.1).h
    }

    /// Move the list selection to `sel` (clamped).
    fn select(&mut self, sel: usize) {
        let rows = self.list_rows();
        self.pick.set(sel, self.items.len(), rows);
    }

    /// Open the selected list row in the viewer.
    fn open(&mut self) {
        let Some(f) = self.items.get(self.pick.sel) else {
            return;
        };
        let (path, shown, line) = (f.path.clone(), f.shown.clone(), f.line);
        let mut v = Viewer::open(&path, shown);
        let area = draw::viewer_area(self.size.0, self.size.1);
        v.set_size(area.h, area.w.saturating_sub(v.gutter()));
        if let Some(n) = line {
            v.jump(n);
        }
        self.viewer = Some(v);
    }

    fn on_key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            return Step::Cancel;
        }
        if let Some(c) = &mut self.comment {
            match c.editor.on_key(k) {
                EditKey::Edited => {}
                EditKey::Submit => return Step::Send,
                // Back to the viewer.
                EditKey::Cancel => self.comment = None,
            }
            return Step::Stay;
        }
        if let Some(v) = &mut self.viewer {
            let step = v.on_key(k);
            return self.view_step(step);
        }
        self.list_key(k, ctrl)
    }

    fn list_key(&mut self, k: KeyEvent, ctrl: bool) -> Step {
        let sel = self.pick.sel;
        let page = self.list_rows();
        match k.code {
            KeyCode::Esc => return Step::Cancel,
            KeyCode::Enter => self.open(),
            KeyCode::Down => self.select(sel + 1),
            KeyCode::Up => self.select(sel.saturating_sub(1)),
            KeyCode::Char('n' | 'j') if ctrl => self.select(sel + 1),
            KeyCode::Char('p' | 'k') if ctrl => self.select(sel.saturating_sub(1)),
            KeyCode::PageDown => self.select(sel + page),
            KeyCode::PageUp => self.select(sel.saturating_sub(page)),
            KeyCode::Char('q') => return Step::Cancel,
            KeyCode::Char('j') => self.select(sel + 1),
            KeyCode::Char('k') => self.select(sel.saturating_sub(1)),
            KeyCode::Char('g') | KeyCode::Home => self.select(0),
            KeyCode::Char('G') | KeyCode::End => self.select(usize::MAX),
            _ => {}
        }
        Step::Stay
    }

    fn on_paste(&mut self, text: &str) {
        if let Some(c) = &mut self.comment {
            c.editor.insert(&quote::sanitize(text));
        }
    }

    fn view_step(&mut self, step: ViewStep) -> Step {
        match step {
            ViewStep::Stay => {}
            ViewStep::Back => self.viewer = None,
            ViewStep::Close => return Step::Cancel,
            ViewStep::Comment => self.open_comment(),
        }
        Step::Stay
    }

    /// The comment box for the viewer's marked lines.
    fn open_comment(&mut self) {
        if let Some(v) = &self.viewer {
            let (header, quote) = v.quote();
            self.comment = Some(Comment {
                header,
                quote,
                editor: Editor::default(),
            });
        }
    }

    fn on_mouse(&mut self, m: MouseEvent) -> Step {
        if self.comment.is_some() {
            return Step::Stay;
        }
        let wheel = matches!(m.kind, MouseEventKind::ScrollDown | MouseEventKind::ScrollUp);
        if let Some(v) = self.viewer.as_mut().filter(|_| !wheel) {
            let a = draw::viewer_area(self.size.0, self.size.1);
            let row = isize::from(m.row as i16) - a.y as isize;
            let col = usize::from(m.column).saturating_sub(a.x);
            let step = v.on_mouse(m.kind, row, col);
            return self.view_step(step);
        }
        let down = match m.kind {
            MouseEventKind::ScrollDown => true,
            MouseEventKind::ScrollUp => false,
            MouseEventKind::Down(MouseButton::Left) if self.viewer.is_none() => {
                // One click on a list row opens it.
                let area = draw::list_area(self.size.0, self.size.1);
                let row = usize::from(m.row)
                    .checked_sub(area.y)
                    .filter(|r| *r < area.h);
                let top = self.pick.top;
                if let Some(i) = row.map(|r| top + r).filter(|i| *i < self.items.len()) {
                    self.select(i);
                    self.open();
                }
                return Step::Stay;
            }
            _ => return Step::Stay,
        };
        if let Some(v) = &mut self.viewer {
            v.scroll(down, WHEEL_LINES);
        } else {
            let sel = self.pick.sel;
            self.select(if down {
                sel + WHEEL_LINES
            } else {
                sel.saturating_sub(WHEEL_LINES)
            });
        }
        Step::Stay
    }
}

fn main() {
    if std::env::args().nth(1).is_some() {
        println!(
            "moater-quote: herdr popups that quote text or file lines into the agent's input. \
             Start it with ctrl+b a or ctrl+b i in herdr."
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
    let target =
        std::env::var("MOATER_QUOTE_TARGET").map_err(|_| "MOATER_QUOTE_TARGET is not set")?;
    if target.is_empty()
        || !target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == ':')
    {
        return Err(format!("bad target pane id {target:?}"));
    }
    let mode = std::env::var("MOATER_QUOTE_MODE").unwrap_or_default();
    match mode.as_str() {
        "" | "quote" => run_quote(target),
        "files" => run_files(target),
        other => Err(format!("unknown MOATER_QUOTE_MODE {other:?}")),
    }
}

/// Raw mode, the alternate screen, the mouse and bracketed paste, for either mode.
fn enter_screen() -> Result<BufWriter<io::Stdout>, String> {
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
    Ok(out)
}

/// The text selected in herdr, from the file quote.sh wrote. The file is removed once read:
/// the selection can hold secrets from the agent output.
fn take_selection(path: Option<&str>) -> String {
    let Some(path) = path else { return String::new() };
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    text
}

/// What `quote` mode opens with, from the copied text and the screen.
#[derive(Debug, PartialEq, Eq)]
enum Start {
    /// The copied text is on the screen: the comment box over the screen.
    Comment,
    /// The copied text is not on the screen: look for it in the recent output.
    Check,
    /// Nothing copied: the v0.1.0 picker.
    Pick,
}

/// `fresh`: the copy is new since the last run (see `clip::fresh`).
fn quote_start(clip: &str, screen: &str, fresh: bool) -> Start {
    if !fresh || clip.trim().is_empty() {
        Start::Pick
    } else if clip::found_in(clip, screen) {
        Start::Comment
    } else {
        Start::Check
    }
}

/// `quote` mode. A herdr selection goes straight to the comment box, as in v0.1.0. Else a
/// text Claude copied from the output (a mouse drag in its pane) is the quote, with only
/// the comment box over the pane's screen. Else the v0.1.0 picker over the recent output.
fn run_quote(target: String) -> Result<(), String> {
    let selection = take_selection(std::env::var("MOATER_QUOTE_SELECTION").ok().as_deref());
    if !quote::dedent(&quote::lines(&selection)).is_empty() {
        let app = pick::App::new(target, Vec::new(), &selection);
        return run_pick(app, None);
    }
    // The clipboard and the screen at the same time: each is a process start.
    let clip = std::thread::spawn(clip::read_clipboard);
    let raw = herdr(&["pane", "read", &target, "--source", "visible", "--format", "ansi"])?;
    let screen = clip::screen_lines(&raw);
    let text = clip::plain(&screen);
    let clip = clip.join().unwrap_or_default();
    let state = std::env::var_os("MOATER_QUOTE_STATE").filter(|v| !v.is_empty());
    let fresh = clip::fresh(&clip, state.as_deref().map(Path::new));
    let mut out = enter_screen()?;
    // The lines the picker starts with when it opens: the screen, or the recent output
    // when that was read for the check.
    let mut lines = quote::lines(&text);
    let found = match quote_start(&clip, &text, fresh) {
        Start::Comment => true,
        Start::Check => {
            let (w, h) = terminal::size().map_err(|e| e.to_string())?;
            clip::draw_frozen(&mut out, &screen, usize::from(w), usize::from(h))
                .map_err(|e| e.to_string())?;
            let recent = herdr(&[
                "pane", "read", &target, "--source", "recent", "--lines", clip::CHECK_LINES,
            ])?;
            lines = quote::lines(&recent);
            clip::found_in(&clip, &recent)
        }
        Start::Pick => false,
    };
    let mut sent_to = None;
    if found {
        match run_box(&mut out, clip::ClipBox::new(target.clone(), screen, &clip))? {
            BoxEnd::Close => return Ok(()),
            BoxEnd::Pick => {}
            BoxEnd::Sent(agent) => sent_to = Some(agent),
        }
    }
    drop(clip);
    // The longer output is slow to read on a long session, so it comes in while you
    // select. herdr answers a second read at the same time with the screen only, so this
    // read starts after the others.
    let (tx, rx) = mpsc::channel();
    let bin_target = target.clone();
    std::thread::spawn(move || {
        let _ = tx.send(herdr(&[
            "pane", "read", &bin_target, "--source", "recent", "--lines", READ_LINES,
        ]));
    });
    let mut app = pick::App::new(target, lines, "");
    if let Some(agent) = sent_to {
        app.sent(&agent);
    }
    run_pick_on(&mut out, app, Some(rx))
}

/// How the comment box over the frozen screen ends.
enum BoxEnd {
    Close,
    /// Tab: select other text instead.
    Pick,
    /// The comment is in this agent's input; select the next text.
    Sent(String),
}

/// The comment box over the frozen screen until Enter sends, Tab asks for the select
/// view or Esc closes. A failed send keeps the box and its comment, with the error.
fn run_box(out: &mut BufWriter<io::Stdout>, mut app: clip::ClipBox) -> Result<BoxEnd, String> {
    let mut drawn = (0, 0);
    loop {
        let (w, h) = terminal::size().map_err(|e| e.to_string())?;
        if (w, h) != drawn {
            clip::draw(out, &app, usize::from(w), usize::from(h)).map_err(|e| e.to_string())?;
            drawn = (w, h);
        }
        if !event::poll(SIZE_POLL).map_err(|e| e.to_string())? {
            continue;
        }
        let step = match event::read().map_err(|e| e.to_string())? {
            Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
            Event::Paste(text) => {
                app.on_paste(&text);
                clip::BoxStep::Stay
            }
            _ => clip::BoxStep::Stay,
        };
        drawn = (0, 0);
        match step {
            clip::BoxStep::Stay => {}
            clip::BoxStep::Cancel => return Ok(BoxEnd::Close),
            clip::BoxStep::Pick => return Ok(BoxEnd::Pick),
            clip::BoxStep::Send => {
                match send::send(&herdr_bin(), &app.target, None, &app.quote, &app.comment.text(), false) {
                    Ok(()) => return Ok(BoxEnd::Sent(pane_agent(&app.target))),
                    Err(e) => app.failed(e.message),
                }
            }
        }
    }
}

fn run_pick(app: pick::App, more: Option<mpsc::Receiver<Result<String, String>>>) -> Result<(), String> {
    let mut out = enter_screen()?;
    run_pick_on(&mut out, app, more)
}

/// The v0.1.0 picker; `more` brings the longer output once it is read.
fn run_pick_on(
    out: &mut BufWriter<io::Stdout>,
    mut app: pick::App,
    mut more: Option<mpsc::Receiver<Result<String, String>>>,
) -> Result<(), String> {
    let (_, h) = terminal::size().map_err(|e| e.to_string())?;
    app.rows = usize::from(h).saturating_sub(pick::CHROME_ROWS).max(1);
    app.show_cursor();
    let mut drawn = (0, 0);
    loop {
        let (w, h) = terminal::size().map_err(|e| e.to_string())?;
        if (w, h) != drawn {
            app.rows = usize::from(h).saturating_sub(pick::CHROME_ROWS).max(1);
            pick::draw(out, &app, usize::from(w), usize::from(h)).map_err(|e| e.to_string())?;
            drawn = (w, h);
        }
        if let Some(rx) = &more {
            match rx.try_recv() {
                Ok(read) => {
                    // A failed read keeps the screen lines: they are still a picker.
                    if let Ok(text) = read {
                        app.set_lines(quote::lines(&text));
                    }
                    more = None;
                    drawn = (0, 0);
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => more = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        // Wait in short steps: the longer output can come in, and herdr can resize the
        // overlay before this process listens for the resize signal.
        if !event::poll(SIZE_POLL).map_err(|e| e.to_string())? {
            continue;
        }
        let step = match event::read().map_err(|e| e.to_string())? {
            Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
            Event::Mouse(m) => app.on_mouse(m),
            Event::Paste(text) => {
                app.on_paste(&text);
                pick::Step::Stay
            }
            _ => pick::Step::Stay,
        };
        drawn = (0, 0);
        match step {
            pick::Step::Stay => {}
            pick::Step::Cancel => return Ok(()),
            pick::Step::Send => {
                let text = app.comment.text();
                match send::send(&herdr_bin(), &app.target, None, &app.quote, &text, app.separate()) {
                    // A herdr selection has no output to pick the next quote from.
                    Ok(()) if !app.has_lines() => return Ok(()),
                    Ok(()) => app.sent(&pane_agent(&app.target)),
                    Err(e) => app.failed(e.message),
                }
            }
        }
    }
}

fn run_files(target: String) -> Result<(), String> {
    let text = herdr(&[
        "pane", "read", &target, "--source", "recent", "--lines", READ_LINES,
    ])?;
    let cwd = pane_cwd(&target)?;
    let items = find_files(&quote::lines(&text), Path::new(&cwd));
    let mut app = App::new(target, items);
    let mut out = enter_screen()?;
    loop {
        let (w, h) = terminal::size().map_err(|e| e.to_string())?;
        app.size = (usize::from(w), usize::from(h));
        if let Some(v) = &mut app.viewer {
            let area = draw::viewer_area(app.size.0, app.size.1);
            let cols = area.w.saturating_sub(v.gutter());
            v.set_size(area.h, cols);
        }
        // A resize can leave the list selection off screen.
        app.select(app.pick.sel);
        draw::draw(&mut out, &app).map_err(|e| e.to_string())?;
        let step = match event::read().map_err(|e| e.to_string())? {
            Event::Key(k) if k.kind == KeyEventKind::Press => app.on_key(k),
            Event::Mouse(m) => app.on_mouse(m),
            Event::Paste(text) => {
                app.on_paste(&text);
                Step::Stay
            }
            _ => Step::Stay,
        };
        match step {
            Step::Stay => {}
            Step::Cancel => return Ok(()),
            Step::Send => return send(&app),
        }
    }
}

fn pane_cwd(pane: &str) -> Result<String, String> {
    let info: serde_json::Value = serde_json::from_str(&herdr(&["pane", "get", pane])?)
        .map_err(|e| format!("herdr pane get: bad JSON: {e}"))?;
    Ok(info
        .pointer("/result/pane/cwd")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

/// The name of the agent in `pane` for the footer, or "the agent" when herdr does not say.
fn pane_agent(pane: &str) -> String {
    herdr(&["pane", "get", pane])
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.pointer("/result/pane/agent")?.as_str().map(String::from))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "the agent".to_string())
}

/// The path candidates in `lines` that are files on disk, newest first. A relative path is
/// tried against the pane's directory, then against its git repo root.
fn find_files(lines: &[String], cwd: &Path) -> Vec<FileItem> {
    let root = repo_root(cwd);
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let mut out: Vec<FileItem> = Vec::new();
    for c in files::candidates(lines) {
        let tries: Vec<PathBuf> = if let (Some(rest), Some(h)) = (c.path.strip_prefix("~/"), &home)
        {
            vec![h.join(rest)]
        } else if c.path.starts_with('/') {
            vec![PathBuf::from(&c.path)]
        } else {
            std::iter::once(cwd.join(&c.path))
                .chain(root.iter().map(|r| r.join(&c.path)))
                .collect()
        };
        let Some(path) = tries
            .into_iter()
            .find(|p| p.is_file())
            .and_then(|p| p.canonicalize().ok())
        else {
            continue;
        };
        if out.iter().any(|f| f.path == path) {
            continue;
        }
        let base = root.as_deref().unwrap_or(cwd);
        let shown = path
            .strip_prefix(base)
            .map_or_else(|_| path.display().to_string(), |r| r.display().to_string());
        out.push(FileItem {
            path,
            shown,
            line: c.line,
        });
        if out.len() == MAX_FILES {
            break;
        }
    }
    out
}

/// The top folder of the git repo `dir` is in, if any.
fn repo_root(dir: &Path) -> Option<PathBuf> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
}

fn send(app: &App) -> Result<(), String> {
    let Some(c) = &app.comment else {
        return Ok(());
    };
    send::send(
        &herdr_bin(),
        &app.target,
        c.header.as_deref(),
        &c.quote,
        &c.editor.text(),
        false,
    )
    .map_err(|e| e.message)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    /// A file in a folder of its own per test, offered by the files list at `line`.
    fn files_app(name: &str, text: &str, line: Option<u32>) -> (PathBuf, App) {
        let dir = std::env::temp_dir()
            .join(format!("moater-quote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        std::fs::write(&file, text).unwrap();
        let items = vec![FileItem {
            path: file,
            shown: "src/a.rs".into(),
            line,
        }];
        let mut app = App::new("w:p1".into(), items);
        app.size = (80, 24);
        (dir, app)
    }

    #[test]
    fn viewer_lines_go_to_the_comment_with_their_header() {
        let (dir, mut app) = files_app(
            "viewer-lines",
            "fn main() {\n    run();\n}\n",
            None,
        );
        app.on_key(key(KeyCode::Enter));
        for c in "ggvjc".chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        let c = app.comment.as_ref().unwrap();
        assert_eq!(c.header.as_deref(), Some("src/a.rs:1-2"));
        assert_eq!(c.quote, ["fn main() {", "    run();"]);
        // Esc in the comment goes back to the viewer, not out.
        assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Stay);
        assert!(app.comment.is_none() && app.viewer.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_list_opens_at_the_line_from_the_output() {
        let text: String = (1..=50).map(|i| format!("{i}\n")).collect();
        let (dir, mut app) = files_app("files-line", &text, Some(40));
        assert_eq!(app.on_key(key(KeyCode::Char('j'))), Step::Stay);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.viewer.as_ref().unwrap().cursor, 39);
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Step::Cancel);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_selection_file_is_gone_once_read() {
        let file = std::env::temp_dir().join(format!("moater-quote-selection-{}", std::process::id()));
        std::fs::write(&file, "secret line").unwrap();
        assert_eq!(take_selection(file.to_str()), "secret line");
        assert!(!file.exists(), "the selected text stays on disk");
        assert_eq!(take_selection(file.to_str()), "");
        assert_eq!(take_selection(None), "");
    }

    #[test]
    fn a_copied_text_on_screen_opens_the_box_and_none_opens_the_picker() {
        let screen = "⏺ Done: the cache is\n  cleared on start.";
        assert_eq!(quote_start("the cache is cleared", screen, true), Start::Comment);
        // Not on the screen: look in the recent output, then fall back to the picker.
        assert_eq!(quote_start("an older answer", screen, true), Start::Check);
        assert_eq!(quote_start("", screen, true), Start::Pick);
        assert_eq!(quote_start(" \n ", screen, true), Start::Pick);
        // A copy already seen by an earlier run is old: the picker, even when on screen.
        assert_eq!(quote_start("the cache is cleared", screen, false), Start::Pick);
    }

    #[test]
    fn pick_keeps_the_selection_on_screen() {
        let mut p = Pick::default();
        p.set(15, 20, 10);
        assert_eq!(p, Pick { sel: 15, top: 6 });
        p.set(99, 20, 10);
        assert_eq!(p.sel, 19);
        p.set(2, 20, 10);
        assert_eq!(p, Pick { sel: 2, top: 2 });
    }
}
