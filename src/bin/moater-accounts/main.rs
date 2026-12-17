//! moater-accounts: the Claude account picker. It shows every Claude Code account on this
//! machine with its plan usage (5-hour and weekly limits), and starts `claude` with the
//! account you pick in a new herdr tab, or moves a running session to that account.
//!
//! herdr opens it as an overlay. The caller sets:
//!   MOATER_ACCOUNTS_MODE       `start` (Enter starts claude), `move` (Enter moves the session
//!                              of MOATER_ACCOUNTS_PANE) or `view` (usage only)
//!   MOATER_ACCOUNTS_PANE       the herdr pane whose Claude session moves (move mode)
//!   MOATER_ACCOUNTS_DIR        the folder the new session starts in (start mode)
//!   MOATER_ACCOUNTS_WORKSPACE  the herdr workspace of the new tab (start mode)
//!   MOATER_ACCOUNTS_LABEL      the name of the folder, for the title and the tab

// moater uses parts of this module that the picker does not.
#[allow(dead_code)]
#[path = "../../accounts.rs"]
mod accounts;

use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use crossterm::cursor::{self, MoveTo};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::style::{
    Attribute, Color, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor,
};
use crossterm::terminal::{self, ClearType};
use crossterm::{execute, queue};
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

use accounts::{Account, Usage};

const INPUT_POLL: Duration = Duration::from_millis(100);
/// Columns of a usage bar.
const BAR_WIDTH: usize = 20;
/// Rows one account takes on screen, at most: name, limits, gap.
const ACCOUNT_ROWS: usize = 6;
/// Columns of the limit name before its bar.
const LABEL_WIDTH: usize = 12;
const ACCENT: Color = Color::Cyan;
const DIM: Color = Color::DarkGrey;
const BAR_BG: Color = Color::Rgb {
    r: 0x22,
    g: 0x26,
    b: 0x30,
};
const SEL_BG: Color = Color::Rgb {
    r: 0x2b,
    g: 0x4b,
    b: 0x75,
};
/// Wait after each ctrl+c before the next: Claude needs a moment to clear, arm or end.
const EXIT_KEY_GAP: Duration = Duration::from_millis(600);
/// ctrl+c presses before the move gives up: one clears a draft, one arms the exit, one
/// ends; the last is a spare for a slow Claude.
const MAX_EXIT_KEYS: usize = 4;
/// herdr agent states in which Claude waits for the user, so ending it loses no work.
const RESTING: [&str; 2] = ["idle", "done"];

/// Used percent from which a bar is yellow when the answer gives no severity.
const WARN_PCT: f64 = 75.0;
/// Used percent from which a bar is red when the answer gives no severity.
const CRITICAL_PCT: f64 = 90.0;

type Fetched = (u64, usize, Result<Usage, String>);

enum Mode {
    Start { dir: PathBuf, workspace: String },
    Move { pane: String },
    View,
}

