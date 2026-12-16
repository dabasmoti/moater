//! UI state and key handling.

use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::diff::{self, Kind, Line};
use crate::editor::{EditKey, Editor};
use crate::git::{self, FileChange};
use crate::herdr::{self, Herdr, Pane};
use crate::highlight;
use crate::session::{self, Session};
use crate::tabs::Tabs;
use crate::tree::{self, Tree};
use crate::{send, ui};
use crate::worker::{Location, Repo, Snapshot};

/// Largest file the file view loads.
const MAX_VIEW_BYTES: u64 = 4 * 1024 * 1024;
/// Columns one horizontal scroll step moves the diff.
const HSCROLL_STEP: usize = 8;
/// Rows one mouse wheel step moves.
const WHEEL_ROWS: usize = 3;
/// Rows above the Explorer list in the left column: the title and the search line.
pub const EXPLORER_HEAD_ROWS: usize = 2;

/// What the pane shows: the uncommitted changes, or the Explorer (a file tree and search
/// on the left, the selected file on the right).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Diff,
    Explorer,
}

/// An open comment on selected lines: what it quotes and where it goes.
pub struct CommentBox {
    pub editor: Editor,
    pub header: String,
    pub quote: Vec<String>,
    /// The agent pane the comment is typed into, and its agent name.
    pub target: String,
    pub agent: String,
}

pub struct Explorer {
    pub tree: Tree,
    /// Selected tree row.
    pub sel: usize,
    /// The search, while one is open; it replaces the tree in the left column.
    pub search: Option<Search>,
    /// File shown when the diff took over, shown again when the Explorer comes back.
    last: Option<PathBuf>,
    /// First list row on screen. It moves only when the cursor leaves the screen, so the
    /// tree stays still while files open and tabs switch.
    pub top: usize,
}

pub struct Search {
    pub query: String,
    /// Repo files, relative to the tree root, read when the search opens.
    pub files: Vec<String>,
    /// Indexes into `files`, best match first.
    pub hits: Vec<usize>,
    pub sel: usize,
}

impl Explorer {
    /// Rows of the left-column list: search hits while searching, else tree rows.
    pub fn list_len(&self) -> usize {
        self.search.as_ref().map_or(self.tree.rows.len(), |s| s.hits.len())
    }

    pub fn list_sel(&self) -> usize {
        self.search.as_ref().map_or(self.sel, |s| s.sel)
    }

    /// The file under the list cursor, relative to the root.
    fn selected_file(&self) -> Option<PathBuf> {
        match &self.search {
            Some(s) => s.hits.get(s.sel).map(|&i| PathBuf::from(&s.files[i])),
            None => self.tree.rows.get(self.sel).filter(|n| !n.dir).map(|n| n.rel.clone()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Repos,
    Files,
    Diff,
}

/// Which repos the left column lists: the repo moater runs in, those with a pane in this
/// tab or this workspace, or all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Repo,
    Tab,
    Workspace,
    All,
}

impl Scope {
    pub fn label(self) -> &'static str {
        match self {
            Scope::Repo => "this repo",
            Scope::Tab => "this tab",
            Scope::Workspace => "this workspace",
            Scope::All => "all workspaces",
        }
    }

    fn next(self) -> Scope {
        match self {
            Scope::Repo => Scope::Tab,
            Scope::Tab => Scope::Workspace,
            Scope::Workspace => Scope::All,
            Scope::All => Scope::Repo,
        }
    }
}

/// A scope whose location is unknown (no tab outside herdr, no repo at the working
/// directory) shows every repo.
pub fn in_scope(repo: &Repo, scope: Scope, here: &Location) -> bool {
    match scope {
        Scope::All => true,
        Scope::Repo => here.root.as_ref().is_none_or(|r| &repo.root == r),
        Scope::Tab => here.tab.as_ref().is_none_or(|t| repo.tabs.contains(t)),
        Scope::Workspace => here.workspace.as_ref().is_none_or(|w| repo.workspaces.contains(w)),
    }
}

pub enum Action {
    None,
    Quit,
    Refresh,
}

pub struct App {
    herdr: Herdr,
    all: Vec<Repo>,
    /// The repos the current scope shows.
    pub repos: Vec<Repo>,
    pub scope: Scope,
    here: Location,
    pub repo_sel: usize,
    /// Agent row selected under the selected repo; `None` selects the repo row itself.
    pub agent_sel: Option<usize>,
    pub file_sel: usize,
    pub focus: Focus,
    pub diff: Vec<Line>,
    /// A file opened from an agent pane (moater-quote's file picker). While set, the right
    /// side shows this file instead of the diff; Esc goes back.
    pub viewing: Option<PathBuf>,
    /// The viewed file's lines cut into coloured pieces, one entry per line of `diff`.
    /// Computed on load because a block comment colours the lines after it.
    pub colored: Vec<Vec<(String, highlight::Tok)>>,
    pub mode: Mode,
    /// Built the first time the Explorer opens; kept when going back to the diff.
    pub explorer: Option<Explorer>,
    /// Files kept open in the Explorer.
    pub tabs: Tabs,
    /// Lines selected to comment on in the right side: anchor and cursor, indexes into
    /// `diff`. While set, the diff is not reloaded, so the indexes keep their lines.
    pub selection: Option<(usize, usize)>,
    /// Where a mouse drag over the right side started, and whether the press was on the
    /// line numbers.
    drag: Option<(usize, bool)>,
    /// The path for the comment header, taken when the selection starts: a refresh can move
    /// the file cursor while lines are selected.
    sel_path: Option<String>,
    pub comment: Option<CommentBox>,
    /// Repo root, file path and view mode of the loaded diff; scroll resets when it changes.
    diff_key: Option<(PathBuf, String, bool)>,
    hunks: Vec<usize>,
    pub scroll: usize,
    pub hscroll: usize,
    pub full: bool,
    pub zoom: bool,
    pub help: bool,
    /// Status bar message and whether it is an error.
    pub message: Option<(String, bool)>,
    pub updated: Option<Instant>,
    pub herdr_error: Option<String>,
    /// Rows of diff text on screen; main sets it from the terminal size before each draw.
    pub diff_rows: usize,
    /// Rows of the Explorer list on screen; main sets it like `diff_rows`.
    pub explorer_rows: usize,
}

impl App {
    pub fn new(herdr: Herdr) -> Self {
        Self {
            herdr,
            all: Vec::new(),
            repos: Vec::new(),
            scope: Scope::Repo,
            here: Location::default(),
            repo_sel: 0,
            agent_sel: None,
            file_sel: 0,
            focus: Focus::Files,
            diff: Vec::new(),
            viewing: None,
            colored: Vec::new(),
            mode: Mode::Diff,
            explorer: None,
            tabs: Tabs::default(),
            selection: None,
            drag: None,
            sel_path: None,
            comment: None,
            diff_key: None,
            hunks: Vec::new(),
            scroll: 0,
            hscroll: 0,
            full: false,
            zoom: false,
            help: false,
            message: None,
            updated: None,
            herdr_error: None,
            diff_rows: 1,
            explorer_rows: 1,
        }
    }

    pub fn repo(&self) -> Option<&Repo> {
        self.repos.get(self.repo_sel)
    }

