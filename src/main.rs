//! moater: a read-only side panel (the diff, open file tabs and a file tree) and a repo
//! list (overlay) for the git repos your herdr panes work in. `MOATER_VIEW` picks which one
//! this process shows.

// The account picker binary uses the usage parts of this module; moater only finds accounts.
#[allow(dead_code)]
mod accounts;
mod app;
mod claude;
// Shared with moater-quote, which uses more of them than moater does.
#[allow(dead_code)]
#[path = "bin/moater-quote/editor.rs"]
mod editor;
#[allow(dead_code)]
#[path = "bin/moater-quote/quote.rs"]
mod quote;
#[path = "bin/moater-quote/send.rs"]
mod send;
mod diff;
mod find;
mod git;
mod grep;
mod herdr;
mod highlight;
mod session;
mod tabs;
mod tree;
mod ui;
mod worker;
mod worktree;

use std::io::{self, BufWriter};
use std::os::unix::process::CommandExt;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind};
use crossterm::{cursor, execute, terminal};

/// How often the worker re-reads the panes and each repo's changes.
const REFRESH_EVERY: Duration = Duration::from_secs(2);
/// Input poll timeout. It also bounds how late the "updated Ns ago" clock ticks.
const INPUT_POLL: Duration = Duration::from_millis(250);
/// Input poll timeout until the first snapshot is in. The loop checks for snapshots only
/// between polls, and the panel is empty until the first one is drawn.
const STARTUP_POLL: Duration = Duration::from_millis(10);

const USAGE: &str = "moater (moaterminal): diff viewer for the git repos your herdr panes work in.

Run it in a herdr pane. Press ? inside for keys.
MOATER_VIEW=diff (default) shows the side panel: the diff, open files and the file tree;
MOATER_VIEW=repos shows the repos, worktrees and agents.
MOATER_START=search starts the side panel with the tree and its search open.
Editor for the `e` key: $MOATER_EDITOR, else $VISUAL, else $EDITOR, else vi.";

fn main() {
    if std::env::args().nth(1).is_some() {
        println!("{USAGE}");
        return;
    }
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));
    if let Err(e) = run() {
        restore_terminal();
        eprintln!("moater: {e}");
        std::process::exit(1);
    }
    restore_terminal();
}

fn run() -> io::Result<()> {
    let herdr = herdr::Herdr::from_env();
    let view = app::View::from_env_value(std::env::var(app::VIEW_ENV).ok().as_deref());
    let (snap_tx, snap_rx) = mpsc::channel();
    let (refresh_tx, refresh_rx) = mpsc::channel();
    worker::spawn(herdr.clone(), std::env::current_dir().ok(), view == app::View::Diff, REFRESH_EVERY, refresh_rx, snap_tx);

    let mut out = BufWriter::new(io::stdout());
    enter_terminal(&mut out)?;

    let mut app = app::App::new(herdr.clone(), view);
    let state = session::state_dir();
    // herdr/pane.sh asks a running pane to show the search through this file (ctrl+b t).
    let search_request = state
        .as_deref()
        .zip(herdr.self_pane.as_deref())
        .map(|(dir, pane)| session::search_request_file(dir, pane))
        .filter(|_| view == app::View::Diff);
    if let Some(file) = &search_request {
        // A request left by an earlier pane with the same id is not for this one.
        session::take_request(file);
    }
    if view == app::View::Diff {
        app.state_dir = state;
        app.enter_root();
        if std::env::var("MOATER_START").is_ok_and(|v| v == "search") {
            app.start_search();
        }
    }
    let mut saved = session::LastSaved::default();
    let mut dirty = true;
    let mut last_second = None;
    let mut sent_root: Option<std::path::PathBuf> = None;
    loop {
        if dirty {
            // Save on every change: herdr closes the pane by ending the process, with no
            // chance to save on the way out.
            if let Some((dir, root, text)) = app.session()
                && saved.needs_save(&root, &text)
            {
                session::save(&dir, &root, &text);
            }
            let (w, h) = terminal::size()?;
            app.diff_rows = ui::diff_rows(h);
            app.text_cols = ui::text_cols(&app, usize::from(w));
            ui::draw(&mut out, &app, w, h)?;
            dirty = false;
        }
        let mut action = app::Action::None;
        let poll = if app.updated.is_none() { STARTUP_POLL } else { INPUT_POLL };
        if event::poll(poll)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    action = app.on_key(k);
                    dirty = true;
                }
                Event::Mouse(m) => {
                    let (w, _) = terminal::size()?;
                    app.on_mouse(m, usize::from(w));
                    dirty = true;
                }
                Event::Paste(text) => {
                    app.on_paste(&text);
                    dirty = true;
                }
                Event::Resize(..) => dirty = true,
                _ => {}
            }
        }
        if app.tick(std::time::Instant::now()) {
            dirty = true;
        }
        if search_request.as_deref().is_some_and(session::take_request) {
            app.start_search();
            dirty = true;
        }
        if let Some(done) = app.poll_job() {
            action = done;
            dirty = true;
        }
        match action {
            app::Action::None => {}
            app::Action::Quit => return Ok(()),
            app::Action::Refresh => {
                // The worker only ends when this side quits, so a send cannot fail here.
                let _ = refresh_tx.send(None);
            }
            app::Action::Focus(pane) => match herdr.focus_agent(&pane) {
                // Quitting closes the repos overlay, which would otherwise cover the agent.
                Ok(()) => return Ok(()),
                Err(e) => app.message = Some((e, true)),
            },
            app::Action::Exec(picker) => {
                let err = exec_picker(&picker);
                // Still here: the picker did not start, so the list comes back with the error.
                enter_terminal(&mut out)?;
                app.message = Some((err, true));
                dirty = true;
            }
        }
        while let Ok(snap) = snap_rx.try_recv() {
            app.apply(snap);
            dirty = true;
        }
        // A newly selected worktree is read at once, not only at the next refresh.
        let root = app.repo().map(|r| r.root.clone());
        if root != sent_root {
            if root.is_some() {
                let _ = refresh_tx.send(root.clone());
            }
            sent_root = root;
        }
        let second = app.updated.map(|t| t.elapsed().as_secs());
        if second != last_second {
            last_second = second;
            dirty = true;
        }
    }
}

fn enter_terminal(out: &mut impl io::Write) -> io::Result<()> {
    terminal::enable_raw_mode()?;
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide, EnableMouseCapture, EnableBracketedPaste)
}

/// Replace this process with the account picker, in the same herdr pane. Returns only when
/// that fails, with the reason.
fn exec_picker(picker: &worktree::Picker) -> String {
    let cmd = std::env::current_exe().map_err(|e| e.to_string()).and_then(|exe| picker.command(&exe));
    let mut cmd = match cmd {
        Ok(c) => c,
        Err(e) => return format!("account picker not started: {e}"),
    };
    // The picker draws its own screen from a normal terminal state.
    restore_terminal();
    let err = cmd.exec();
    format!("account picker not started: {}: {err}", cmd.get_program().to_string_lossy())
}

fn restore_terminal() {
    let _ = terminal::disable_raw_mode();
    let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste, terminal::LeaveAlternateScreen, cursor::Show);
}