struct App {
    home: PathBuf,
    accounts: Vec<Account>,
    /// Usage per account, by index; `None` while it loads, and for a hidden account.
    usage: Vec<Option<Result<Usage, String>>>,
    /// Counts reloads, so a late answer of an older load is dropped.
    generation: u64,
    sel: usize,
    /// The user moved the selection: answers that come in later do not move it.
    moved: bool,
    /// The new name while an account is renamed.
    rename: Option<String>,
    mode: Mode,
    label: String,
    message: Option<(String, bool)>,
    /// The account Enter picked in move mode: the move runs after "moving…" is drawn.
    moving: Option<usize>,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("moater-accounts: {e}");
        // Keep the overlay open long enough to read the error.
        thread::sleep(Duration::from_secs(3));
        std::process::exit(1);
    }
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn run() -> Result<(), String> {
    let home = accounts::home().ok_or("HOME is not set")?;
    let mode = match env("MOATER_ACCOUNTS_MODE").as_deref() {
        Some("view") => Mode::View,
        Some("move") => Mode::Move {
            pane: env("MOATER_ACCOUNTS_PANE").ok_or("MOATER_ACCOUNTS_PANE is not set")?,
        },
        _ => Mode::Start {
            dir: env("MOATER_ACCOUNTS_DIR")
                .map(PathBuf::from)
                .ok_or("MOATER_ACCOUNTS_DIR is not set")?,
            workspace: env("MOATER_ACCOUNTS_WORKSPACE")
                .ok_or("MOATER_ACCOUNTS_WORKSPACE is not set")?,
        },
    };
    let label = env("MOATER_ACCOUNTS_LABEL").unwrap_or_default();
    let accounts = accounts::load(&home);
    if accounts.is_empty() {
        return Err(
            "no Claude Code login found (~/.claude.json or ~/.claude*/.claude.json)".into(),
        );
    }
    let mut app = App {
        home,
        usage: vec![None; accounts.len()],
        accounts,
        generation: 0,
        sel: 0,
        moved: false,
        rename: None,
        mode,
        label,
        message: None,
        moving: None,
    };
    let (tx, rx) = mpsc::channel();
    app.sel = app.accounts.iter().position(|a| !a.hidden).unwrap_or(0);
    app.reload(&tx);

    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    let mut out = BufWriter::new(io::stdout());
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide).map_err(|e| e.to_string())?;
    let result = event_loop(&mut app, &mut out, &tx, &rx);
    let _ = execute!(out, cursor::Show, terminal::LeaveAlternateScreen);
    let _ = terminal::disable_raw_mode();
    result
}

fn event_loop(
    app: &mut App,
    out: &mut impl Write,
    tx: &Sender<Fetched>,
    rx: &Receiver<Fetched>,
) -> Result<(), String> {
    let mut dirty = true;
    loop {
        while let Ok((generation, i, result)) = rx.try_recv() {
            dirty |= app.answered(generation, i, result);
        }
        if dirty {
            let (w, h) = terminal::size().map_err(|e| e.to_string())?;
            draw(out, app, usize::from(w), usize::from(h)).map_err(|e| e.to_string())?;
            dirty = false;
        }
        if let Some(target) = app.moving.take() {
            if app.move_session(target) {
                return Ok(());
            }
            dirty = true;
            continue;
        }
        if !event::poll(INPUT_POLL).map_err(|e| e.to_string())? {
            continue;
        }
        match event::read().map_err(|e| e.to_string())? {
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                if app.on_key(k, tx) {
                    return Ok(());
                }
                dirty = true;
            }
            Event::Resize(..) => dirty = true,
            _ => {}
        }
    }
}

impl App {
    /// Ask for the usage of every shown account, each in its own thread.
    fn reload(&mut self, tx: &Sender<Fetched>) {
        self.generation += 1;
        for (i, a) in self.accounts.iter().enumerate() {
            self.usage[i] = None;
            if a.hidden {
                continue;
            }
            let (tx, a, generation) = (tx.clone(), a.clone(), self.generation);
            thread::spawn(move || {
                let _ = tx.send((generation, i, accounts::fetch(&a)));
            });
        }
    }

    /// Take the usage answer of account `i`; true when it is of the current load.
    fn answered(&mut self, generation: u64, i: usize, result: Result<Usage, String>) -> bool {
        if generation != self.generation || i >= self.usage.len() {
            return false;
        }
        self.usage[i] = Some(result);
        if !self.moved {
            self.select_best();
        }
        true
    }

    /// Select the shown account with the most room: the lowest peak usage.
    fn select_best(&mut self) {
        if let Some(i) = self.best() {
            self.sel = i;
        }
    }