    pub fn agent(&self) -> Option<&Pane> {
        self.repo()?.agents.get(self.agent_sel?)
    }

    pub fn file(&self) -> Option<&FileChange> {
        self.repo()?.files.get(self.file_sel)
    }

    pub fn hunk_position(&self) -> (usize, usize) {
        let current = self.hunks.iter().filter(|h| **h <= self.scroll).count();
        (current, self.hunks.len())
    }

    pub fn apply(&mut self, snap: Snapshot) {
        self.all = snap.repos;
        self.herdr_error = snap.error;
        self.here = snap.here;
        self.updated = Some(Instant::now());
        self.rescope();
    }

    /// Rebuild the visible repo list, keeping the selected repo and file when they still exist.
    fn rescope(&mut self) {
        let keep_root = self.repo().map(|r| r.root.clone());
        let keep_agent = self.agent().map(|p| p.id.clone());
        let keep_file = self.file().map(|f| f.path.clone());
        self.repos = self
            .all
            .iter()
            .filter(|r| in_scope(r, self.scope, &self.here))
            .cloned()
            .collect();
        let same_repo = keep_root
            .as_ref()
            .and_then(|root| self.repos.iter().position(|r| &r.root == root));
        self.repo_sel = same_repo.unwrap_or(self.repo_sel.min(self.repos.len().saturating_sub(1)));
        let files = self.repo().map_or(0, |r| r.files.len());
        let same_file = same_repo
            .and(keep_file)
            .and_then(|p| self.repo()?.files.iter().position(|f| f.path == p));
        self.file_sel = same_file.unwrap_or(if same_repo.is_some() {
            self.file_sel
        } else {
            0
        });
        self.file_sel = self.file_sel.min(files.saturating_sub(1));
        self.agent_sel = same_repo
            .and(keep_agent)
            .and_then(|id| self.repo()?.agents.iter().position(|p| p.id == id));
        if self.selection.is_none() {
            self.reload_diff();
        }
    }

    /// Show `path` in the right side, at `line` when given, with the focus on it.
    pub fn open_file(&mut self, path: PathBuf, line: Option<u32>) {
        if let Some(ex) = self.explorer.as_mut().filter(|_| self.mode == Mode::Explorer)
            && let Ok(rel) = path.strip_prefix(&ex.tree.root)
            && let Some(i) = ex.tree.reveal(rel)
        {
            ex.sel = i;
            ex.search = None;
            self.follow(true);
        }
        if self.mode == Mode::Explorer {
            self.tabs.pin(&path, None);
        }
        self.show_path(path);
        self.focus = Focus::Diff;
        if let Some(i) = line.and_then(|n| self.diff.iter().position(|l| l.new == Some(n))) {
            self.scroll = i.min(self.max_scroll());
        }
    }

    fn close_file(&mut self) {
        if self.viewing.take().is_some() {
            self.reload_diff();
        }
    }

    /// Re-read the viewed file; the worker refresh calls this too, so agent edits show up.
    fn reload_viewed(&mut self, path: PathBuf) {
        let loaded = std::fs::metadata(&path)
            .map_err(|e| e.to_string())
            .and_then(|m| {
                if m.len() > MAX_VIEW_BYTES {
                    Err(format!("larger than {} MiB", MAX_VIEW_BYTES >> 20))
                } else {
                    std::fs::read(&path).map_err(|e| e.to_string())
                }
            })
            .and_then(|bytes| diff::file_lines(&bytes));
        match loaded {
            Ok(lines) => {
                let lang = highlight::lang_for(&path);
                let mut state = highlight::State::default();
                self.colored = lines
                    .iter()
                    .map(|l| highlight::line(lang, &l.text, &mut state))
                    .collect();
                self.diff = lines;
            }
            Err(e) => {
                self.diff.clear();
                self.colored.clear();
                self.message = Some((format!("{}: {e}", path.display()), true));
            }
        }
        self.hunks.clear();
        let key = (path, String::new(), true);
        if self.diff_key.as_ref() != Some(&key) {
            self.scroll = 0;
            self.hscroll = 0;
            self.diff_key = Some(key);
        }
        self.scroll = self.scroll.min(self.max_scroll());
    }

    fn reload_diff(&mut self) {
        // Other lines come in, so a selection would point at the wrong ones.
        self.selection = None;
        if let Some(path) = self.viewing.clone() {
            return self.reload_viewed(path);
        }
        let Some((root, file)) = self
            .repo()
            .zip(self.file())
            .map(|(r, f)| (r.root.clone(), f.clone()))
        else {
            self.diff.clear();
            self.hunks.clear();
            self.diff_key = None;
            return;
        };
        match git::diff(&root, &file, self.full) {
            Ok(text) => {
                self.diff = diff::parse(&text);
                self.hunks = diff::hunk_indices(&self.diff);
            }
            Err(e) => {
                self.diff.clear();
                self.hunks.clear();
                self.message = Some((e, true));
            }
        }
        let key = (root, file.path, self.full);
        if self.diff_key.as_ref() != Some(&key) {
            self.scroll = 0;
            self.hscroll = 0;
            self.diff_key = Some(key);
        }
        self.scroll = self.scroll.min(self.max_scroll());
    }

    fn max_scroll(&self) -> usize {
        self.diff.len().saturating_sub(self.diff_rows)
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if self.help {
            self.help = false;
            return Action::None;
        }
        if let Some(c) = self.comment.as_mut() {
            match c.editor.on_key(k) {
                EditKey::Edited => {}
                EditKey::Cancel => {
                    self.comment = None;
                    self.reload_diff();
                }
                EditKey::Submit => self.send_comment(),
            }
            return Action::None;
        }
        if self.focus == Focus::Diff
            && let Some((anchor, cursor)) = self.selection
        {
            let last = self.diff.len().saturating_sub(1);
            match k.code {
                KeyCode::Char('c') if ctrl => return Action::Quit,
                KeyCode::Char('j') | KeyCode::Down => self.select_to(anchor, (cursor + 1).min(last)),
                KeyCode::Char('k') | KeyCode::Up => self.select_to(anchor, cursor.saturating_sub(1)),
                // A refresh skips the diff while lines are selected, so load it now.
                KeyCode::Esc => self.reload_diff(),
                KeyCode::Char('c') | KeyCode::Enter => self.open_comment(),
                _ => {}
            }
            return Action::None;
        }
        let searching = self.mode == Mode::Explorer && self.explorer.as_ref().is_some_and(|e| e.search.is_some()) && self.focus != Focus::Diff;
        if k.code == KeyCode::Char('v') && !searching && !self.help {
            self.start_selection();
            return Action::None;
        }
        if self.mode == Mode::Explorer
            && let Some(action) = self.explorer_key(k, ctrl)
        {
            self.follow(true);
            return action;
        }
        let half = (self.diff_rows / 2).max(1);
        match k.code {
            KeyCode::Char('c') if ctrl => return Action::Quit,
            KeyCode::Char('d') if ctrl => self.scroll_by(half, true),
            KeyCode::Char('u') if ctrl => self.scroll_by(half, false),
            KeyCode::Esc if self.viewing.is_some() => self.close_file(),
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('r') => return Action::Refresh,
            KeyCode::Tab => self.cycle_focus(true),
            KeyCode::BackTab => self.cycle_focus(false),
            KeyCode::Enter => match self.focus {
                Focus::Repos if self.agent_sel.is_some() => self.focus_agent(),
                Focus::Repos => self.focus = Focus::Files,
                Focus::Files | Focus::Diff => self.focus = Focus::Diff,
            },
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1, true),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(1, false),
            KeyCode::PageDown | KeyCode::Char(' ') => self.scroll_by(self.diff_rows, true),
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll_by(self.diff_rows, false),
            KeyCode::Char('g') | KeyCode::Home => self.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => self.scroll = self.max_scroll(),
            KeyCode::Char('n') => self.jump_hunk(true),
            KeyCode::Char('N') => self.jump_hunk(false),
            KeyCode::Char('h') | KeyCode::Left => {
                self.hscroll = self.hscroll.saturating_sub(HSCROLL_STEP)
            }
            KeyCode::Char('l') | KeyCode::Right => self.hscroll += HSCROLL_STEP,
            KeyCode::Char(']') => self.select_file(1, true),
            KeyCode::Char('[') => self.select_file(1, false),
            KeyCode::Char('f') => self.toggle_full(),
            KeyCode::Char('z') => self.zoom = !self.zoom,
            KeyCode::Char('w') => self.toggle_scope(),
            KeyCode::Char('e') => self.open_editor(),
            KeyCode::Char('t') => self.set_mode(Mode::Explorer),
            KeyCode::Char('?') => self.help = true,
            _ => {}
        }
        Action::None
    }

