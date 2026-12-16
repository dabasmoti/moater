//! moater: a read-only side-pane diff viewer for the git repos your herdr panes work in.

mod app;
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
mod git;
mod herdr;
mod highlight;
mod session;
mod tabs;
mod tree;
mod ui;
mod worker;

use std::io::{self, BufWriter};
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind};
use crossterm::{cursor, execute, terminal};

/// How often the worker re-reads the panes and each repo's changes.
const REFRESH_EVERY: Duration = Duration::from_secs(2);
/// Input poll timeout. It also bounds how late the "updated Ns ago" clock ticks.
const INPUT_POLL: Duration = Duration::from_millis(250);

const USAGE: &str = "moater (moaterminal): diff viewer for the git repos your herdr panes work in.

Run it in a herdr pane. Press ? inside for keys.
Editor for the `e` key: $MOATER_EDITOR, else $VISUAL, else $EDITOR, else vi.
MOATER_START=search starts in the Explorer with the file search open.";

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
    let (snap_tx, snap_rx) = mpsc::channel();
    let (refresh_tx, refresh_rx) = mpsc::channel();
    worker::spawn(herdr.clone(), REFRESH_EVERY, refresh_rx, snap_tx);

    terminal::enable_raw_mode()?;
    let mut out = BufWriter::new(io::stdout());
    execute!(out, terminal::EnterAlternateScreen, cursor::Hide, EnableMouseCapture, EnableBracketedPaste)?;

    let open_request = herdr.self_pane.as_deref().and_then(herdr::open_request_path);
    let mut app = app::App::new(herdr);
    if std::env::var("MOATER_START").is_ok_and(|v| v == "search") {
        app.start_search();
    } else if session::load(&app.explorer_root()).is_some_and(|s| s.explorer) {
        // The pane was closed in the Explorer: open it there again.
        app.set_mode(app::Mode::Explorer);
    }
    let mut saved: Option<String> = None;
    let mut dirty = true;
    let mut last_second = None;
    loop {
        if dirty {
            // Save on every change: herdr closes the pane by ending the process, with no
            // chance to save on the way out.
            if let Some((root, text)) = app.session()
                && saved.as_ref() != Some(&text)
            {
                session::save(&root, &text);
                saved = Some(text);
            }
            let (w, h) = terminal::size()?;
            app.diff_rows = ui::diff_rows(h);
            app.explorer_rows = ui::explorer_rows(h);
            ui::draw(&mut out, &app, w, h)?;
            dirty = false;
        }
        if event::poll(INPUT_POLL)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    match app.on_key(k) {
                        app::Action::Quit => return Ok(()),
                        app::Action::Refresh => {
                            // The worker only ends when this side quits, so a send cannot fail here.
                            let _ = refresh_tx.send(());
                        }
                        app::Action::None => {}
                    }
                    dirty = true;
                }
                Event::Mouse(m) => {
                    let (w, h) = terminal::size()?;
                    app.on_mouse(m, ui::left_width(&app, usize::from(w)), ui::explorer_rows(h), usize::from(w));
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
        if let Some((path, line)) = open_request.as_deref().and_then(herdr::take_open_request) {
            app.open_file(path, line);
            dirty = true;
        }
        while let Ok(snap) = snap_rx.try_recv() {
            app.apply(snap);
            dirty = true;
        }
        let second = app.updated.map(|t| t.elapsed().as_secs());
        if second != last_second {
            last_second = second;
            dirty = true;
        }
    }
}

fn restore_terminal() {
    let _ = terminal::disable_raw_mode();
    let _ = execute!(io::stdout(), DisableMouseCapture, DisableBracketedPaste, terminal::LeaveAlternateScreen, cursor::Show);
}