    fn best(&self) -> Option<usize> {
        self.usage
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.accounts[*i].hidden)
            .filter_map(|(i, u)| Some((i, u.as_ref()?.as_ref().ok()?.peak())))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(i, _)| i)
    }

    fn save(&mut self) {
        if let Err(e) = accounts::save(&self.home, &self.accounts) {
            self.message = Some((e, true));
        }
    }

    /// Handle a key; true closes the picker.
    fn on_key(&mut self, k: KeyEvent, tx: &Sender<Fetched>) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(name) = self.rename.as_mut() {
            match k.code {
                KeyCode::Esc => self.rename = None,
                KeyCode::Backspace => {
                    name.pop();
                }
                KeyCode::Char('u') if ctrl => name.clear(),
                KeyCode::Char(c) if !ctrl => name.push(c),
                KeyCode::Enter => {
                    let name = name.trim().to_string();
                    self.rename = None;
                    if !name.is_empty() {
                        self.accounts[self.sel].name = name;
                        self.save();
                    }
                }
                _ => {}
            }
            return false;
        }
        let last = self.accounts.len().saturating_sub(1);
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => return true,
            KeyCode::Char('c') if ctrl => return true,
            KeyCode::Char('j') | KeyCode::Down => {
                self.sel = (self.sel + 1).min(last);
                self.moved = true;
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.sel = self.sel.saturating_sub(1);
                self.moved = true;
            }
            KeyCode::Char('r') => self.rename = Some(self.accounts[self.sel].name.clone()),
            KeyCode::Char('h') => {
                let a = &mut self.accounts[self.sel];
                a.hidden = !a.hidden;
                let shown = !a.hidden;
                self.save();
                if shown {
                    self.reload(tx);
                } else {
                    self.usage[self.sel] = None;
                }
            }
            KeyCode::Char('R') => self.reload(tx),
            KeyCode::Enter if matches!(self.mode, Mode::Move { .. }) => {
                // Fixed now: answers that come in later must not change the account.
                self.moving = Some(self.sel);
                self.moved = true;
                self.message = Some(("moving…".into(), false));
            }
            KeyCode::Enter => return self.start(),
            _ => {}
        }
        false
    }

    /// Start claude with the selected account in a new tab. True when it started.
    fn start(&mut self) -> bool {
        let Mode::Start { dir, workspace } = &self.mode else {
            return false;
        };
        let account = &self.accounts[self.sel];
        let tab = format!("{} ({})", self.label, account.name);
        match start_claude(workspace, dir, &tab, &account.command()) {
            Ok(()) => true,
            Err(e) => {
                self.message = Some((e, true));
                false
            }
        }
    }
}

impl App {
    /// Move the pane's Claude session to the selected account. True when it moved.
    fn move_session(&mut self, target: usize) -> bool {
        let Mode::Move { pane } = &self.mode else {
            return false;
        };
        match move_session(&self.home, &self.accounts, target, pane) {
            Ok(()) => true,
            Err(e) => {
                self.message = Some((e, true));
                false
            }
        }
    }
}

/// The session id of the pane's Claude, when it may end now: it waits for the user.
fn movable(info: &Value) -> Result<String, String> {
    let pane = info.get("pane").unwrap_or(&Value::Null);
    if pane.get("agent").and_then(Value::as_str) != Some("claude") {
        return Err("the pane does not run Claude any more".into());
    }
    let status = pane
        .get("agent_status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !RESTING.contains(&status) {
        return Err(format!("Claude works ({status}): move it when it is idle"));
    }
    pane.pointer("/agent_session/value")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "this Claude has no session yet".into())
}