    /// Root the Explorer shows: the selected repo, else the repo or folder moater runs in.
    pub fn explorer_root(&self) -> PathBuf {
        self.repo()
            .map(|r| r.root.clone())
            .or_else(|| self.here.root.clone())
            .or_else(|| git::repo_root(&std::env::current_dir().ok()?))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
        self.focus = Focus::Files;
        match mode {
            Mode::Diff => {
                self.save_scroll();
                if let Some(ex) = self.explorer.as_mut() {
                    ex.last = self.viewing.clone();
                }
                self.close_file();
            }
            Mode::Explorer => {
                let root = self.explorer_root();
                if self.explorer.as_ref().is_none_or(|e| e.tree.root != root) {
                    self.explorer = Some(Explorer {
                        tree: Tree::load(root.clone()),
                        sel: 0,
                        search: None,
                        last: None,
                        top: 0,
                    });
                    // Tabs belong to one root; another root starts with its own or none.
                    self.tabs = Tabs::default();
                    if let Some(s) = session::load(&root) {
                        self.restore(s);
                    }
                }
                if let Some(path) = self.viewing.clone() {
                    self.open_file(path, None);
                    self.focus = Focus::Files;
                } else if let Some(path) = self.explorer.as_mut().and_then(|e| e.last.take()) {
                    self.show_path(path);
                }
            }
        }
    }

    /// Bring back a saved session into the Explorer just built. Files and folders that
    /// are gone are left out.
    fn restore(&mut self, s: Session) {
        self.tabs.open = s.tabs.into_iter().filter(|t| t.path.is_file()).collect();
        let Some(ex) = self.explorer.as_mut() else { return };
        ex.tree.open_dirs_again(&s.open_dirs);
        if let Some(i) = s.sel.and_then(|rel| ex.tree.rows.iter().position(|n| n.rel == rel)) {
            ex.sel = i;
        }
        ex.top = s.top.min(ex.sel);
        ex.last = s.shown.filter(|p| p.is_file());
    }

    /// The Explorer's repo root and its state as JSON, to save; `None` before the
    /// Explorer first opened.
    pub fn session(&self) -> Option<(PathBuf, String)> {
        let ex = self.explorer.as_ref()?;
        let explorer = self.mode == Mode::Explorer;
        let mut tabs = self.tabs.open.clone();
        // The shown tab's position lives in the view until another tab shows.
        if let Some(i) = self.viewing.as_deref().and_then(|v| self.tabs.find(v)).filter(|_| explorer) {
            tabs[i].scroll = self.scroll;
            tabs[i].hscroll = self.hscroll;
        }
        let s = Session {
            explorer,
            tabs,
            shown: if explorer { self.viewing.clone() } else { ex.last.clone() },
            open_dirs: ex.tree.open_dirs(),
            sel: ex.tree.rows.get(ex.sel).map(|n| n.rel.clone()),
            top: ex.top,
        };
        Some((ex.tree.root.clone(), session::to_json(&s)))
    }

    /// Open the Explorer with the search open; ctrl+b t starts moater this way.
    pub fn start_search(&mut self) {
        self.set_mode(Mode::Explorer);
        self.open_search();
    }

    fn open_search(&mut self) {
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
        let files = tree::search_files(&ex.tree.root);
        let hits = tree::search(&files, "");
        ex.search = Some(Search {
            query: String::new(),
            files,
            hits,
            sel: 0,
        });
        // The tree and the hits share the list scroll; hits start at the first.
        ex.top = 0;
        self.focus = Focus::Files;
    }

    /// Show the file under the Explorer cursor on the right, without moving the focus.
    fn preview(&mut self) {
        let Some(ex) = &self.explorer else { return };
        let Some(rel) = ex.selected_file() else { return };
        let path = ex.tree.root.join(rel);
        self.show_path(path);
    }

    /// Keep the scroll position of the shown tab, to come back to it.
    fn save_scroll(&mut self) {
        let Some(i) = self.viewing.as_deref().and_then(|v| self.tabs.find(v)) else { return };
        self.tabs.open[i].scroll = self.scroll;
        self.tabs.open[i].hscroll = self.hscroll;
    }

    /// Show `path` on the right; an open tab comes back where it was scrolled.
    fn show_path(&mut self, path: PathBuf) {
        if self.viewing.as_ref() == Some(&path) {
            return;
        }
        self.save_scroll();
        self.viewing = Some(path);
        self.reload_diff();
        if let Some(t) = self.viewing.as_deref().and_then(|v| self.tabs.find(v)).map(|i| &self.tabs.open[i]) {
            self.scroll = t.scroll.min(self.max_scroll());
            self.hscroll = t.hscroll;
        }
    }

    /// Keep the shown file open as a tab.
    fn pin_shown(&mut self) {
        if let Some(path) = self.viewing.clone() {
            self.tabs.pin(&path, None);
        }
    }

    /// Show tab `i` and put the tree cursor on it.
    fn switch_tab(&mut self, i: usize) {
        let Some(path) = self.tabs.open.get(i).map(|t| t.path.clone()) else { return };
        self.show_path(path.clone());
        if let Some(ex) = self.explorer.as_mut().filter(|e| e.search.is_none())
            && let Ok(rel) = path.strip_prefix(&ex.tree.root)
            && let Some(row) = ex.tree.reveal(rel)
        {
            ex.sel = row;
            self.follow(true);
        }
    }