/// Move the session of `pane` to account `target`: end Claude in the pane, copy the
/// session to the account, and continue it there. Claude ends only while it waits for the
/// user, and the copy is made after it ended, so it holds every line Claude wrote.
fn move_session(
    home: &std::path::Path,
    list: &[Account],
    target: usize,
    pane: &str,
) -> Result<(), String> {
    let info = herdr(&["pane", "get", pane])?;
    let reported = movable(&info)?;
    let cwd = ["/pane/foreground_cwd", "/pane/cwd"]
        .iter()
        .find_map(|p| info.pointer(p).and_then(Value::as_str))
        .ok_or("herdr gives no folder for the pane")?;
    // herdr keeps the id Claude started with; after an earlier move Claude works in a copy.
    // The running process also tells the account that holds the newest log.
    let live = accounts::pick_live(
        &reported,
        std::path::Path::new(cwd),
        &accounts::live_sessions(home, list),
    )?;
    let (from, to) = (&list[live.account], &list[target]);
    if live.account == target {
        return Err(format!("the session already uses {}", to.name));
    }
    let (src, dst) = (from.data_dir(home), to.data_dir(home));
    let project =
        accounts::session_project(&src, &live.id).ok_or("the session log is not found")?;
    let (id, pid) = (live.id, live.pid);
    let ended = || {
        Ok(herdr(&["pane", "get", pane])?
            .pointer("/pane/agent")
            .and_then(Value::as_str)
            != Some("claude"))
    };
    // Typing into a pane where Claude still runs would send the command to Claude as a
    // prompt, so every exit, early or late, must pass the same independent checks.
    let confirmed = || exit_confirmed(ended, || accounts::pid_alive(pid), EXIT_KEY_GAP);
    if let Err(e) = end_claude(
        || herdr(&["pane", "send-keys", pane, "ctrl+c"]).map(drop),
        ended,
        EXIT_KEY_GAP,
    ) {
        let back = from.command_resume(&id);
        return Err(after_failed_end(
            e,
            || confirmed().map(|()| true),
            || herdr(&["pane", "run", pane, &back]).map(drop),
            &back,
            &from.name,
        ));
    }
    confirmed().map_err(|e| {
        format!(
            "{e}; when the pane shows a shell, run {}",
            from.command_resume(&id)
        )
    })?;
    // Claude has ended: from here on, a failure must not leave the pane at a bare shell.
    let resume = match accounts::copy_session(&src, &dst, &project, &id) {
        Ok(()) => to.command_resume(&id),
        Err(e) => {
            let back = from.command_resume(&id);
            herdr(&["pane", "run", pane, &back])
                .map_err(|h| format!("{e}; and the restart failed ({h}): run {back}"))?;
            return Err(format!("{e}; the session goes on with {}", from.name));
        }
    };
    herdr(&["pane", "run", pane, &resume])
        .map(drop)
        .map_err(|e| format!("{e}: run {resume}"))
}

/// After `end_claude` failed: Claude may have ended anyway (herdr sees the exit late, or a
/// read failed after it). When `gone` says the pane is a bare shell, `restart` continues the
/// session `back` on the old account `from`. When Claude still runs, or the pane cannot be
/// read, nothing is typed: a command would go into Claude's input.
fn after_failed_end(
    err: String,
    gone: impl FnOnce() -> Result<bool, String>,
    restart: impl FnOnce() -> Result<(), String>,
    back: &str,
    from: &str,
) -> String {
    match gone() {
        Ok(true) => {}
        Ok(false) => return err,
        Err(why) => return format!("{err}; {why}"),
    }
    match restart() {
        Ok(()) => format!("{err}, but Claude had ended: the session goes on with {from}"),
        Err(h) => format!("{err}, but Claude had ended and the restart failed ({h}): run {back}"),
    }
}

/// Samples of `ended` that must all see no agent before the move types into the pane.
const EXIT_SAMPLES: usize = 2;