    /// The previous or next tab; from a preview, the last or first tab.
    fn step_tab(&mut self, forward: bool) {
        let n = self.tabs.open.len();
        if n == 0 {
            return;
        }
        let i = match self.viewing.as_deref().and_then(|v| self.tabs.find(v)) {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None if forward => 0,
            None => n - 1,
        };
        self.switch_tab(i);
    }

    /// Close tab `i`, or the shown file when `None`; the next tab, if any, shows instead.
    fn close_tab(&mut self, i: Option<usize>) {
        let i = i.or_else(|| self.viewing.as_deref().and_then(|v| self.tabs.find(v)));
        let next = match i {
            Some(i) => {
                let closing_shown = self.viewing.as_deref() == Some(self.tabs.open[i].path.as_path());
                let next = self.tabs.close(i);
                if !closing_shown {
                    return;
                }
                next
            }
            None => self.tabs.open.last().map(|t| t.path.clone()),
        };
        match next.and_then(|p| self.tabs.find(&p)) {
            Some(j) => {
                // The closed tab saved nothing to come back to.
                self.viewing = None;
                self.switch_tab(j);
            }
            None => {
                self.viewing = None;
                self.diff.clear();
                self.colored.clear();
                self.diff_key = None;
            }
        }
    }

    /// Move the Explorer list cursor by `n` rows.
    fn explorer_move(&mut self, n: usize, down: bool) {
        let Some(ex) = self.explorer.as_mut() else { return };
        let last = ex.list_len().saturating_sub(1);
        let step = |sel: usize| if down { (sel + n).min(last) } else { sel.saturating_sub(n) };
        match ex.search.as_mut() {
            Some(s) => s.sel = step(s.sel),
            None => ex.sel = step(ex.sel),
        }
        self.follow(false);
        self.preview();
    }

    /// Scroll the Explorer list so the cursor row is on screen. A step past the edge moves
    /// the list by that step; a jump (a revealed file, a tab switch) to a row off screen
    /// puts the row a third of the way down, with context above it.
    fn follow(&mut self, jump: bool) {
        let rows = self.explorer_rows.max(1);
        let Some(ex) = self.explorer.as_mut() else { return };
        let sel = ex.list_sel();
        if sel < ex.top || sel >= ex.top + rows {
            ex.top = if jump {
                sel.saturating_sub(rows / 3)
            } else if sel < ex.top {
                sel
            } else {
                sel + 1 - rows
            };
        }
        ex.top = ex.top.min(ex.list_len().saturating_sub(rows));
    }

    /// Enter, a click or `l` on the list row under the cursor: a folder opens or closes, a
    /// search hit goes into the tree and closes the search, a file shows on the right.
    fn explorer_activate(&mut self) {
        let Some(ex) = self.explorer.as_mut() else { return };
        if let Some(s) = &ex.search {
            let Some(rel) = s.hits.get(s.sel).map(|&i| PathBuf::from(&s.files[i])) else {
                return;
            };
            ex.search = None;
            // The tree may predate the file (an agent just wrote it): show it anyway.
            if let Some(i) = ex.tree.reveal(&rel) {
                ex.sel = i;
            }
            let path = ex.tree.root.join(rel);
            self.show_path(path);
            self.pin_shown();
            return;
        } else if ex.tree.rows.get(ex.sel).is_some_and(|n| n.dir) {
            ex.tree.toggle(ex.sel);
            return;
        }
        self.preview();
        self.pin_shown();
    }

    /// Keys the Explorer handles itself; `None` passes the key on to the common keys.
    fn explorer_key(&mut self, k: KeyEvent, ctrl: bool) -> Option<Action> {
        let ex = self.explorer.as_mut()?;
        let half = (self.diff_rows / 2).max(1);
        if self.focus == Focus::Diff {
            match k.code {
                KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab => self.focus = Focus::Files,
                KeyCode::Char('t') => self.set_mode(Mode::Diff),
                KeyCode::Char(']') => self.step_tab(true),
                KeyCode::Char('[') => self.step_tab(false),
                KeyCode::Char('x') => self.close_tab(None),
                // Diff-only keys do nothing here.
                KeyCode::Char('f' | 'n' | 'N' | 'w') => {}
                _ => return None,
            }
            return Some(Action::None);
        }
        if let Some(s) = ex.search.as_mut() {
            match k.code {
                KeyCode::Esc => ex.search = None,
                // The focus stays on the left, so j k h l keep moving in the tree.
                KeyCode::Enter => self.explorer_activate(),
                KeyCode::Down => self.explorer_move(1, true),
                KeyCode::Up => self.explorer_move(1, false),
                KeyCode::Char('n') if ctrl => self.explorer_move(1, true),
                KeyCode::Char('p') if ctrl => self.explorer_move(1, false),
                KeyCode::Char('c') if ctrl => return Some(Action::Quit),
                KeyCode::Backspace | KeyCode::Char(_) => {
                    match k.code {
                        KeyCode::Char('u') if ctrl => s.query.clear(),
                        KeyCode::Char(c) if !ctrl => s.query.push(c),
                        KeyCode::Backspace => {
                            s.query.pop();
                        }
                        _ => {}
                    }
                    s.hits = tree::search(&s.files, &s.query);
                    s.sel = 0;
                    self.preview();
                }
                _ => {}
            }
            return Some(Action::None);
        }
        match k.code {
            KeyCode::Char('/') => self.open_search(),
            KeyCode::Char('t') => self.set_mode(Mode::Diff),
            KeyCode::Tab | KeyCode::BackTab => self.focus = Focus::Diff,
            KeyCode::Char('j') | KeyCode::Down => self.explorer_move(1, true),
            KeyCode::Char('k') | KeyCode::Up => self.explorer_move(1, false),
            KeyCode::Char('d') if ctrl => self.explorer_move(half, true),
            KeyCode::Char('u') if ctrl => self.explorer_move(half, false),
            KeyCode::Char('g') | KeyCode::Home => self.explorer_move(usize::MAX / 2, false),
            KeyCode::Char('G') | KeyCode::End => self.explorer_move(usize::MAX / 2, true),
            KeyCode::Char(']') => self.step_tab(true),
            KeyCode::Char('[') => self.step_tab(false),
            KeyCode::Char('x') => self.close_tab(None),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => self.explorer_activate(),
            KeyCode::Char('h') | KeyCode::Left => {
                match ex.tree.rows.get(ex.sel) {
                    Some(n) if n.dir && n.open => ex.tree.toggle(ex.sel),
                    _ => ex.sel = ex.tree.parent(ex.sel).unwrap_or(ex.sel),
                }
            }
            KeyCode::Char('r') => {
                ex.tree.reload();
                ex.sel = ex.sel.min(ex.tree.rows.len().saturating_sub(1));
                return Some(Action::Refresh);
            }
            KeyCode::Esc | KeyCode::Char('f' | 'n' | 'N' | 'w' | ' ' | 'b') => {}
            _ => return None,
        }
        Some(Action::None)
    }