/// Confirm that Claude has ended with checks that do not share a failure: `EXIT_SAMPLES`
/// herdr samples one `gap` apart (herdr's agent detection can flicker or lag), and the
/// Claude process itself (`pid_alive`). Any disagreement is an error: nothing may be typed.
fn exit_confirmed(
    mut ended: impl FnMut() -> Result<bool, String>,
    pid_alive: impl FnOnce() -> bool,
    gap: Duration,
) -> Result<(), String> {
    for _ in 0..EXIT_SAMPLES {
        thread::sleep(gap);
        match ended() {
            Ok(true) => {}
            Ok(false) => return Err("herdr still sees Claude in the pane: nothing typed".into()),
            Err(e) => return Err(format!("{e}: the exit is not confirmed, nothing typed")),
        }
    }
    if pid_alive() {
        return Err("herdr sees no Claude, but its process still runs: nothing typed".into());
    }
    Ok(())
}

/// Press ctrl+c (`press`) until Claude has ended (`ended`), at most `MAX_EXIT_KEYS` times.
/// One press per check, so no extra ctrl+c reaches the shell after Claude.
fn end_claude(
    mut press: impl FnMut() -> Result<(), String>,
    mut ended: impl FnMut() -> Result<bool, String>,
    gap: Duration,
) -> Result<(), String> {
    for _ in 0..MAX_EXIT_KEYS {
        press()?;
        thread::sleep(gap);
        if ended()? {
            return Ok(());
        }
    }
    Err("Claude did not end; nothing moved".into())
}

fn herdr(args: &[&str]) -> Result<Value, String> {
    let bin = env("HERDR_BIN_PATH").unwrap_or_else(|| "herdr".into());
    let out = Command::new(&bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {bin}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "herdr {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // `pane run` prints nothing when it works.
    if out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    let msg: Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("herdr: bad JSON: {e}"))?;
    if let Some(err) = msg.get("error") {
        return Err(format!("herdr: {err}"));
    }
    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
}

fn start_claude(
    workspace: &str,
    dir: &std::path::Path,
    label: &str,
    command: &str,
) -> Result<(), String> {
    let dir = dir.to_str().ok_or("the folder path is not UTF-8")?;
    let tab = herdr(&[
        "tab",
        "create",
        "--workspace",
        workspace,
        "--cwd",
        dir,
        "--label",
        label,
        "--focus",
    ])?;
    let pane = tab
        .pointer("/root_pane/pane_id")
        .and_then(Value::as_str)
        .ok_or("herdr tab create: no pane id")?;
    herdr(&["pane", "run", pane, command]).map(drop)
}

type Seg = (String, Option<Color>, bool);

fn seg(text: impl Into<String>, color: Option<Color>, bold: bool) -> Seg {
    (text.into(), color, bold)
}

fn bar_color(l: &accounts::Limit) -> Color {
    match l.severity.as_str() {
        "critical" => Color::Red,
        "warning" => Color::Yellow,
        "normal" => Color::Green,
        _ if l.percent >= CRITICAL_PCT => Color::Red,
        _ if l.percent >= WARN_PCT => Color::Yellow,
        _ => Color::Green,
    }
}

/// The screen rows of one account: its name row, then one row per limit or a status row.
fn account_rows(app: &App, i: usize) -> Vec<Vec<Seg>> {
    let a = &app.accounts[i];
    let mut name_row = vec![seg(
        if i == app.sel { "▌ " } else { "  " },
        Some(ACCENT),
        false,
    )];
    match (&app.rename, i == app.sel) {
        (Some(new), true) => name_row.push(seg(format!("{new}▏"), Some(Color::Yellow), true)),
        _ => name_row.push(seg(
            a.name.clone(),
            if a.hidden { Some(DIM) } else { None },
            !a.hidden,
        )),
    }
    let where_ = a.dir.as_ref().map_or_else(
        || "default install".to_string(),
        |d| {
            let d = d.to_string_lossy();
            app.home
                .to_str()
                .and_then(|h| d.strip_prefix(h))
                .map_or(d.to_string(), |rest| format!("~{rest}"))
        },
    );
    let mut rows = Vec::new();
    if a.hidden {
        name_row.push(seg(format!("  {where_} · hidden"), Some(DIM), false));
        rows.push(name_row);
        return rows;
    }
    match &app.usage[i] {
        None => {
            name_row.push(seg(format!("  {where_}"), Some(DIM), false));
            rows.push(name_row);
            rows.push(vec![seg("    loading usage…", Some(DIM), false)]);
        }
        Some(Err(e)) => {
            name_row.push(seg(format!("  {where_}"), Some(DIM), false));
            rows.push(name_row);
            rows.push(vec![seg(format!("    {e}"), Some(Color::Red), false)]);
        }
        Some(Ok(u)) => {
            if !u.plan.is_empty() {
                name_row.push(seg(format!("  {}", u.plan), Some(Color::Magenta), false));
            }
            name_row.push(seg(format!("  {where_}"), Some(DIM), false));
            if app.best() == Some(i) {
                name_row.push(seg("  most room", Some(Color::Green), true));
            }
            rows.push(name_row);
            for l in &u.limits {
                let filled =
                    ((l.percent.clamp(0.0, 100.0) / 100.0) * BAR_WIDTH as f64).round() as usize;
                let reset = l
                    .resets_at
                    .map(|t| format!("  resets {}", accounts::until(t)))
                    .unwrap_or_default();
                rows.push(vec![
                    seg(format!("    {:<LABEL_WIDTH$}", l.label), Some(DIM), false),
                    seg("█".repeat(filled), Some(bar_color(l)), false),
                    seg("░".repeat(BAR_WIDTH - filled), Some(DIM), false),
                    seg(format!(" {:>3.0}%", l.percent), Some(bar_color(l)), true),
                    seg(reset, Some(DIM), false),
                ]);
            }
        }
    }
    rows
}

fn draw(out: &mut impl Write, app: &App, width: usize, height: usize) -> io::Result<()> {
    queue!(
        out,
        terminal::BeginSynchronizedUpdate,
        terminal::Clear(ClearType::All)
    )?;
    let title = match &app.mode {
        Mode::Start { .. } => format!(" Claude accounts · start claude in {} ", app.label),
        Mode::Move { .. } => " Claude accounts · move this session to ".to_string(),
        Mode::View => " Claude accounts · usage ".to_string(),
    };
    line(
        out,
        0,
        width,
        &[seg(title, Some(Color::Black), true)],
        Some(ACCENT),
    )?;
    let mut rows: Vec<(Vec<Seg>, bool)> = Vec::new();
    for i in 0..app.accounts.len() {
        for r in account_rows(app, i) {
            rows.push((r, i == app.sel));
        }
        rows.push((Vec::new(), false));
    }
    // Keep the selected account on screen.
    let body = height.saturating_sub(2);
    let first_sel = rows.iter().position(|(_, s)| *s).unwrap_or(0);
    let top = first_sel
        .saturating_sub(body.saturating_sub(ACCOUNT_ROWS))
        .min(rows.len().saturating_sub(body));
    for (y, (r, sel)) in rows.iter().skip(top).take(body).enumerate() {
        line(out, y + 1, width, r, if *sel { Some(SEL_BG) } else { None })?;
    }
    let keys = match (&app.rename, &app.mode) {
        (Some(_), _) => " type the name · enter save · esc cancel",
        (None, Mode::Start { .. }) => {
            " enter start · j k move · r rename · h hide/show · R reload · esc close"
        }
        (None, Mode::Move { .. }) => {
            " enter move · j k move · r rename · h hide/show · R reload · esc close"
        }
        (None, Mode::View) => " j k move · r rename · h hide/show · R reload · esc close",
    };
    let mut status = vec![seg(keys, Some(DIM), false)];
    if let Some((m, err)) = &app.message {
        status.push(seg(
            format!("  {m}"),
            Some(if *err { Color::Red } else { Color::Green }),
            false,
        ));
    }
    line(out, height.saturating_sub(1), width, &status, Some(BAR_BG))?;
    queue!(out, terminal::EndSynchronizedUpdate)?;
    out.flush()
}