    /// Mouse input. `left` is the left column's width (0 when zoomed) and `list_rows` the
    /// rows of the Explorer list, as the last draw laid them out. Only the Explorer takes
    /// clicks; the wheel scrolls the column under it in both modes.
    pub fn on_mouse(&mut self, m: MouseEvent, left: usize, list_rows: usize, width: usize) {
        let on_left = usize::from(m.column) < left;
        let right_x = if left > 0 { left + 1 } else { 0 };
        let col = usize::from(m.column).saturating_sub(right_x);
        // While the comment box is open only the wheel over the right side works: anything
        // else could show other lines under the box and lose the typed text.
        let wheel = matches!(m.kind, MouseEventKind::ScrollDown | MouseEventKind::ScrollUp);
        if self.comment.is_some() && !(wheel && !on_left) {
            return;
        }
        match m.kind {
            // A drag over the right side selects lines; letting go opens the comment box.
            MouseEventKind::Down(MouseButton::Left) if !on_left && m.row > 0 => {
                self.focus = Focus::Diff;
                self.selection = None;
                self.drag = self.diff_index(m.row).map(|i| (i, col < ui::GUTTER));
                self.sel_path = Some(self.quote_path());
            }
            MouseEventKind::Drag(MouseButton::Left) if self.drag.is_some() => {
                // Dragging past the top or bottom row scrolls.
                if m.row == 0 {
                    self.scroll_by(1, false);
                } else if usize::from(m.row) > self.diff_rows {
                    self.scroll_by(1, true);
                }
                let row = m.row.clamp(1, self.diff_rows.max(1) as u16);
                if let (Some((a, _)), Some(i)) = (self.drag, self.diff_index(row)) {
                    self.selection = Some((a, i));
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.drag.is_some() => {
                let Some((anchor, on_gutter)) = self.drag.take() else { return };
                let on_row = usize::from(m.row) == anchor + 1 - self.scroll.min(anchor + 1);
                match self.selection {
                    Some((a, c)) if a != c => self.open_comment(),
                    // A click on a line number comments on that one line.
                    _ if on_gutter && !on_left && col < ui::GUTTER && on_row => {
                        self.selection = Some((anchor, anchor));
                        self.open_comment();
                    }
                    // A refresh skipped the diff during the drag, so load it now.
                    _ => self.reload_diff(),
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let down = m.kind == MouseEventKind::ScrollDown;
                match (on_left, self.mode) {
                    (true, Mode::Explorer) => self.explorer_move(WHEEL_ROWS, down),
                    (true, Mode::Diff) => self.select_file(WHEEL_ROWS, down),
                    (false, _) => self.scroll_by(WHEEL_ROWS, down),
                }
            }
            MouseEventKind::Down(MouseButton::Left) if self.mode == Mode::Explorer => {
                if !on_left {
                    self.focus = Focus::Diff;
                    if m.row == 0 {
                        self.click_tab(col, width.saturating_sub(right_x));
                    }
                    return;
                }
                self.focus = Focus::Files;
                let Some(ex) = self.explorer.as_mut() else { return };
                let Some(row) = usize::from(m.row).checked_sub(EXPLORER_HEAD_ROWS).filter(|r| *r < list_rows) else {
                    return;
                };
                let i = ex.top + row;
                if i >= ex.list_len() {
                    return;
                }
                match ex.search.as_mut() {
                    Some(s) => s.sel = i,
                    None => ex.sel = i,
                }
                self.explorer_activate();
                self.follow(true);
            }
            _ => {}
        }
    }

    /// Index into `diff` of screen row `row` of the right side (row 0 is the title).
    fn diff_index(&self, row: u16) -> Option<usize> {
        let i = self.scroll + usize::from(row).checked_sub(1)?;
        (i < self.diff.len()).then_some(i)
    }

    /// `v`: select the first line on screen that can be quoted.
    fn start_selection(&mut self) {
        let first = (self.scroll..self.diff.len()).find(|&i| matches!(self.diff[i].kind, Kind::Context | Kind::Add | Kind::Del));
        match first {
            Some(i) => {
                self.selection = Some((i, i));
                self.sel_path = Some(self.quote_path());
                self.focus = Focus::Diff;
            }
            None => self.message = Some(("no lines here to comment on".into(), true)),
        }
    }

    /// Move the selection cursor to `cursor`, scrolling to keep it on screen.
    fn select_to(&mut self, anchor: usize, cursor: usize) {
        self.selection = Some((anchor, cursor));
        if cursor < self.scroll {
            self.scroll = cursor;
        } else if cursor >= self.scroll + self.diff_rows {
            self.scroll = cursor + 1 - self.diff_rows;
        }
    }

    /// The shown file's path for a comment header: relative to the Explorer or repo root
    /// when it is under one.
    fn quote_path(&self) -> String {
        let Some(path) = &self.viewing else {
            return self.file().map(|f| f.path.clone()).unwrap_or_default();
        };
        let roots = self.explorer.as_ref().map(|e| e.tree.root.clone()).into_iter().chain(self.repo().map(|r| r.root.clone()));
        roots
            .filter_map(|r| path.strip_prefix(r).ok().map(|p| p.display().to_string()))
            .next()
            .unwrap_or_else(|| path.display().to_string())
    }

    /// The agent a comment goes to: the agent pane on the left of moater, else the first
    /// agent of the selected repo.
    fn comment_target(&self) -> Option<(String, String)> {
        self.herdr.left_agent().or_else(|| {
            let p = self.repo()?.agents.first()?;
            Some((p.id.clone(), p.agent.clone().unwrap_or_default()))
        })
    }

    /// Open the comment box on the selected lines. The quote is taken now, so a refresh
    /// while you type does not change it.
    fn open_comment(&mut self) {
        let Some((a, c)) = self.selection else { return };
        let path = self.sel_path.clone().unwrap_or_else(|| self.quote_path());
        let Some((header, quote)) = quote_lines(&self.diff, a.min(c), a.max(c), self.viewing.is_none(), &path) else {
            self.selection = None;
            self.message = Some(("no lines here to comment on".into(), true));
            return;
        };
        let Some((target, agent)) = self.comment_target() else {
            self.message = Some(("no agent pane on the left of moater or in this repo".into(), true));
            return;
        };
        self.focus = Focus::Diff;
        self.comment = Some(CommentBox {
            editor: Editor::default(),
            header,
            quote,
            target,
            agent,
        });
    }

    /// Enter in the comment box: type the header, quote and comment into the agent's input
    /// (not submitted) and move the focus there, so the user reads it and presses Enter.
    fn send_comment(&mut self) {
        let Some(c) = &self.comment else { return };
        let result = send::send(self.herdr.bin(), &c.target, Some(&c.header), &c.quote, &c.editor.text());
        match result {
            Ok(()) => {
                let _ = self.herdr.focus_agent(&c.target);
                self.message = Some((format!("comment put in the {} input: press Enter there to send it", c.agent), false));
                self.comment = None;
                self.reload_diff();
            }
            // Part of the text is in the input: close the box so Enter cannot type it twice.
            Err(e) if e.partial => {
                self.message = Some((e.message, true));
                self.comment = None;
                self.reload_diff();
            }
            // Nothing was typed: the box stays open, so the comment is not lost.
            Err(e) => self.message = Some((e.message, true)),
        }
    }

    /// Text pasted into the comment box.
    pub fn on_paste(&mut self, text: &str) {
        if let Some(c) = self.comment.as_mut() {
            c.editor.insert(&crate::quote::sanitize(text));
        }
    }

    /// A click at column `col` of the tab bar: on a tab's `×` it closes the tab, elsewhere
    /// it shows the tab; a click on the preview keeps it open.
    fn click_tab(&mut self, col: usize, width: usize) {
        let bar = self.tabs.bar(self.viewing.as_deref(), width);
        let Some(span) = bar.iter().find(|s| (s.start..s.start + s.width).contains(&col)) else { return };
        match span.index {
            Some(i) if span.on_close(col) => self.close_tab(Some(i)),
            Some(i) => self.switch_tab(i),
            None => self.pin_shown(),
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        let order = [Focus::Repos, Focus::Files, Focus::Diff];
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let step = if forward { 1 } else { order.len() - 1 };
        self.focus = order[(i + step) % order.len()];
    }

    fn move_by(&mut self, n: usize, down: bool) {
        match self.focus {
            Focus::Repos => {
                let (repo, agent) = step_row(&self.repos, (self.repo_sel, self.agent_sel), n, down);
                self.agent_sel = agent;
                if repo != self.repo_sel {
                    self.repo_sel = repo;
                    self.file_sel = 0;
                    self.reload_diff();
                }
            }
            Focus::Files => self.select_file(n, down),
            Focus::Diff => self.scroll_by(n, down),
        }
    }

    fn select_file(&mut self, n: usize, down: bool) {
        let last = self.repo().map_or(0, |r| r.files.len().saturating_sub(1));
        let next = if down {
            (self.file_sel + n).min(last)
        } else {
            self.file_sel.saturating_sub(n)
        };
        // Moving in the file list leaves the file view, even at the end of the list.
        let left_view = self.viewing.take().is_some();
        if next != self.file_sel || left_view {
            self.file_sel = next;
            self.reload_diff();
        }
    }

    fn scroll_by(&mut self, n: usize, down: bool) {
        self.scroll = if down {
            (self.scroll + n).min(self.max_scroll())
        } else {
            self.scroll.saturating_sub(n)
        };
    }

    fn jump_hunk(&mut self, forward: bool) {
        let target = if forward {
            self.hunks.iter().find(|h| **h > self.scroll)
        } else {
            self.hunks.iter().rev().find(|h| **h < self.scroll)
        };
        if let Some(h) = target {
            self.scroll = (*h).min(self.max_scroll());
        }
    }

    /// Switch between hunks and the whole file, keeping the top line where it was.
    fn toggle_full(&mut self) {
        if self.viewing.is_some() {
            return;
        }
        let top = self
            .diff
            .get(self.scroll..)
            .and_then(|rest| rest.iter().find_map(|l| l.new));
        self.full = !self.full;
        self.reload_diff();
        if let Some(i) = top.and_then(|n| self.diff.iter().position(|l| l.new >= Some(n))) {
            self.scroll = i.min(self.max_scroll());
        }
    }

    /// Move the herdr focus to the selected agent's pane. This changes the focus only; nothing
    /// is typed into the pane.
    fn focus_agent(&mut self) {
        let Some(p) = self.agent().cloned() else {
            return;
        };
        let name = p.agent.as_deref().unwrap_or("agent");
        self.message = Some(match self.herdr.focus_agent(&p.id) {
            Ok(()) => (format!("focused {name} {} ({})", p.title, p.id), false),
            Err(e) => (e, true),
        });
    }

    fn toggle_scope(&mut self) {
        self.scope = self.scope.next();
        self.rescope();
    }

    /// Line to open the editor at: the top line in the diff view, else the first added line.
    fn editor_line(&self) -> Option<u32> {
        if self.focus == Focus::Diff {
            return self.diff.get(self.scroll..)?.iter().find_map(|l| l.new);
        }
        let first_add = self.diff.iter().find(|l| l.kind == Kind::Add);
        first_add
            .or_else(|| self.diff.iter().find(|l| l.new.is_some()))
            .and_then(|l| l.new)
    }

    fn open_editor(&mut self) {
        // The Explorer with nothing shown has no file on screen to edit.
        if self.mode == Mode::Explorer && self.viewing.is_none() {
            return;
        }
        let viewed = self.viewing.as_ref().map(|p| {
            let dir = p.parent().map_or_else(|| PathBuf::from("/"), PathBuf::from);
            (dir, p.display().to_string())
        });
        let Some((root, rel)) = viewed.or_else(|| {
            self.repo()
                .zip(self.file())
                .map(|(r, f)| (r.root.clone(), f.path.clone()))
        }) else {
            return;
        };
        let path = root.join(&rel);
        if !path.is_file() {
            self.message = Some((format!("{rel} is not in the worktree (deleted?)"), true));
            return;
        }
        let editor = herdr::editor_from_env();
        let result = herdr::editor_command(&editor, &path, self.editor_line())
            .and_then(|cmd| self.herdr.open_in_split(&root, &cmd));
        self.message = Some(match result {
            Ok(()) => (format!("opened {rel} in {editor}"), false),
            Err(e) => (e, true),
        });
    }
}

/// The lines `lo..=hi` of a diff or file view as a quote for the agent: a header naming
/// the file and the lines (`src/app.rs:31-33`) and the quoted lines. In a diff the lines
/// keep their `+`/`-`/space sign; a file view's lines lose their shared indent. Hunk and
/// meta lines are left out. `None` when nothing is left to quote.
pub fn quote_lines(lines: &[Line], lo: usize, hi: usize, diff_view: bool, path: &str) -> Option<(String, Vec<String>)> {
    let picked: Vec<&Line> = lines
        .get(lo..=hi.min(lines.len().checked_sub(1)?))?
        .iter()
        .filter(|l| matches!(l.kind, Kind::Context | Kind::Add | Kind::Del))
        .collect();
    if picked.is_empty() {
        return None;
    }
    let span = |nums: Vec<u32>| match (nums.iter().min(), nums.iter().max()) {
        (Some(a), Some(b)) if a == b => Some(format!("{a}")),
        (Some(a), Some(b)) => Some(format!("{a}-{b}")),
        _ => None,
    };
    let header = match span(picked.iter().filter_map(|l| l.new).collect()) {
        Some(s) => format!("{path}:{s}"),
        // Only removed lines: they have old numbers only.
        None => format!("{path}:{} (removed lines)", span(picked.iter().filter_map(|l| l.old).collect()).unwrap_or_default()),
    };
    let quote = if diff_view {
        picked
            .iter()
            .map(|l| {
                let sign = match l.kind {
                    Kind::Add => '+',
                    Kind::Del => '-',
                    _ => ' ',
                };
                format!("{sign}{}", l.text).trim_end().to_string()
            })
            .collect()
    } else {
        crate::quote::dedent(&picked.iter().map(|l| l.text.clone()).collect::<Vec<_>>())
    };
    Some((header, quote))
}

/// One step of the Repos list cursor, which walks each repo row and then its agent rows.
/// `(repo, None)` is the repo row; `(repo, Some(i))` is its agent `i`. Stops at both ends.
fn step_row(
    repos: &[Repo],
    (mut repo, mut agent): (usize, Option<usize>),
    n: usize,
    down: bool,
) -> (usize, Option<usize>) {
    let agents = |r: usize| repos.get(r).map_or(0, |r| r.agents.len());
    for _ in 0..n {
        (repo, agent) = if down {
            match agent {
                Some(a) if a + 1 < agents(repo) => (repo, Some(a + 1)),
                None if agents(repo) > 0 => (repo, Some(0)),
                _ if repo + 1 < repos.len() => (repo + 1, None),
                _ => (repo, agent),
            }
        } else {
            match agent {
                Some(0) => (repo, None),
                Some(a) => (repo, Some(a - 1)),
                None if repo > 0 => (repo - 1, agents(repo - 1).checked_sub(1)),
                None => (repo, None),
            }
        };
    }
    (repo, agent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn file_node(name: &str) -> tree::Node {
        tree::Node {
            rel: PathBuf::from(name),
            name: name.into(),
            dir: false,
            ignored: false,
            depth: 0,
            open: false,
        }
    }

    /// An app in the Explorer on a root that does not exist, with these tree rows.
    fn explorer_app(root: &str, rows: Vec<tree::Node>) -> App {
        let mut app = App::new(Herdr::from_env());
        app.mode = Mode::Explorer;
        app.explorer_rows = 10;
        app.explorer = Some(Explorer {
            tree: Tree { root: PathBuf::from(root), rows },
            sel: 0,
            search: None,
            last: None,
            top: 0,
        });
        app
    }

    fn search(app: &mut App, files: &[&str]) {
        let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
        let hits = (0..files.len()).collect();
        app.explorer.as_mut().unwrap().search = Some(Search { query: String::new(), files, hits, sel: 0 });
    }

    #[test]
    fn enter_on_a_hit_missing_from_the_tree_shows_that_hit() {
        let mut app = explorer_app("/nonexistent-root", vec![file_node("a.rs")]);
        search(&mut app, &["new.rs"]);
        app.explorer_activate();
        assert_eq!(app.viewing, Some(PathBuf::from("/nonexistent-root/new.rs")));
        assert_eq!(app.tabs.find(Path::new("/nonexistent-root/a.rs")), None);
    }

    #[test]
    fn enter_with_no_hits_does_nothing() {
        let mut app = explorer_app("/nonexistent-root", vec![file_node("a.rs")]);
        search(&mut app, &[]);
        app.explorer_activate();
        assert_eq!(app.viewing, None);
        assert!(app.tabs.open.is_empty());
    }

    #[test]
    fn tabs_of_one_root_do_not_move_to_another() {
        let mut app = explorer_app("/nonexistent-a", Vec::new());
        app.tabs.pin(Path::new("/nonexistent-a/x.rs"), None);
        app.set_mode(Mode::Diff);
        app.here.root = Some(PathBuf::from("/nonexistent-b"));
        app.set_mode(Mode::Explorer);
        assert_eq!(app.explorer.as_ref().unwrap().tree.root, PathBuf::from("/nonexistent-b"));
        assert!(app.tabs.open.is_empty());
    }

    #[test]
    fn a_new_search_starts_at_the_top_of_the_list() {
        let mut app = explorer_app("/nonexistent-root", Vec::new());
        app.explorer.as_mut().unwrap().top = 40;
        app.open_search();
        assert_eq!(app.explorer.as_ref().unwrap().top, 0);
    }

    #[test]
    fn e_in_the_explorer_with_no_file_shown_opens_nothing() {
        let mut app = explorer_app("/nonexistent-root", Vec::new());
        let mut r = repo(&[], &[]);
        r.files.push(FileChange {
            status: " M".into(),
            path: "changed.rs".into(),
            orig_path: None,
            added: Some(1),
            removed: Some(0),
        });
        app.repos = vec![r];
        app.open_editor();
        assert_eq!(app.message, None);
    }

    /// An app with a five-line diff and no herdr pane, so no comment target exists and
    /// nothing is ever typed into a real pane.
    fn diff_app() -> App {
        let mut herdr = Herdr::from_env();
        herdr.self_pane = None;
        let mut app = App::new(herdr);
        let l = |kind, n: Option<u32>, text: &str| Line { kind, old: n, new: n, text: text.into() };
        app.diff = vec![
            l(Kind::Hunk, None, "@@"),
            l(Kind::Context, Some(1), "a"),
            l(Kind::Context, Some(2), "b"),
            l(Kind::Context, Some(3), "c"),
            l(Kind::Context, Some(4), "d"),
        ];
        app.diff_rows = 10;
        app
    }

    /// `diff_app` with a repo of two changed files, `a.rs` shown, and one Claude agent, so a
    /// comment box can open. The agent id is fake: a test never sends.
    fn comment_app() -> App {
        let mut app = diff_app();
        let file = |p: &str| crate::git::FileChange { status: " M".into(), path: p.into(), orig_path: None, added: None, removed: None };
        let mut r = repo(&[], &[]);
        r.files = vec![file("a.rs"), file("b.rs")];
        r.agents = vec![Pane {
            id: "test:none".into(),
            workspace: String::new(),
            tab: String::new(),
            dir: String::new(),
            agent: Some("claude".into()),
            status: String::new(),
            title: String::new(),
        }];
        app.repos = vec![r];
        app
    }

    #[test]
    fn the_wheel_over_the_left_column_keeps_an_open_comment_box() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let mut app = comment_app();
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.on_key(key(KeyCode::Char('v')));
        app.on_key(key(KeyCode::Char('c')));
        assert!(app.comment.is_some());
        let wheel = MouseEvent { kind: MouseEventKind::ScrollDown, column: 5, row: 5, modifiers: KeyModifiers::NONE };
        app.on_mouse(wheel, 20, 10, 80);
        assert_eq!(app.file_sel, 0);
        assert!(app.selection.is_some(), "the box is drawn only with a selection");
    }

    #[test]
    fn the_comment_header_names_the_file_the_lines_came_from() {
        let mut app = comment_app();
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.on_key(key(KeyCode::Char('v')));
        // A refresh while lines are selected moves the file cursor (a.rs was committed).
        app.file_sel = 1;
        app.on_key(key(KeyCode::Char('c')));
        assert_eq!(app.comment.as_ref().map(|c| c.header.as_str()), Some("a.rs:1"));
    }

    #[test]
    fn esc_on_a_selection_reloads_the_diff() {
        let mut app = comment_app();
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.on_key(key(KeyCode::Char('v')));
        app.on_key(key(KeyCode::Esc));
        // The repo root does not exist, so the reload leaves no lines.
        assert!(app.diff.is_empty());
    }

    #[test]
    fn a_release_over_the_left_column_opens_no_comment() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = comment_app();
        let at = |kind, column| MouseEvent { kind, column, row: 2, modifiers: KeyModifiers::NONE };
        let text_col = 21 + ui::GUTTER as u16 + 5;
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), text_col), 20, 10, 80);
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 5), 20, 10, 80);
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 5), 20, 10, 80);
        assert!(app.comment.is_none());
    }

    #[test]
    fn v_selects_lines_and_esc_clears_them() {
        let mut app = diff_app();
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        app.on_key(key(KeyCode::Char('v')));
        // The hunk line cannot be quoted, so the selection starts on the line after it.
        assert_eq!(app.selection, Some((1, 1)));
        assert_eq!(app.focus, Focus::Diff);
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.selection, Some((1, 3)));
        // No agent to send to: the box stays closed and the selection is kept.
        app.on_key(key(KeyCode::Char('c')));
        assert!(app.comment.is_none());
        assert_eq!(app.selection, Some((1, 3)));
        assert!(app.message.as_ref().is_some_and(|(_, err)| *err));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.selection, None);
    }

    #[test]
    fn a_mouse_drag_selects_lines() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let mut app = diff_app();
        let at = |kind, row| MouseEvent { kind, column: 30, row, modifiers: KeyModifiers::NONE };
        // Left side 20 columns wide; screen row 1 is the first diff line.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 2), 20, 10, 80);
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), 4), 20, 10, 80);
        assert_eq!(app.selection, Some((1, 3)));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 4), 20, 10, 80);
        assert_eq!(app.selection, Some((1, 3)));
        // A click on a line number selects that line for a comment.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 2), 20, 10, 80);
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 2), 20, 10, 80);
        assert_eq!(app.selection, Some((1, 1)));
        // A plain click on the text, after the line numbers, clears the selection.
        let text_col = 21 + ui::GUTTER as u16 + 5;
        let click = |kind| MouseEvent { kind, column: text_col, row: 2, modifiers: KeyModifiers::NONE };
        app.on_mouse(click(MouseEventKind::Down(MouseButton::Left)), 20, 10, 80);
        app.on_mouse(click(MouseEventKind::Up(MouseButton::Left)), 20, 10, 80);
        assert_eq!(app.selection, None);
    }

    #[test]
    fn quote_lines_names_the_lines_and_keeps_diff_signs() {
        let l = |kind, old, new, text: &str| Line { kind, old, new, text: text.into() };
        let lines = vec![
            l(Kind::Hunk, None, None, "@@ -1,3 +1,3 @@"),
            l(Kind::Context, Some(30), Some(30), "    keep"),
            l(Kind::Del, Some(31), None, "    old"),
            l(Kind::Add, None, Some(31), "    new"),
            l(Kind::Context, Some(32), Some(32), "    end"),
        ];
        let (h, q) = quote_lines(&lines, 0, 3, true, "src/a.rs").unwrap();
        assert_eq!(h, "src/a.rs:30-31");
        assert_eq!(q, ["     keep", "-    old", "+    new"]);
        let (h, q) = quote_lines(&lines, 2, 2, true, "src/a.rs").unwrap();
        assert_eq!((h.as_str(), q), ("src/a.rs:31 (removed lines)", vec!["-    old".to_string()]));
        let (h, q) = quote_lines(&lines, 3, 4, false, "src/a.rs").unwrap();
        assert_eq!((h.as_str(), q), ("src/a.rs:31-32", vec!["new".to_string(), "end".to_string()]));
        assert_eq!(quote_lines(&lines, 0, 0, true, "src/a.rs"), None);
        assert_eq!(quote_lines(&lines, 9, 9, true, "src/a.rs"), None);
    }

    #[test]
    fn tree_scroll_moves_only_when_the_cursor_leaves_the_screen() {
        let rows = (0..100)
            .map(|i| tree::Node {
                rel: PathBuf::from(format!("f{i}")),
                name: format!("f{i}"),
                dir: false,
                ignored: false,
                depth: 0,
                open: false,
            })
            .collect();
        let mut app = App::new(Herdr::from_env());
        app.explorer_rows = 10;
        app.explorer = Some(Explorer {
            tree: Tree { root: PathBuf::from("/nonexistent"), rows },
            sel: 0,
            search: None,
            last: None,
            top: 0,
        });
        let top = |app: &App| app.explorer.as_ref().unwrap().top;
        let set_sel = |app: &mut App, i| app.explorer.as_mut().unwrap().sel = i;
        for _ in 0..15 {
            app.explorer_move(1, true);
        }
        assert_eq!(top(&app), 6);
        app.explorer_move(1, false);
        assert_eq!(top(&app), 6, "a step inside the screen does not scroll");
        set_sel(&mut app, 9);
        app.follow(true);
        assert_eq!(top(&app), 6, "a jump to a row on screen does not scroll");
        set_sel(&mut app, 50);
        app.follow(true);
        assert_eq!(top(&app), 47, "a jump off screen shows the row a third down");
        set_sel(&mut app, 99);
        app.follow(true);
        assert_eq!(top(&app), 90, "the list never scrolls past its end");
    }

    fn repo(tabs: &[&str], workspaces: &[&str]) -> Repo {
        Repo {
            root: PathBuf::from("/r"),
            name: "r".into(),
            branch: String::new(),
            tabs: tabs.iter().map(|s| s.to_string()).collect(),
            workspaces: workspaces.iter().map(|s| s.to_string()).collect(),
            agents: Vec::new(),
            files: Vec::new(),
            error: None,
        }
    }

    fn agent(id: &str) -> Pane {
        Pane {
            id: id.into(),
            workspace: String::new(),
            tab: String::new(),
            dir: String::new(),
            agent: Some("claude".into()),
            status: String::new(),
            title: String::new(),
        }
    }

    #[test]
    fn cursor_walks_repo_then_agent_rows() {
        let mut a = repo(&[], &[]);
        a.agents = vec![agent("w1:p1"), agent("w1:p2")];
        let b = repo(&[], &[]);
        let repos = [a, b];
        let rows = [(0, None), (0, Some(0)), (0, Some(1)), (1, None)];
        for pair in rows.windows(2) {
            assert_eq!(step_row(&repos, pair[0], 1, true), pair[1]);
            assert_eq!(step_row(&repos, pair[1], 1, false), pair[0]);
        }
        assert_eq!(step_row(&repos, (1, None), 1, true), (1, None));
        assert_eq!(step_row(&repos, (0, None), 1, false), (0, None));
        assert_eq!(step_row(&repos, (0, None), 3, true), (1, None));
    }

    #[test]
    fn scope_filters_by_tab_then_workspace() {
        let here = Location {
            root: Some(PathBuf::from("/r")),
            tab: Some("w1:t1".into()),
            workspace: Some("w1".into()),
        };
        let mut elsewhere = repo(&["w1:t1"], &["w1"]);
        elsewhere.root = PathBuf::from("/other");
        assert!(in_scope(&repo(&[], &[]), Scope::Repo, &here));
        assert!(!in_scope(&elsewhere, Scope::Repo, &here));
        let same_tab = repo(&["w1:t1"], &["w1"]);
        let other_tab = repo(&["w1:t2"], &["w1"]);
        let other_ws = repo(&["w2:t1"], &["w2"]);
        assert!(in_scope(&same_tab, Scope::Tab, &here));
        assert!(!in_scope(&other_tab, Scope::Tab, &here));
        assert!(in_scope(&other_tab, Scope::Workspace, &here));
        assert!(!in_scope(&other_ws, Scope::Workspace, &here));
        assert!(in_scope(&other_ws, Scope::All, &here));
        // Outside herdr there is no tab, so nothing is filtered.
        assert!(in_scope(&other_ws, Scope::Tab, &Location::default()));
    }
}