/// The longest prefix of `text` that fits in `room` columns, and its width. Control
/// characters become spaces, as in moater's `ui::clean`: the text holds herdr and curl
/// errors, API messages and folder names, and an escape in them would drive the terminal.
fn fit(text: &str, room: usize) -> (String, usize) {
    let (mut s, mut used) = (String::new(), 0);
    for ch in text.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        let w = UnicodeWidthStr::width(ch.encode_utf8(&mut [0; 4]) as &str);
        if used + w > room {
            break;
        }
        used += w;
        s.push(ch);
    }
    (s, used)
}

/// Write one row, cut at `width`, the rest filled with the background.
fn line(
    out: &mut impl Write,
    y: usize,
    width: usize,
    segs: &[Seg],
    bg: Option<Color>,
) -> io::Result<()> {
    queue!(out, MoveTo(0, y as u16), ResetColor)?;
    if let Some(bg) = bg {
        queue!(out, SetBackgroundColor(bg))?;
    }
    let mut used = 0;
    for (text, color, bold) in segs {
        let (s, w) = fit(text, width - used);
        used += w;
        if let Some(c) = color {
            queue!(out, SetForegroundColor(*c))?;
        }
        if *bold {
            queue!(out, SetAttribute(Attribute::Bold))?;
        }
        queue!(out, Print(s), SetAttribute(Attribute::NormalIntensity))?;
        if let Some(bg) = bg {
            queue!(out, ResetColor, SetBackgroundColor(bg))?;
        } else {
            queue!(out, ResetColor)?;
        }
    }
    queue!(
        out,
        Print(" ".repeat(width.saturating_sub(used))),
        ResetColor
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn move_app() -> App {
        let account = |n: &str| Account {
            name: n.into(),
            dir: None,
            hidden: false,
        };
        App {
            home: PathBuf::from("/h"),
            accounts: vec![account("a"), account("b")],
            usage: vec![None, None],
            generation: 1,
            sel: 0,
            moved: false,
            rename: None,
            mode: Mode::Move {
                pane: "w:p1".into(),
            },
            label: String::new(),
            message: None,
            moving: None,
        }
    }

    #[test]
    fn enter_fixes_the_target_before_late_usage_answers_come_in() {
        let mut app = move_app();
        let (tx, _rx) = mpsc::channel();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert_eq!(app.moving, Some(0));
        // A late answer shows that "b" has more room; the picked account stays.
        app.answered(
            1,
            1,
            Ok(Usage {
                plan: String::new(),
                limits: Vec::new(),
            }),
        );
        assert_eq!((app.sel, app.moving), (0, Some(0)));
    }

    #[test]
    fn claude_ends_with_as_many_ctrl_c_as_it_needs_and_no_more() {
        // A draft in the input takes one more press: clear, arm, end.
        let presses = std::cell::Cell::new(0);
        let press = || {
            presses.set(presses.get() + 1);
            Ok(())
        };
        assert_eq!(
            end_claude(press, || Ok(presses.get() >= 3), Duration::ZERO),
            Ok(())
        );
        assert_eq!(presses.get(), 3);
        presses.set(0);
        let err = end_claude(press, || Ok(false), Duration::ZERO).unwrap_err();
        assert!(err.contains("did not end"), "{err}");
        assert_eq!(presses.get(), MAX_EXIT_KEYS);
    }

    #[test]
    fn a_claude_that_ended_late_gets_its_session_back_on_the_old_account() {
        let restarted = std::cell::Cell::new(0);
        let restart = || {
            restarted.set(restarted.get() + 1);
            Ok(())
        };
        let failed = || "Claude did not end; nothing moved".to_string();
        // herdr saw the exit late: the pane is a bare shell now.
        let msg = after_failed_end(failed(), || Ok(true), restart, "claude --resume ab", "a");
        assert_eq!(restarted.get(), 1);
        assert!(msg.contains("goes on with a"), "{msg}");
        let msg = after_failed_end(
            failed(),
            || Ok(true),
            || Err("no pane".into()),
            "claude --resume ab",
            "a",
        );
        assert!(msg.contains("run claude --resume ab"), "{msg}");
        // Claude still runs, or the pane cannot be read: typing a command would go into it.
        restarted.set(0);
        assert_eq!(
            after_failed_end(failed(), || Ok(false), restart, "x", "a"),
            failed()
        );
        assert_eq!(
            after_failed_end(failed(), || Err("gone".into()), restart, "x", "a"),
            format!("{}; gone", failed())
        );
        assert_eq!(restarted.get(), 0);
    }

    #[test]
    fn an_exit_counts_only_when_two_samples_and_the_process_agree() {
        let samples = |seq: Vec<Result<bool, String>>| {
            let mut it = seq.into_iter();
            move || it.next().unwrap_or(Ok(false))
        };
        assert_eq!(
            exit_confirmed(samples(vec![Ok(true), Ok(true)]), || false, Duration::ZERO),
            Ok(())
        );
        // One sample sees the agent again: herdr flickered, Claude may still run.
        let e = exit_confirmed(samples(vec![Ok(true), Ok(false)]), || false, Duration::ZERO)
            .unwrap_err();
        assert!(e.contains("nothing typed"), "{e}");
        assert!(
            exit_confirmed(samples(vec![Ok(false), Ok(true)]), || false, Duration::ZERO).is_err()
        );
        assert!(
            exit_confirmed(
                samples(vec![Err("x".into()), Ok(true)]),
                || false,
                Duration::ZERO
            )
            .is_err()
        );
        // herdr says it ended, but the Claude process still runs.
        let e =
            exit_confirmed(samples(vec![Ok(true), Ok(true)]), || true, Duration::ZERO).unwrap_err();
        assert!(
            e.contains("still runs") && e.contains("nothing typed"),
            "{e}"
        );
    }

    #[test]
    fn a_late_end_that_the_checks_do_not_confirm_types_nothing_and_says_why() {
        let restarted = std::cell::Cell::new(0);
        let restart = || {
            restarted.set(restarted.get() + 1);
            Ok(())
        };
        let msg = after_failed_end(
            "did not end".into(),
            || Err("process 7 still runs: nothing typed".into()),
            restart,
            "x",
            "a",
        );
        assert_eq!(restarted.get(), 0);
        assert!(
            msg.contains("did not end") && msg.contains("still runs"),
            "{msg}"
        );
    }

    #[test]
    fn rows_show_no_control_characters() {
        let (s, w) = fit("herdr: \x1b]0;title\x07bad\r\nend", 80);
        assert!(!s.chars().any(char::is_control), "{s:?}");
        assert_eq!(w, s.chars().count());
    }

    #[test]
    fn only_an_idle_claude_with_a_session_moves() {
        let pane = |agent: &str, status: &str, id: Option<&str>| {
            serde_json::json!({"pane": {"agent": agent, "agent_status": status,
                "agent_session": id.map(|v| serde_json::json!({"value": v}))}})
        };
        assert_eq!(
            movable(&pane("claude", "idle", Some("ab-12"))),
            Ok("ab-12".to_string())
        );
        assert_eq!(
            movable(&pane("claude", "done", Some("ab-12"))),
            Ok("ab-12".to_string())
        );
        assert!(
            movable(&pane("claude", "working", Some("ab-12")))
                .unwrap_err()
                .contains("works")
        );
        assert!(
            movable(&pane("claude", "blocked", Some("ab-12")))
                .unwrap_err()
                .contains("works")
        );
        assert!(movable(&pane("codex", "idle", Some("ab-12"))).is_err());
        assert!(movable(&pane("claude", "idle", None)).is_err());
    }
}
