//! UI state and key handling.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

use crate::diff::{self, Kind, Line};
use crate::editor::{EditKey, Editor};
use crate::git::{self, FileChange};
use crate::find;
use crate::grep;
use crate::herdr::{self, Herdr, Pane};
use crate::highlight;
use crate::session::{self, Session};
use crate::tabs::{Tabs, Target};
use crate::tree::{self, Tree};
use crate::worker::{Location, Repo, Snapshot};
use crate::worktree::{self, Picker};
use crate::{send, ui};

/// The footer note when no agent pane can take a comment.
const NO_AGENT_NOTE: &str = "no agent pane on the left of moater or in this repo";

/// Largest file a file tab loads.
const MAX_VIEW_BYTES: u64 = 4 * 1024 * 1024;
/// Columns one horizontal scroll step moves the diff.
const HSCROLL_STEP: usize = 8;
/// Columns of context left of a found text that the view scrolled right to show.
const FIND_CONTEXT_COLS: usize = 8;
/// Rows one mouse wheel step moves.
const WHEEL_ROWS: usize = 3;
/// Quiet time after a key in a text search before git grep runs, so a word typed fast
/// starts one search, not one per letter.
pub const TEXT_SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
/// The env var that picks the view; herdr/pane.sh and herdr/repos.sh set it.
pub const VIEW_ENV: &str = "MOATER_VIEW";

/// What this moater process shows. Each view has its own herdr key, so neither is crowded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// The side split: a tab bar with the diff and open files, and the file tree.
    Diff,
    /// The overlay: every repo, worktree and agent, with the worktree and account keys.
    Repos,
}

impl View {
    /// The view for a `MOATER_VIEW` value. Anything but `repos` is the diff view, so an
    /// older pane.sh that sets nothing still opens the side split.
    pub fn from_env_value(value: Option<&str>) -> View {
        match value {
            Some("repos") => View::Repos,
            _ => View::Diff,
        }
    }
}

/// A question in the status bar, for the worktree keys. Each one keeps the main checkout
/// of the repo selected when it opened: the selection can change before the answer.
pub enum Prompt {
    /// The name of a new branch, for a worktree started from the main branch.
    NewBranch(String, PathBuf),
    /// The name of an existing branch, for a worktree that checks it out.
    OpenBranch(String, PathBuf),
    /// Yes or no: remove the worktree at this path.
    Remove(PathBuf, PathBuf),
}

impl Prompt {
    /// The main checkout the answer works on.
    pub fn main(&self) -> &Path {
        match self {
            Prompt::NewBranch(_, m) | Prompt::OpenBranch(_, m) | Prompt::Remove(_, m) => m,
        }
    }

    /// The question and the text typed so far.
    pub fn text(&self) -> (String, &str) {
        match self {
            Prompt::NewBranch(t, _) => ("new worktree, branch: ".into(), t),
            Prompt::OpenBranch(t, _) => ("worktree for existing branch: ".into(), t),
            Prompt::Remove(p, _) => {
                let name = p.file_name().map_or_else(
                    || p.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                (format!("remove worktree {name}? y / n"), "")
            }
        }
    }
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

/// The file tree of the side panel and its search, from v0.1.0's Explorer.
pub struct Explorer {
    pub tree: Tree,
    /// Selected tree row.
    pub sel: usize,
    /// The search, while one is open; it replaces the tree rows in the list.
    pub search: Option<Search>,
    /// First list row on screen. It moves only when the cursor leaves the screen, so the
    /// tree stays still while files open and tabs switch.
    pub top: usize,
    /// The last search looked for text, so the next one does too.
    text_mode: bool,
}

/// What a text search thread sends back: its number and its result.
type TextResult = (u64, Result<(Vec<grep::Hit>, bool), String>);

pub struct Search {
    pub query: String,
    /// Repo files, relative to the tree root, read when the search opens.
    pub files: Vec<String>,
    /// Indexes into `files`, best match first.
    pub hits: Vec<usize>,
    pub sel: usize,
    /// Text mode: the query is a text for git grep, not a file name.
    pub text: bool,
    /// The lines the last text search found, and whether there were more.
    pub text_hits: Vec<grep::Hit>,
    pub capped: bool,
    /// `text_hits` as a tree of folders, files and the matches of open files.
    pub text_rows: Vec<grep::Row>,
    /// Files of the tree whose matches show under them.
    open_files: HashSet<String>,
    /// A text search waits to start or runs.
    pub searching: bool,
    /// When the text search starts, after the debounce.
    due: Option<Instant>,
    /// Number of the newest text search; a result of an older one is dropped.
    run: u64,
    rx: Option<mpsc::Receiver<TextResult>>,
    /// The `git grep` of the newest text search while it runs: stopped when a newer one
    /// starts or the search closes, so typed letters do not pile up processes.
    child: Option<std::process::Child>,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.stop_text();
    }
}

impl Search {
    fn new(files: Vec<String>, text: bool) -> Self {
        let hits = tree::search(&files, "");
        Self {
            query: String::new(),
            files,
            hits,
            sel: 0,
            text,
            text_hits: Vec::new(),
            capped: false,
            text_rows: Vec::new(),
            open_files: HashSet::new(),
            searching: false,
            due: None,
            run: 0,
            rx: None,
            child: None,
        }
    }

    /// Stop the running text search, if any.
    fn stop_text(&mut self) {
        if let Some(child) = self.child.take() {
            grep::stop(child);
        }
    }

    /// Start the text search for the query in `root`, after stopping the one before. Its
    /// result comes on `rx`, tagged with `run`.
    fn start_text(&mut self, root: &Path) {
        self.stop_text();
        let (tx, rx) = mpsc::channel();
        let (run, q) = (self.run, grep::parse(&self.query));
        self.rx = Some(rx);
        if q.text.is_empty() {
            let _ = tx.send((run, Ok((Vec::new(), false))));
            return;
        }
        let mut child = match grep::spawn(root, &q) {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send((run, Err(e)));
                return;
            }
        };
        let Some(out) = child.stdout.take() else {
            grep::stop(child);
            let _ = tx.send((run, Err("git grep: no output".into())));
            return;
        };
        self.child = Some(child);
        thread::spawn(move || {
            let _ = tx.send((run, Ok(grep::read(out))));
        });
    }

    /// Rows the list shows: hits of the current mode.
    fn len(&self) -> usize {
        if self.text {
            self.text_rows.len()
        } else {
            self.hits.len()
        }
    }

    /// The file and line under the cursor, relative to the root.
    fn selected(&self) -> Option<(PathBuf, Option<u32>)> {
        if self.text {
            let h = match &self.text_rows.get(self.sel)?.kind {
                grep::RowKind::Dir(_) => return None,
                grep::RowKind::File { first, .. } => &self.text_hits[*first],
                grep::RowKind::Match(i) => &self.text_hits[*i],
            };
            Some((PathBuf::from(&h.path), Some(h.line)))
        } else {
            let i = *self.hits.get(self.sel)?;
            Some((PathBuf::from(&self.files[i]), None))
        }
    }

    /// The new text hits, as a tree.
    fn set_text_hits(&mut self, hits: Vec<grep::Hit>, capped: bool) {
        self.text_hits = hits;
        self.capped = capped;
        self.text_rows = grep::tree_rows(&self.text_hits, &self.open_files);
        self.sel = self.sel.min(self.text_rows.len().saturating_sub(1));
    }

    /// The file row under the cursor, or the file of the match row under it.
    fn cursor_file(&self) -> Option<(usize, String, bool, usize)> {
        let row = self.text_rows.get(self.sel)?;
        let at = match row.kind {
            grep::RowKind::Match(_) => self.text_rows[..self.sel]
                .iter()
                .rposition(|r| matches!(r.kind, grep::RowKind::File { .. }))?,
            _ => self.sel,
        };
        match &self.text_rows[at].kind {
            grep::RowKind::File {
                path, open, count, ..
            } => Some((at, path.clone(), *open, *count)),
            _ => None,
        }
    }

    /// Show or hide the matches of the file under the cursor; the cursor goes to its row.
    fn fold_file(&mut self, open: bool) {
        let Some((at, path, _, _)) = self.cursor_file() else {
            return;
        };
        if open {
            self.open_files.insert(path);
        } else {
            self.open_files.remove(&path);
        }
        self.text_rows = grep::tree_rows(&self.text_hits, &self.open_files);
        self.sel = at;
    }

    /// The query changed: file names filter at once, a text search waits for the debounce.
    fn changed(&mut self, now: Instant) {
        self.sel = 0;
        if self.text {
            self.run += 1;
            self.searching = true;
            self.due = Some(now + TEXT_SEARCH_DEBOUNCE);
        } else {
            self.hits = tree::search(&self.files, &self.query);
        }
    }
}

impl Explorer {
    fn new(root: PathBuf) -> Self {
        Self {
            tree: Tree::load(root),
            sel: 0,
            search: None,
            top: 0,
            text_mode: false,
        }
    }

    /// Rows of the list: search hits while searching, else tree rows.
    pub fn list_len(&self) -> usize {
        self.search.as_ref().map_or(self.tree.rows.len(), Search::len)
    }

    pub fn list_sel(&self) -> usize {
        self.search.as_ref().map_or(self.sel, |s| s.sel)
    }

    /// The file under the list cursor, relative to the root, and the line of a text hit.
    fn selected_file(&self) -> Option<(PathBuf, Option<u32>)> {
        match &self.search {
            Some(s) => s.selected(),
            None => self
                .tree
                .rows
                .get(self.sel)
                .filter(|n| !n.dir)
                .map(|n| (n.rel.clone(), None)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// The repos view's list; the diff view never has it.
    Repos,
    /// The changed-files list, open over the Diff tab.
    Files,
    /// The shown tab: the diff or a file.
    Diff,
    /// The file tree (and its search, while one is open).
    Tree,
}

/// Which repos the repos view lists: the repo moater runs in, those with a pane in this
/// tab or this workspace, or all. The diff view stays on `Repo`.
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
        // The repo here and its worktrees.
        Scope::Repo => here.root.as_ref().is_none_or(|r| &repo.main_root == r),
        Scope::Tab => here.tab.as_ref().is_none_or(|t| repo.tabs.contains(t)),
        Scope::Workspace => here
            .workspace
            .as_ref()
            .is_none_or(|w| repo.workspaces.contains(w)),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    Refresh,
    /// Move the herdr focus to this agent pane, then quit: the repos overlay closes.
    Focus(String),
    /// Replace this process with the account picker, in the same overlay.
    Exec(Picker),
}

/// `path` as a path from `base`, with `..` where it lies outside: worktrees can live
/// beside the main checkout or anywhere else. `.` for `base` itself.
pub fn relative(path: &Path, base: &Path) -> String {
    let (p, b): (Vec<_>, Vec<_>) = (path.components().collect(), base.components().collect());
    let common = p.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out = PathBuf::new();
    for _ in common..b.len() {
        out.push("..");
    }
    out.extend(&p[common..]);
    if out.as_os_str().is_empty() { ".".into() } else { out.display().to_string() }
}

/// What a finished worktree command reports: the status message and, when Claude is to
/// start in the new worktree, the account picker to run.
type JobResult = Result<(String, Option<Picker>), String>;

/// The diff key of the Diff tab and its scroll, kept while a file tab shows.
type DiffPos = ((PathBuf, String, bool), usize, usize);

/// The find bar (`ctrl+f`): the text, where it occurs in the shown lines, and the
/// current match.
pub struct Find {
    pub text: String,
    pub matches: Vec<find::Match>,
    pub cur: usize,
    /// The hash of the text and the lines `matches` was found in: a refresh that brings the
    /// same lines does not search them again.
    searched: Option<u64>,
}

pub struct App {
    herdr: Herdr,
    pub view: View,
    all: Vec<Repo>,
    /// The repos the current scope shows.
    pub repos: Vec<Repo>,
    pub scope: Scope,
    here: Location,
    /// The repo of the folder moater runs in, else that folder: the panel root before the
    /// first refresh and outside a repo. Found once, since the folder does not change and
    /// the root is asked every frame.
    fallback_root: PathBuf,
    pub repo_sel: usize,
    /// Agent row selected under the selected repo; `None` selects the repo row itself.
    pub agent_sel: Option<usize>,
    pub file_sel: usize,
    pub focus: Focus,
    /// The lines of the shown tab: the diff, or a file as numbered context lines.
    pub diff: Vec<Line>,
    /// The file the shown tab holds; `None` is the Diff tab.
    pub viewing: Option<PathBuf>,
    /// The shown file's lines cut into coloured pieces, one entry per line of `diff`.
    /// Computed on load because a block comment colours the lines after it.
    pub colored: Vec<Vec<(String, highlight::Tok)>>,
    /// Files kept open as tabs after the Diff tab.
    pub tabs: Tabs,
    /// The tree of the panel's root; built when the root is entered.
    pub explorer: Option<Explorer>,
    /// The tree shows on the right part of the panel.
    pub tree_shown: bool,
    /// The line a text search hit opened the file at, marked until another tab shows.
    pub cursor_line: Option<usize>,
    /// The repo the tabs and tree belong to; another repo brings its own.
    session_root: Option<PathBuf>,
    /// Where the per-repo state is saved; `None` (tests) saves and loads nothing.
    pub state_dir: Option<PathBuf>,
    /// The Diff tab's place, kept while a file tab shows.
    diff_pos: Option<DiffPos>,
    /// Lines selected to comment on: anchor and cursor, indexes into `diff`. While set,
    /// the lines are not reloaded, so the indexes keep their lines.
    pub selection: Option<(usize, usize)>,
    /// Where a mouse drag over the text started, and whether the press was on the line
    /// numbers.
    drag: Option<(usize, bool)>,
    /// The path for the comment header, taken when the selection starts: a refresh can move
    /// the file cursor while lines are selected.
    sel_path: Option<String>,
    pub comment: Option<CommentBox>,
    pub prompt: Option<Prompt>,
    /// A worktree command that runs in a thread (a fetch can take seconds); its result,
    /// read by `poll_job`.
    job: Option<mpsc::Receiver<JobResult>>,
    /// Repo root (or file), file path and view mode of the loaded lines; scroll resets
    /// when it changes.
    diff_key: Option<(PathBuf, String, bool)>,
    hunks: Vec<usize>,
    pub scroll: usize,
    pub hscroll: usize,
    pub full: bool,
    pub help: bool,
    /// The first line of the help shown: a short pane does not hold all of it.
    pub help_scroll: usize,
    /// Status bar message and whether it is an error.
    pub message: Option<(String, bool)>,
    pub updated: Option<Instant>,
    pub herdr_error: Option<String>,
    /// Select the repo the agent of this tab works in, on every refresh, until the user
    /// picks a repo: the agent can move into a worktree at any time.
    follow_agent: bool,
    /// Follow the tab's agent wherever it works (`a`). Without it only an agent the checkout
    /// moater opened on holds is followed: a shell focused in a worktree shows that worktree.
    follow_any_agent: bool,
    /// Comments typed into the agent input since moater was maximized; the footer
    /// shows them so the user knows what waits there unsent.
    pub comments_sent: usize,
    /// The agent those comments went to, for the footer.
    pub comments_to: String,
    /// Rows of text on screen (and of the tree list); main sets it from the terminal size
    /// before each draw.
    pub diff_rows: usize,
    /// Columns of line text on screen; main sets it with `diff_rows`.
    pub text_cols: usize,
    /// The open find bar.
    pub find: Option<Find>,
    /// The text of the last find bar, for the next `ctrl+f`.
    find_last: String,
    /// The worktree list (`w`), while it is open over the shown tab.
    pub checkouts: Option<Checkouts>,
    /// Checkouts git lists whose folder is gone, with their main checkout, from the last
    /// refresh.
    gone: Vec<(PathBuf, crate::git::Worktree)>,
}

/// The open worktree list: its filter text and the selected one of the rows it shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checkouts {
    pub query: String,
    /// Index into `App::checkout_hits`.
    pub sel: usize,
    /// The checkout at `sel`. Every refresh builds the rows again, and they can come in
    /// another order (an agent starts) or fewer, so `sel` is found again from this.
    pub root: Option<PathBuf>,
}

/// A row the worktree list shows, with the char indexes of its label and of its path that
/// the filter matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutHit {
    pub row: CheckoutRow,
    pub label_marks: Vec<usize>,
    pub rel_marks: Vec<usize>,
}

/// The name of a checkout for the user: its branch, or its folder name when it is detached.
fn checkout_label(root: &Path, branch: &str) -> String {
    if branch.is_empty() || branch.starts_with(git::DETACHED) {
        root.file_name().map_or_else(|| root.display().to_string(), |n| n.to_string_lossy().into_owned())
    } else {
        branch.to_string()
    }
}

/// One row of the worktree list: the main checkout or a worktree of the shown repo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutRow {
    pub root: PathBuf,
    /// The branch, or the folder name when the checkout is detached.
    pub label: String,
    /// The path from the main checkout, `.` for the main checkout itself.
    pub rel: String,
    /// The panel shows this checkout now.
    pub current: bool,
    /// Its folder is gone: listed, but it cannot be shown.
    pub gone: bool,
}

impl App {
    pub fn new(herdr: Herdr, view: View) -> Self {
        Self {
            herdr,
            view,
            all: Vec::new(),
            repos: Vec::new(),
            scope: Scope::Repo,
            here: Location::default(),
            fallback_root: std::env::current_dir()
                .ok()
                .map(|d| git::repo_root(&d).unwrap_or(d))
                .unwrap_or_else(|| PathBuf::from("/")),
            repo_sel: 0,
            agent_sel: None,
            file_sel: 0,
            focus: match view {
                View::Diff => Focus::Diff,
                View::Repos => Focus::Repos,
            },
            diff: Vec::new(),
            viewing: None,
            colored: Vec::new(),
            tabs: Tabs::default(),
            explorer: None,
            tree_shown: false,
            cursor_line: None,
            session_root: None,
            state_dir: None,
            diff_pos: None,
            selection: None,
            drag: None,
            sel_path: None,
            comment: None,
            prompt: None,
            job: None,
            diff_key: None,
            hunks: Vec::new(),
            scroll: 0,
            hscroll: 0,
            full: false,
            help: false,
            help_scroll: 0,
            message: None,
            updated: None,
            herdr_error: None,
            follow_agent: true,
            follow_any_agent: false,
            comments_sent: 0,
            comments_to: String::new(),
            diff_rows: 1,
            text_cols: 1,
            find: None,
            find_last: String::new(),
            checkouts: None,
            gone: Vec::new(),
        }
    }

    /// The rows of the worktree list, from the last refresh (no git call): the main checkout
    /// and the worktrees of the shown repo, then those whose folder is gone.
    pub fn checkout_rows(&self) -> Vec<CheckoutRow> {
        let Some(shown) = self.repo() else {
            return Vec::new();
        };
        let main = &shown.main_root;
        let row = |root: &Path, branch: &str, gone: bool| CheckoutRow {
            root: root.to_path_buf(),
            label: checkout_label(root, branch),
            rel: relative(root, main),
            current: !gone && root == shown.root,
            gone,
        };
        let mut rows: Vec<CheckoutRow> =
            self.repos.iter().filter(|r| &r.main_root == main).map(|r| row(&r.root, &r.branch, false)).collect();
        rows.extend(self.gone.iter().filter(|(m, _)| m == main).map(|(_, w)| row(&w.path, &w.branch, true)));
        rows
    }

    /// The rows the open worktree list shows. With no filter text: every row, in order.
    /// With one: the rows whose branch and path match it as the file search matches a path
    /// (each word in order, letters may be apart, case ignored), best first.
    pub fn checkout_hits(&self) -> Vec<CheckoutHit> {
        let query = self.checkouts.as_ref().map_or("", |c| c.query.as_str());
        let rows = self.checkout_rows();
        let whole = |row: CheckoutRow| CheckoutHit { row, label_marks: Vec::new(), rel_marks: Vec::new() };
        if query.trim().is_empty() {
            return rows.into_iter().map(whole).collect();
        }
        // The branch and the path as one text, so one word can match each; a word never
        // holds the space between them.
        let text = |r: &CheckoutRow| format!("{} {}", r.label, r.rel);
        let mut scored: Vec<(i64, usize, CheckoutRow)> = rows
            .into_iter()
            .enumerate()
            .filter_map(|(i, r)| tree::score(query, &text(&r)).map(|s| (s, i, r)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        scored
            .into_iter()
            .map(|(_, _, row)| {
                let n = row.label.chars().count();
                let (label_marks, rel): (Vec<usize>, Vec<usize>) =
                    tree::positions(query, &text(&row)).into_iter().partition(|&i| i < n);
                let rel_marks = rel.into_iter().filter_map(|i| i.checked_sub(n + 1)).collect();
                CheckoutHit { row, label_marks, rel_marks }
            })
            .collect()
    }

    /// `w`: open the worktree list on the shown checkout.
    fn open_checkouts(&mut self) {
        let rows = self.checkout_rows();
        if rows.is_empty() {
            self.message = Some(("no repo to list the worktrees of".into(), true));
            return;
        }
        // The changed-files list takes the same rows of the screen.
        if self.focus == Focus::Files {
            self.focus = Focus::Diff;
        }
        self.checkouts = Some(Checkouts::default());
        self.select_current_checkout();
    }

    /// Put the cursor of the open worktree list on row `i` of the rows it shows (the last
    /// one when `i` is past the end) and keep which checkout that is.
    fn select_checkout_row(&mut self, i: usize) {
        let hits = self.checkout_hits();
        if let Some(list) = self.checkouts.as_mut() {
            list.sel = i.min(hits.len().saturating_sub(1));
            list.root = hits.get(list.sel).map(|h| h.row.root.clone());
        }
    }

    /// Put the cursor of the open worktree list on the checkout the panel shows.
    fn select_current_checkout(&mut self) {
        let i = self.checkout_hits().iter().position(|h| h.row.current).unwrap_or(0);
        self.select_checkout_row(i);
    }

    /// After a refresh, put the cursor of the open worktree list back on the checkout it
    /// was on; when that one is gone, on the row at the same place.
    fn refind_checkout(&mut self) {
        let Some(list) = self.checkouts.as_ref() else {
            return;
        };
        let (sel, root) = (list.sel, list.root.clone());
        let i = root.and_then(|r| self.checkout_hits().iter().position(|h| h.row.root == r));
        self.select_checkout_row(i.unwrap_or(sel));
    }

    /// Keys of the open worktree list. It takes every key, like the other lists over the
    /// panel, so a key meant for it never scrolls the diff under it. Letters type into the
    /// filter, as in the tree's search, so the arrows and ctrl+n / ctrl+p move.
    fn checkouts_key(&mut self, k: KeyEvent, ctrl: bool) -> Action {
        let Some(list) = self.checkouts.as_mut() else {
            return Action::None;
        };
        match k.code {
            KeyCode::Char('c') if ctrl => return Action::Quit,
            KeyCode::Down => self.move_checkout(1, true),
            KeyCode::Up => self.move_checkout(1, false),
            KeyCode::Char('n') if ctrl => self.move_checkout(1, true),
            KeyCode::Char('p') if ctrl => self.move_checkout(1, false),
            KeyCode::Enter => self.pick_checkout(),
            // The first Esc only clears the text, so a long filter is not typed again to fix it.
            KeyCode::Esc if !list.query.is_empty() => {
                list.query.clear();
                self.select_current_checkout();
            }
            KeyCode::Esc => self.checkouts = None,
            KeyCode::Char('u') if ctrl => {
                list.query.clear();
                self.select_current_checkout();
            }
            KeyCode::Backspace => {
                list.query.pop();
                self.select_checkout_row(0);
            }
            KeyCode::Char(c) if !ctrl => {
                list.query.push(c);
                self.select_checkout_row(0);
            }
            _ => {}
        }
        Action::None
    }

    fn move_checkout(&mut self, n: usize, down: bool) {
        let Some(sel) = self.checkouts.as_ref().map(|c| c.sel) else {
            return;
        };
        self.select_checkout_row(if down { sel + n } else { sel.saturating_sub(n) });
    }

    /// Show the selected checkout of the worktree list in the panel. A checkout whose folder
    /// is gone has nothing to show, so the list stays open.
    fn pick_checkout(&mut self) {
        let Some(row) = self.checkouts.as_ref().and_then(|c| self.checkout_hits().into_iter().nth(c.sel)) else {
            return;
        };
        let row = row.row;
        if row.gone {
            self.message = Some((format!("{} no longer exists", row.rel), true));
            return;
        }
        let Some(i) = self.repos.iter().position(|r| r.root == row.root) else {
            return;
        };
        self.checkouts = None;
        // The user chose this checkout: the next refresh must not follow the agent away.
        self.follow_agent = false;
        if i != self.repo_sel {
            self.repo_sel = i;
            self.agent_sel = None;
            self.file_sel = 0;
            self.reload_diff();
        }
        self.enter_root();
        self.message = Some((format!("showing {}; a follows the agent again", row.label), false));
    }

    /// First row of the worktree list on screen, so the selected one shows.
    pub fn checkouts_offset(&self) -> usize {
        self.checkouts.as_ref().map_or(0, |c| (c.sel + 1).saturating_sub(ui::checkout_list_rows(self)))
    }

    /// The mouse over the open worktree list: the wheel moves it, a click on a row shows that
    /// checkout, a click anywhere else closes the list.
    fn checkouts_mouse(&mut self, kind: MouseEventKind, row: u16, on_list_cols: bool) {
        match kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                self.move_checkout(WHEEL_ROWS, kind == MouseEventKind::ScrollDown)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let picked = usize::from(row)
                    .checked_sub(usize::from(ui::TAB_BAR_ROWS) + 1)
                    .filter(|r| on_list_cols && *r < ui::checkout_list_rows(self))
                    .map(|r| self.checkouts_offset() + r);
                match picked {
                    Some(i) => {
                        self.select_checkout_row(i);
                        self.pick_checkout();
                    }
                    None => self.checkouts = None,
                }
            }
            _ => {}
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
        let first = self.updated.is_none();
        self.all = snap.repos;
        self.herdr_error = snap.error;
        self.here = snap.here;
        self.gone = snap.gone;
        self.updated = Some(Instant::now());
        let lost = self.rescope();
        if first {
            self.select_checkout_here();
        }
        // The checkout the user picked is gone (its worktree was removed): with nothing
        // picked any more, the panel follows the agent again, and says why it moved.
        let lost = lost.filter(|_| self.view == View::Diff && !self.follow_agent);
        if lost.is_some() {
            self.follow_agent = true;
        }
        self.follow_tab_agent();
        if let Some(gone) = lost {
            let other = self.repo().map_or_else(|| "nothing".to_string(), |r| checkout_label(&r.root, &r.branch));
            self.message = Some((format!("{gone} is gone; showing {other}"), false));
        }
        self.refind_checkout();
        self.enter_root();
        // The user can leave the maximized pane with herdr's own key: the count ends there.
        if self.comments_sent > 0 && !self.herdr.zoomed() {
            self.comments_sent = 0;
        }
    }

    /// Select the checkout moater opened in, which is the focused pane's folder: a worktree
    /// opened from there shows that worktree, not its main checkout.
    fn select_checkout_here(&mut self) {
        let Some(at) = self.here.checkout.clone() else {
            return;
        };
        if let Some(i) = self.repos.iter().position(|r| r.root == at)
            && i != self.repo_sel
        {
            self.repo_sel = i;
            self.agent_sel = None;
            self.file_sel = 0;
            self.reload_diff();
        }
    }

    /// Select the repo of the first agent in this tab, while `follow_agent` is on. Lines
    /// being selected or commented on, and an open worktree question, keep their repo.
    fn follow_tab_agent(&mut self) {
        if !self.follow_agent || self.busy() {
            return;
        }
        let Some(tab) = self.here.tab.clone() else {
            return;
        };
        // The checkout holds the agent when the agent works in it or its process runs in it
        // (a Claude in the main checkout that works in a worktree of it).
        let checkout = self.here.checkout.as_deref().map(crate::worker::resolved);
        let held = |r: &Repo, p: &Pane| match &checkout {
            Some(c) if !self.follow_any_agent => {
                crate::worker::resolved(&r.root) == *c || crate::worker::resolved(Path::new(&p.dir)).starts_with(c)
            }
            _ => true,
        };
        let Some(i) = self
            .repos
            .iter()
            .position(|r| r.agents.iter().any(|p| p.tab == tab && held(r, p)))
        else {
            return;
        };
        if i != self.repo_sel {
            self.repo_sel = i;
            self.agent_sel = None;
            self.file_sel = 0;
            self.reload_diff();
        }
    }

    /// Lines are selected or commented on, or a worktree question or the worktree list is
    /// open: the shown repo and lines must stay. The list's rows are the worktrees of the
    /// shown repo, so following an agent into another repo would change them under the user.
    fn busy(&self) -> bool {
        self.selection.is_some() || self.comment.is_some() || self.prompt.is_some() || self.checkouts.is_some()
    }

    /// Rebuild the visible repo list, keeping the selected repo and file when they still exist.
    /// Returns the name of the selected checkout when it is no longer in the list.
    fn rescope(&mut self) -> Option<String> {
        let keep_root = self.repo().map(|r| r.root.clone());
        let keep_label = self.repo().map(|r| checkout_label(&r.root, &r.branch));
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
        keep_label.filter(|_| same_repo.is_none())
    }

    /// Root the tree and tabs belong to: the selected repo, else the repo or folder moater
    /// runs in.
    pub fn panel_root(&self) -> PathBuf {
        self.repo()
            .map(|r| r.root.clone())
            .or_else(|| self.here.root.clone())
            .unwrap_or_else(|| self.fallback_root.clone())
    }

    /// Bring in the tree and tabs of the panel root when it changed (the agent moved into
    /// a worktree): the tabs of one repo never show over another. The tree keeps showing,
    /// and an open search opens again on the new root.
    pub fn enter_root(&mut self) {
        if self.view == View::Repos || self.busy() {
            return;
        }
        let root = self.panel_root();
        if self.session_root.as_ref() == Some(&root) {
            return;
        }
        let searching = self.explorer.as_ref().is_some_and(|e| e.search.is_some());
        self.session_root = Some(root.clone());
        self.tabs = Tabs::default();
        self.explorer = Some(Explorer::new(root.clone()));
        // A marked line belongs to the file of the checkout left behind.
        self.cursor_line = None;
        if self.viewing.is_some() {
            self.viewing = None;
            self.diff_key = None;
            self.reload_diff();
        }
        if let Some(s) = self.state_dir.as_deref().and_then(|d| session::load(d, &root)) {
            self.restore(s);
        }
        if searching {
            self.open_search();
        }
    }

    /// Bring back a saved session into the tree just built. Files and folders that are
    /// gone are left out.
    fn restore(&mut self, s: Session) {
        self.tabs.open = s.tabs.into_iter().filter(|t| t.path.is_file()).collect();
        if let Some(ex) = self.explorer.as_mut() {
            ex.tree.open_dirs_again(&s.open_dirs);
            if let Some(i) = s.sel.and_then(|rel| ex.tree.rows.iter().position(|n| n.rel == rel)) {
                ex.sel = i;
            }
            ex.top = s.top.min(ex.sel);
        }
        if let Some(path) = s.shown.filter(|p| p.is_file()) {
            self.show_path(path);
        }
    }

    /// The state file folder, the panel root and its state as JSON, to save; `None`
    /// before a root is entered or without a state folder.
    pub fn session(&self) -> Option<(PathBuf, PathBuf, String)> {
        let dir = self.state_dir.clone()?;
        let root = self.session_root.clone()?;
        let ex = self.explorer.as_ref()?;
        let mut tabs = self.tabs.open.clone();
        // The shown tab's position lives in the view until another tab shows.
        if let Some(i) = self.viewing.as_deref().and_then(|v| self.tabs.find(v)) {
            tabs[i].scroll = self.scroll;
            tabs[i].hscroll = self.hscroll;
        }
        let s = Session {
            tabs,
            shown: self.viewing.clone(),
            open_dirs: ex.tree.open_dirs(),
            sel: ex.tree.rows.get(ex.sel).map(|n| n.rel.clone()),
            top: ex.top,
        };
        Some((dir, root, session::to_json(&s)))
    }

    /// Re-read the shown file; the worker refresh calls this too, so agent edits show up.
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

    /// Load the lines of the shown tab, and find the open find bar's text in them again.
    fn reload_diff(&mut self) {
        self.reload_lines();
        self.refind_if_changed();
    }

    /// The hash of what the find's matches depend on: its text and the shown lines.
    fn find_hash(&self, text: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut h);
        for l in &self.diff {
            (l.kind as u8, &l.text).hash(&mut h);
        }
        h.finish()
    }

    /// Find the open find bar's text again, when the lines or the text changed since the
    /// last find. A refresh every 2 s mostly brings the same lines.
    fn refind_if_changed(&mut self) {
        let Some(text) = self.find.as_ref().map(|f| f.text.clone()) else {
            return;
        };
        let key = self.find_hash(&text);
        if self.find.as_ref().and_then(|f| f.searched) != Some(key) {
            self.refind(false);
        }
    }

    fn reload_lines(&mut self) {
        // Other lines come in, so a selection would point at the wrong ones.
        self.selection = None;
        // The repos view draws no diff: reading git for it would only cost time.
        if self.view == View::Repos {
            return;
        }
        if let Some(path) = self.viewing.clone() {
            return self.reload_viewed(path);
        }
        self.colored.clear();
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
        let base = self
            .repo()
            .and_then(|r| r.base.as_ref())
            .map(|(sha, _)| sha.clone());
        match git::diff(&root, &file, self.full, base.as_deref()) {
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

    /// Find the bar's text in the shown lines: a file's lines, or the file lines of a diff
    /// (not its hunk headers), in the text as drawn. `jump` puts the view on the first
    /// match from the top line on; else the current match keeps its number.
    fn refind(&mut self, jump: bool) {
        let Some(f) = self.find.as_mut() else {
            return;
        };
        let shown: Vec<(usize, String)> = self
            .diff
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l.kind, Kind::Context | Kind::Add | Kind::Del))
            .map(|(i, l)| (i, ui::clean(&l.text)))
            .collect();
        f.matches = find::find_all(shown.iter().map(|(i, t)| (*i, t.as_str())), &f.text);
        let text = f.text.clone();
        let key = self.find_hash(&text);
        let Some(f) = self.find.as_mut() else { return };
        f.searched = Some(key);
        if jump {
            f.cur = find::first_from(&f.matches, self.scroll);
            self.show_match();
        } else {
            f.cur = f.cur.min(f.matches.len().saturating_sub(1));
        }
    }

    /// Scroll so the current match is on screen: a third down when it was off screen,
    /// and sideways when it is past either edge.
    fn show_match(&mut self) {
        let Some(m) = self.find.as_ref().and_then(|f| f.matches.get(f.cur).copied()) else {
            return;
        };
        if m.line < self.scroll || m.line >= self.scroll + self.diff_rows {
            self.scroll = m.line.saturating_sub(self.diff_rows / 3).min(self.max_scroll());
        }
        let shown = ui::clean(&self.diff[m.line].text);
        let (start, end) = find::columns(&shown, m.start, m.end);
        if start < self.hscroll || end > self.hscroll + self.text_cols {
            self.hscroll = if end <= self.text_cols {
                0
            } else {
                start.saturating_sub(FIND_CONTEXT_COLS)
            };
        }
    }

    /// `ctrl+f`: open the find bar with the last text, and find it.
    fn open_find(&mut self) {
        self.focus = Focus::Diff;
        self.find = Some(Find {
            text: self.find_last.clone(),
            matches: Vec::new(),
            cur: 0,
            searched: None,
        });
        self.refind(true);
    }

    /// Keys of the open find bar. True when the key was taken; other keys (the page and
    /// sideways keys) go to the view.
    fn find_key(&mut self, k: KeyEvent, ctrl: bool) -> bool {
        let Some(f) = self.find.as_mut() else {
            return false;
        };
        match k.code {
            KeyCode::Esc => {
                self.find_last = std::mem::take(&mut f.text);
                self.find = None;
            }
            KeyCode::Enter | KeyCode::Down => {
                f.cur = find::step(f.cur, f.matches.len(), true);
                self.show_match();
            }
            KeyCode::Up => {
                f.cur = find::step(f.cur, f.matches.len(), false);
                self.show_match();
            }
            KeyCode::Backspace => {
                f.text.pop();
                self.refind(true);
            }
            KeyCode::Char('u') if ctrl => {
                f.text.clear();
                self.refind(true);
            }
            KeyCode::Char(c) if !ctrl => {
                f.text.push(c);
                self.refind(true);
            }
            _ => return false,
        }
        true
    }

    /// Move the help `n` lines, within its lines.
    fn scroll_help(&mut self, n: usize, down: bool) {
        let max = ui::help_max_scroll(self);
        self.help_scroll = if down { (self.help_scroll + n).min(max) } else { self.help_scroll.saturating_sub(n) };
    }

    fn max_scroll(&self) -> usize {
        self.diff.len().saturating_sub(self.diff_rows)
    }

    pub fn on_key(&mut self, k: KeyEvent) -> Action {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if self.help {
            let page = ui::help_rows(self);
            match k.code {
                KeyCode::Char('j') | KeyCode::Down => self.scroll_help(1, true),
                KeyCode::Char('k') | KeyCode::Up => self.scroll_help(1, false),
                KeyCode::PageDown => self.scroll_help(page, true),
                KeyCode::PageUp => self.scroll_help(page, false),
                _ => {
                    self.help = false;
                    self.help_scroll = 0;
                }
            }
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
        if self.prompt.is_some() {
            return self.prompt_key(k, ctrl);
        }
        if self.view == View::Diff && self.checkouts.is_some() {
            return self.checkouts_key(k, ctrl);
        }
        match self.view {
            View::Repos => self.repos_key(k, ctrl),
            View::Diff => self.diff_view_key(k, ctrl),
        }
    }

    /// Keys of the repos view: the list, the worktree and account keys.
    fn repos_key(&mut self, k: KeyEvent, ctrl: bool) -> Action {
        match k.code {
            KeyCode::Char('c') if ctrl => return Action::Quit,
            KeyCode::Char('q') | KeyCode::Esc => return Action::Quit,
            KeyCode::Char('r') => return Action::Refresh,
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1, true),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(1, false),
            KeyCode::Enter => return self.enter_repo_row(),
            KeyCode::Char('w') => self.toggle_scope(),
            KeyCode::Char('s') => return self.start_agent_here(),
            KeyCode::Char('x') => return self.move_agent(),
            KeyCode::Char('+') => self.ask(|main| Prompt::NewBranch(String::new(), main)),
            KeyCode::Char('o') => self.ask(|main| Prompt::OpenBranch(String::new(), main)),
            KeyCode::Char('D') => self.ask_remove(),
            KeyCode::Char('?') => self.help = true,
            _ => {}
        }
        Action::None
    }

    /// Enter in the repos view: go to the selected agent, or to the first agent of the
    /// selected repo. A repo with no agent has nowhere to go, so the list stays open.
    fn enter_repo_row(&self) -> Action {
        let target = self.agent().or_else(|| self.repo()?.agents.first());
        target.map_or(Action::None, |p| Action::Focus(p.id.clone()))
    }

    /// Keys of the diff view: the tabs, the diff or file, the changed-files list, the tree
    /// and the line comments.
    fn diff_view_key(&mut self, k: KeyEvent, ctrl: bool) -> Action {
        if self.focus == Focus::Diff
            && let Some((anchor, cursor)) = self.selection
        {
            let last = self.diff.len().saturating_sub(1);
            match k.code {
                KeyCode::Char('c') if ctrl => return Action::Quit,
                KeyCode::Char('j') | KeyCode::Down => {
                    self.select_to(anchor, (cursor + 1).min(last))
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.select_to(anchor, cursor.saturating_sub(1))
                }
                // A refresh skips the lines while some are selected, so load them now.
                KeyCode::Esc => self.reload_diff(),
                KeyCode::Char('c') | KeyCode::Enter => self.open_comment(),
                _ => {}
            }
            return Action::None;
        }
        if self.focus == Focus::Tree
            && let Some(action) = self.explorer_key(k, ctrl)
        {
            self.follow(true);
            return action;
        }
        if self.focus == Focus::Files && self.files_key(k) {
            return Action::None;
        }
        if self.focus == Focus::Diff && self.find_key(k, ctrl) {
            return Action::None;
        }
        let half = (self.diff_rows / 2).max(1);
        match k.code {
            KeyCode::Char('c') if ctrl => return Action::Quit,
            KeyCode::Char('f') if ctrl && self.focus != Focus::Tree => self.open_find(),
            KeyCode::Char('d') if ctrl => self.scroll_by(half, true),
            KeyCode::Char('u') if ctrl => self.scroll_by(half, false),
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('r') => {
                if let Some(ex) = self.explorer.as_mut() {
                    ex.tree.reload();
                    ex.sel = ex.sel.min(ex.tree.rows.len().saturating_sub(1));
                }
                return Action::Refresh;
            }
            KeyCode::Char('v') => self.start_selection(),
            KeyCode::Tab | KeyCode::BackTab => self.toggle_files(),
            KeyCode::Enter => self.pin_shown(),
            KeyCode::Esc => self.focus = Focus::Diff,
            KeyCode::Char('j') | KeyCode::Down => self.scroll_by(1, true),
            KeyCode::Char('k') | KeyCode::Up => self.scroll_by(1, false),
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
            KeyCode::Char(']') => self.step_tab(true),
            KeyCode::Char('[') => self.step_tab(false),
            KeyCode::Char('}') => self.step_file(true),
            KeyCode::Char('{') => self.step_file(false),
            KeyCode::Char('x') => self.close_tab(None),
            KeyCode::Char('t') => self.toggle_tree(),
            KeyCode::Char('/') => self.start_search(),
            KeyCode::Char('f') => self.toggle_full(),
            KeyCode::Char('z') => self.toggle_zoom(),
            KeyCode::Char('a') => {
                self.follow_agent = true;
                self.follow_any_agent = true;
                self.follow_tab_agent();
                self.enter_root();
                self.message = Some(("following the agent of this tab".into(), false));
            }
            KeyCode::Char('w') => self.open_checkouts(),
            KeyCode::Char('e') => self.open_editor(),
            KeyCode::Char('?') => self.help = true,
            _ => {}
        }
        Action::None
    }

    /// Keys of the open changed-files list. True when the key was taken; other keys go
    /// to the common keys.
    fn files_key(&mut self, k: KeyEvent) -> bool {
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => self.select_file(1, true),
            KeyCode::Char('k') | KeyCode::Up => self.select_file(1, false),
            KeyCode::Char('g') | KeyCode::Home => self.select_file(usize::MAX / 2, false),
            KeyCode::Char('G') | KeyCode::End => self.select_file(usize::MAX / 2, true),
            KeyCode::Enter | KeyCode::Esc | KeyCode::Tab | KeyCode::BackTab => {
                self.focus = Focus::Diff
            }
            _ => return false,
        }
        true
    }

    /// Tab: open the changed-files list over the Diff tab, or close it. In a file tab the
    /// list belongs to the Diff tab, so that tab shows first.
    fn toggle_files(&mut self) {
        if self.focus == Focus::Files {
            self.focus = Focus::Diff;
            return;
        }
        self.show_diff();
        self.focus = Focus::Files;
    }

    /// `{` `}`: the previous or next changed file, in the Diff tab, without the list.
    fn step_file(&mut self, down: bool) {
        self.show_diff();
        self.select_file(1, down);
    }

    /// `z` or the expand button: the moater pane takes the whole tab (herdr zoom), or
    /// goes back to its split.
    fn toggle_zoom(&mut self) {
        match self.herdr.toggle_zoom() {
            // A new maximized round counts its own comments.
            Ok(_) => self.comments_sent = 0,
            Err(e) => self.message = Some((e, true)),
        }
    }

    /// `t` or the tree button: show the tree on the right of the panel, or hide it.
    pub fn toggle_tree(&mut self) {
        if self.tree_shown {
            self.hide_tree();
            return;
        }
        if self.explorer.is_none() {
            self.session_root = None;
            self.enter_root();
        }
        self.tree_shown = true;
        self.focus = Focus::Tree;
        self.follow(true);
    }

    fn hide_tree(&mut self) {
        self.tree_shown = false;
        if let Some(ex) = self.explorer.as_mut() {
            ex.search = None;
        }
        self.focus = Focus::Diff;
    }

    /// Show the tree with the search open; ctrl+b t and `/` come here.
    pub fn start_search(&mut self) {
        if !self.tree_shown {
            self.toggle_tree();
        }
        self.open_search();
    }

    fn open_search(&mut self) {
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
        let files = tree::search_files(&ex.tree.root);
        ex.search = Some(Search::new(files, ex.text_mode));
        // The tree and the hits share the list scroll; hits start at the first.
        ex.top = 0;
        self.focus = Focus::Tree;
    }

    /// Show the file under the tree cursor as a preview tab, without moving the focus.
    fn preview(&mut self) {
        let Some(ex) = &self.explorer else { return };
        let Some((rel, line)) = ex.selected_file() else {
            return;
        };
        let path = ex.tree.root.join(rel);
        self.show_path(path);
        if let Some(n) = line {
            self.go_line(n);
        }
    }

    /// Mark line `n` (1-based) of the shown file and scroll it a third down the screen.
    fn go_line(&mut self, n: u32) {
        let i = (n as usize).saturating_sub(1).min(self.diff.len().saturating_sub(1));
        self.cursor_line = Some(i);
        self.scroll = i.saturating_sub(self.diff_rows / 3).min(self.max_scroll());
    }

    /// Start a text search whose debounce is over, and take in a finished one. True when
    /// something changed on screen. The main loop calls it after each input poll.
    pub fn tick(&mut self, now: Instant) -> bool {
        let Some(ex) = self.explorer.as_mut() else {
            return false;
        };
        let root = ex.tree.root.clone();
        let Some(s) = ex.search.as_mut() else {
            return false;
        };
        if s.due.is_some_and(|d| now >= d) {
            s.due = None;
            s.start_text(&root);
        }
        let Some((run, result)) = s.rx.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return false;
        };
        s.rx = None;
        // The output is read: reap git, which ended or stops at its next write.
        s.stop_text();
        if run != s.run {
            // An older text: the newer one is due or runs.
            return false;
        }
        s.searching = false;
        match result {
            Ok((hits, capped)) => s.set_text_hits(hits, capped),
            Err(e) => {
                s.set_text_hits(Vec::new(), false);
                self.message = Some((e, true));
            }
        }
        true
    }

    /// Keep the scroll position of the shown tab, to come back to it.
    fn save_scroll(&mut self) {
        match self.viewing.as_deref() {
            Some(v) => {
                if let Some(i) = self.tabs.find(v) {
                    self.tabs.open[i].scroll = self.scroll;
                    self.tabs.open[i].hscroll = self.hscroll;
                }
            }
            None => {
                self.diff_pos = self
                    .diff_key
                    .clone()
                    .map(|k| (k, self.scroll, self.hscroll))
            }
        }
    }

    /// Show `path` in a tab; an open tab comes back where it was scrolled.
    fn show_path(&mut self, path: PathBuf) {
        if self.viewing.as_ref() == Some(&path) {
            return;
        }
        self.save_scroll();
        self.cursor_line = None;
        if self.focus == Focus::Files {
            self.focus = Focus::Diff;
        }
        self.viewing = Some(path);
        self.reload_diff();
        if let Some(t) = self
            .viewing
            .as_deref()
            .and_then(|v| self.tabs.find(v))
            .map(|i| &self.tabs.open[i])
        {
            self.scroll = t.scroll.min(self.max_scroll());
            self.hscroll = t.hscroll;
        }
    }

    /// Show the Diff tab, where it was scrolled when it was left.
    fn show_diff(&mut self) {
        if self.viewing.is_none() {
            return;
        }
        self.save_scroll();
        self.cursor_line = None;
        self.viewing = None;
        self.reload_diff();
        if let Some((key, scroll, hscroll)) = self.diff_pos.take()
            && self.diff_key.as_ref() == Some(&key)
        {
            self.scroll = scroll.min(self.max_scroll());
            self.hscroll = hscroll;
        }
    }

    /// Keep the shown file open as a tab.
    fn pin_shown(&mut self) {
        if let Some(path) = self.viewing.clone() {
            self.tabs.pin(&path, None);
        }
    }

    /// Show file tab `i` and put the tree cursor on it.
    fn switch_tab(&mut self, i: usize) {
        let Some(path) = self.tabs.open.get(i).map(|t| t.path.clone()) else {
            return;
        };
        self.show_path(path.clone());
        if let Some(ex) = self.explorer.as_mut().filter(|e| e.search.is_none())
            && let Ok(rel) = path.strip_prefix(&ex.tree.root)
            && let Some(row) = ex.tree.reveal(rel)
        {
            ex.sel = row;
            self.follow(true);
        }
    }

    /// `[` `]`: the previous or next tab, the Diff tab first; a preview counts as after the
    /// last file tab. Both ends wrap.
    fn step_tab(&mut self, forward: bool) {
        let n = self.tabs.open.len() + 1;
        let at = match self.viewing.as_deref() {
            None => 0,
            Some(v) => self.tabs.find(v).map_or(n, |i| i + 1),
        };
        let next = match (forward, at) {
            (true, a) if a + 1 >= n => 0,
            (true, a) => a + 1,
            (false, 0) => n - 1,
            (false, a) => a - 1,
        };
        match next {
            0 => self.show_diff(),
            i => self.switch_tab(i - 1),
        }
    }

    /// Close file tab `i`, or the shown file when `None`; the next tab shows instead, or
    /// the Diff tab when no file tab is left. The Diff tab never closes.
    fn close_tab(&mut self, i: Option<usize>) {
        if i.is_none() && self.viewing.is_none() {
            return;
        }
        let i = i.or_else(|| self.viewing.as_deref().and_then(|v| self.tabs.find(v)));
        let next = match i {
            Some(i) => {
                let closing_shown =
                    self.viewing.as_deref() == Some(self.tabs.open[i].path.as_path());
                let next = self.tabs.close(i);
                if !closing_shown {
                    return;
                }
                next
            }
            // The preview: no tab to close, so the last tab shows.
            None => self.tabs.open.last().map(|t| t.path.clone()),
        };
        match next.and_then(|p| self.tabs.find(&p)) {
            Some(j) => {
                // The closed tab saves nothing to come back to, and the Diff tab keeps the
                // place it saved: a path in no tab makes the switch save neither.
                self.viewing = Some(PathBuf::new());
                self.switch_tab(j);
            }
            None => {
                // The closed tab has no place to keep; the Diff tab keeps its own.
                let keep = self.diff_pos.take();
                self.viewing = Some(PathBuf::new());
                self.diff_pos = keep;
                self.show_diff_from_closed();
            }
        }
    }

    /// The Diff tab after the last file tab closed, at the place it had.
    fn show_diff_from_closed(&mut self) {
        self.viewing = None;
        self.cursor_line = None;
        self.reload_diff();
        if let Some((key, scroll, hscroll)) = self.diff_pos.take()
            && self.diff_key.as_ref() == Some(&key)
        {
            self.scroll = scroll.min(self.max_scroll());
            self.hscroll = hscroll;
        }
    }

    /// Move the tree list cursor by `n` rows.
    fn explorer_move(&mut self, n: usize, down: bool) {
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
        let last = ex.list_len().saturating_sub(1);
        let step = |sel: usize| {
            if down {
                (sel + n).min(last)
            } else {
                sel.saturating_sub(n)
            }
        };
        match ex.search.as_mut() {
            Some(s) => s.sel = step(s.sel),
            None => ex.sel = step(ex.sel),
        }
        self.follow(false);
        self.preview();
    }

    /// Scroll the tree list so the cursor row is on screen. A step past the edge moves
    /// the list by that step; a jump (a revealed file, a tab switch) to a row off screen
    /// puts the row a third of the way down, with context above it.
    fn follow(&mut self, jump: bool) {
        let rows = self.diff_rows.max(1);
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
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

    /// Enter, a click or `l` on the list row under the cursor: a folder opens or closes;
    /// a file or search hit opens in a tab kept open, and the tree hides so the file gets
    /// the whole width.
    fn explorer_activate(&mut self) {
        let Some(ex) = self.explorer.as_mut() else {
            return;
        };
        let mut line = None;
        if let Some(s) = ex.search.as_mut().filter(|s| s.text) {
            match s.text_rows.get(s.sel).map(|r| &r.kind) {
                None | Some(grep::RowKind::Dir(_)) => return,
                // A file with more than one match lists them first, to pick one.
                Some(grep::RowKind::File { count, open, .. }) if *count > 1 => {
                    let open = !*open;
                    s.fold_file(open);
                    return;
                }
                _ => {}
            }
        }
        let rel = if let Some(s) = &ex.search {
            let Some((rel, at)) = s.selected() else {
                return;
            };
            line = at;
            ex.search = None;
            // The tree may predate the file (an agent just wrote it): show it anyway.
            if let Some(i) = ex.tree.reveal(&rel) {
                ex.sel = i;
            }
            rel
        } else {
            match ex.tree.rows.get(ex.sel) {
                Some(n) if n.dir => {
                    ex.tree.toggle(ex.sel);
                    return;
                }
                Some(n) => n.rel.clone(),
                None => return,
            }
        };
        let path = ex.tree.root.join(rel);
        self.show_path(path);
        if let Some(n) = line {
            self.go_line(n);
        }
        self.pin_shown();
        self.hide_tree();
    }

    /// Keys of the tree and its search; `None` passes the key on to the common keys.
    fn explorer_key(&mut self, k: KeyEvent, ctrl: bool) -> Option<Action> {
        let ex = self.explorer.as_mut()?;
        let half = (self.diff_rows / 2).max(1);
        if let Some(s) = ex.search.as_mut() {
            match k.code {
                KeyCode::Esc => ex.search = None,
                // Tab switches between file names and text, and searches the query again.
                KeyCode::Tab | KeyCode::BackTab => {
                    s.text = !s.text;
                    ex.text_mode = s.text;
                    s.changed(Instant::now());
                    if !s.text {
                        s.run += 1;
                        s.searching = false;
                        s.due = None;
                        self.preview();
                    }
                }
                KeyCode::Enter => self.explorer_activate(),
                KeyCode::Down => self.explorer_move(1, true),
                KeyCode::Up => self.explorer_move(1, false),
                KeyCode::Right if s.text => s.fold_file(true),
                KeyCode::Left if s.text => s.fold_file(false),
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
                    s.changed(Instant::now());
                    if !s.text {
                        self.preview();
                    }
                }
                _ => {}
            }
            return Some(Action::None);
        }
        match k.code {
            KeyCode::Char('/') => self.open_search(),
            KeyCode::Char('t') | KeyCode::Esc => self.hide_tree(),
            KeyCode::Tab | KeyCode::BackTab => self.focus = Focus::Diff,
            KeyCode::Char('j') | KeyCode::Down => self.explorer_move(1, true),
            KeyCode::Char('k') | KeyCode::Up => self.explorer_move(1, false),
            KeyCode::Char('d') if ctrl => self.explorer_move(half, true),
            KeyCode::Char('u') if ctrl => self.explorer_move(half, false),
            KeyCode::Char('g') | KeyCode::Home => self.explorer_move(usize::MAX / 2, false),
            KeyCode::Char('G') | KeyCode::End => self.explorer_move(usize::MAX / 2, true),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => self.explorer_activate(),
            KeyCode::Char('h') | KeyCode::Left => match ex.tree.rows.get(ex.sel) {
                Some(n) if n.dir && n.open => ex.tree.toggle(ex.sel),
                _ => ex.sel = ex.tree.parent(ex.sel).unwrap_or(ex.sel),
            },
            // Keys of the shown tab, which the tree has no use for.
            KeyCode::Char('v' | 'f' | 'n' | 'N' | ' ' | 'b') => {}
            _ => return None,
        }
        Some(Action::None)
    }

    /// Mouse input. `width` is the pane width, from which the tab bar, the tree and the
    /// changed-files list are laid out as the last draw laid them out. The repos view
    /// takes only the wheel.
    pub fn on_mouse(&mut self, m: MouseEvent, width: usize) {
        let wheel = matches!(
            m.kind,
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
        );
        let down = m.kind == MouseEventKind::ScrollDown;
        // The help covers the whole pane: the wheel scrolls it, and a click must not act on
        // the tabs and lines hidden under it.
        if self.help {
            if wheel {
                self.scroll_help(WHEEL_ROWS, down);
            }
            return;
        }
        if self.view == View::Repos {
            if wheel && self.prompt.is_none() {
                self.move_by(WHEEL_ROWS, down);
            }
            return;
        }
        let lay = ui::layout(self, width);
        let col = usize::from(m.column);
        let on_tree = lay.tree_x.is_some_and(|x| col >= x);
        // While the comment box is open only the wheel over the text works: anything
        // else could show other lines under the box and lose the typed text.
        if self.comment.is_some() && !(wheel && !on_tree) {
            return;
        }
        if self.checkouts.is_some() {
            return self.checkouts_mouse(m.kind, m.row, col < lay.content);
        }
        let click = m.kind == MouseEventKind::Down(MouseButton::Left);
        if m.row < ui::TAB_BAR_ROWS {
            if click {
                self.click_bar(col, width);
            }
            return;
        }
        // Rows below the tab bar, the header row being 0.
        let row = m.row - ui::TAB_BAR_ROWS;
        if on_tree {
            self.tree_mouse(m.kind, usize::from(row));
            return;
        }
        if self.focus == Focus::Files && self.viewing.is_none() {
            let shown = ui::files_list_rows(self);
            let picked = usize::from(row)
                .checked_sub(1)
                .filter(|r| *r < shown)
                .map(|r| self.files_offset() + r);
            match m.kind {
                MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                    self.select_file(WHEEL_ROWS, down)
                }
                MouseEventKind::Down(MouseButton::Left) => {
                    if let Some(i) = picked {
                        let n = i.abs_diff(self.file_sel);
                        self.select_file(n, i > self.file_sel);
                    }
                    self.focus = Focus::Diff;
                }
                _ => {}
            }
            return;
        }
        let gutter = ui::gutter(self);
        match m.kind {
            // A click on the header of the Diff tab opens the changed-files list.
            MouseEventKind::Down(MouseButton::Left) if row == 0 => {
                if self.viewing.is_none() {
                    self.toggle_files();
                }
            }
            // A drag over the text selects lines; letting go opens the comment box.
            MouseEventKind::Down(MouseButton::Left) => {
                self.focus = Focus::Diff;
                self.selection = None;
                self.drag = self.diff_index(row).map(|i| (i, col < gutter));
                self.sel_path = Some(self.quote_path());
            }
            MouseEventKind::Drag(MouseButton::Left) if self.drag.is_some() => {
                // Dragging past the top or bottom row scrolls.
                if row == 0 {
                    self.scroll_by(1, false);
                } else if usize::from(row) > self.diff_rows {
                    self.scroll_by(1, true);
                }
                let row = row.clamp(1, self.diff_rows.max(1) as u16);
                if let (Some((a, _)), Some(i)) = (self.drag, self.diff_index(row)) {
                    self.selection = Some((a, i));
                }
            }
            MouseEventKind::Up(MouseButton::Left) if self.drag.is_some() => {
                let Some((anchor, on_gutter)) = self.drag.take() else {
                    return;
                };
                let on_row = usize::from(row) == anchor + 1 - self.scroll.min(anchor + 1);
                match self.selection {
                    Some((a, c)) if a != c => self.open_comment(),
                    // A click on a line number comments on that one line.
                    _ if on_gutter && col < gutter && on_row => {
                        self.selection = Some((anchor, anchor));
                        self.open_comment();
                    }
                    // A refresh skipped the lines during the drag, so load them now.
                    _ => self.reload_diff(),
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                self.scroll_by(WHEEL_ROWS, down)
            }
            _ => {}
        }
    }

    /// The mouse over the tree: the wheel moves the list, a click on the search row
    /// opens the search, a click on a list row opens that folder or file.
    fn tree_mouse(&mut self, kind: MouseEventKind, row: usize) {
        match kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                self.explorer_move(WHEEL_ROWS, kind == MouseEventKind::ScrollDown)
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.focus = Focus::Tree;
                if row == 0 {
                    if self.explorer.as_ref().is_some_and(|e| e.search.is_none()) {
                        self.open_search();
                    }
                    return;
                }
                let Some(ex) = self.explorer.as_mut() else {
                    return;
                };
                let i = ex.top + row - 1;
                if row > self.diff_rows || i >= ex.list_len() {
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

    /// A click at column `col` of the tab bar: the tree and expand buttons at the right
    /// end, else a tab. On a tab's `×` it closes the tab; a click on the preview keeps it.
    fn click_bar(&mut self, col: usize, width: usize) {
        match ui::bar_button(col, width) {
            Some(ui::Button::Tree) => return self.toggle_tree(),
            Some(ui::Button::Expand) => return self.toggle_zoom(),
            None => {}
        }
        let bar = self.tabs.bar(self.viewing.as_deref(), ui::tabs_width(width));
        let Some(span) = bar
            .iter()
            .find(|s| (s.start..s.start + s.width).contains(&col))
        else {
            return;
        };
        if self.focus == Focus::Files {
            self.focus = Focus::Diff;
        }
        match span.target {
            Target::Diff => self.show_diff(),
            Target::File(i) if span.on_close(col) => self.close_tab(Some(i)),
            Target::File(i) | Target::More(i) => self.switch_tab(i),
            Target::Preview => self.pin_shown(),
        }
    }

    /// First file of the changed-files list on screen, so the selected one shows.
    pub fn files_offset(&self) -> usize {
        (self.file_sel + 1).saturating_sub(ui::files_list_rows(self))
    }

    /// Index into `diff` of row `row` below the tab bar (row 0 is the header).
    fn diff_index(&self, row: u16) -> Option<usize> {
        let i = self.scroll + usize::from(row).checked_sub(1)?;
        (i < self.diff.len()).then_some(i)
    }

    /// `v`: select the first line on screen that can be quoted.
    fn start_selection(&mut self) {
        let on_screen = |i: &usize| (self.scroll..self.scroll + self.diff_rows).contains(i);
        let marked = self.cursor_line.filter(on_screen);
        let first = marked.or_else(|| (self.scroll..self.diff.len())
            .find(|&i| matches!(self.diff[i].kind, Kind::Context | Kind::Add | Kind::Del)));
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

    /// The shown tab's path for a comment header: the changed file, or the shown file
    /// relative to the panel or repo root when it is under one.
    fn quote_path(&self) -> String {
        let Some(path) = &self.viewing else {
            return self.file().map(|f| f.path.clone()).unwrap_or_default();
        };
        let roots = self
            .explorer
            .as_ref()
            .map(|e| e.tree.root.clone())
            .into_iter()
            .chain(self.repo().map(|r| r.root.clone()));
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
        let diff_view = self.viewing.is_none();
        let Some((header, quote)) = quote_lines(&self.diff, a.min(c), a.max(c), diff_view, &path)
        else {
            self.selection = None;
            self.message = Some(("no lines here to comment on".into(), true));
            return;
        };
        let Some((target, agent)) = self.comment_target() else {
            self.message = Some((NO_AGENT_NOTE.into(), true));
            return;
        };
        // An agent pane exists now, so an earlier "no agent pane" note is out of date.
        if self.message.as_ref().is_some_and(|(m, _)| m == NO_AGENT_NOTE) {
            self.message = None;
        }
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
    /// (not submitted), so the user reads it and presses Enter. In a split the focus
    /// moves to the agent. While moater is maximized it keeps the focus and stays: each
    /// comment adds to the input after a blank line, for the user to send them together.
    fn send_comment(&mut self) {
        let Some(c) = &self.comment else { return };
        let zoomed = self.herdr.zoomed();
        if !zoomed {
            self.comments_sent = 0;
        }
        let result = send::send(
            self.herdr.bin(),
            &c.target,
            Some(&c.header),
            &c.quote,
            &c.editor.text(),
            zoomed && self.comments_sent > 0,
        );
        match result {
            Ok(()) => {
                if zoomed {
                    self.comments_sent += 1;
                    // The footer shows the count; a message would say it twice.
                    self.comments_to = c.agent.clone();
                    self.message = None;
                } else {
                    let _ = self.herdr.focus_agent(&c.target);
                    self.message = Some((
                        format!(
                            "comment put in the {} input: press Enter there to send it",
                            c.agent
                        ),
                        false,
                    ));
                }
                self.comment = None;
                self.reload_diff();
            }
            // Part of the text is in the input: close the box so Enter cannot type it twice.
            Err(e) if e.partial => {
                self.message = Some((e.message, true));
                if zoomed {
                    self.comments_sent += 1;
                }
                self.comment = None;
                self.reload_diff();
            }
            // Nothing was typed: the box stays open, so the comment is not lost.
            Err(e) => self.message = Some((e.message, true)),
        }
    }

    /// Text pasted into the comment box, or into an open search.
    pub fn on_paste(&mut self, text: &str) {
        if let Some(c) = self.comment.as_mut() {
            c.editor.insert(&crate::quote::sanitize(text));
        } else if self.focus == Focus::Tree
            && let Some(s) = self.explorer.as_mut().and_then(|e| e.search.as_mut())
        {
            s.query
                .extend(crate::quote::sanitize(text).chars().filter(|c| *c != '\n'));
            s.changed(Instant::now());
        }
    }

    fn move_by(&mut self, n: usize, down: bool) {
        match self.focus {
            Focus::Repos => {
                self.follow_agent = false;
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
            Focus::Tree => self.explorer_move(n, down),
        }
    }

    fn select_file(&mut self, n: usize, down: bool) {
        let last = self.repo().map_or(0, |r| r.files.len().saturating_sub(1));
        let next = if down {
            (self.file_sel + n).min(last)
        } else {
            self.file_sel.saturating_sub(n)
        };
        if next != self.file_sel {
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

    /// Switch between hunks and the whole file, keeping the top line where it was. A file
    /// tab is always whole.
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

    /// Open a question about the selected repo's main checkout.
    fn ask(&mut self, prompt: impl FnOnce(PathBuf) -> Prompt) {
        if self.job.is_some() {
            self.message = Some(("a worktree command still runs".into(), true));
        } else if let Some(main) = self.repo().map(|r| r.main_root.clone()) {
            self.prompt = Some(prompt(main));
        } else {
            self.message = Some(("no repo selected".into(), true));
        }
    }

    /// Ask to remove the selected worktree. The main checkout and a worktree any pane works
    /// in are refused: removing the folder under a running program breaks it.
    fn ask_remove(&mut self) {
        let Some(r) = self.repo() else { return };
        if r.root == r.main_root {
            self.message = Some(("the main checkout is not removed".into(), true));
        } else if !r.agents.is_empty() || r.panes > 0 {
            self.message = Some(("a pane works in this worktree: close it first".into(), true));
        } else {
            let root = r.root.clone();
            self.ask(|main| Prompt::Remove(root, main));
        }
    }

    fn prompt_key(&mut self, k: KeyEvent, ctrl: bool) -> Action {
        let Some(prompt) = self.prompt.as_mut() else {
            return Action::None;
        };
        if let Prompt::Remove(path, main) = prompt {
            let (path, main) = (path.clone(), main.clone());
            self.prompt = None;
            if k.code == KeyCode::Char('y') {
                let name = path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                self.run_job(move || {
                    worktree::remove(&main, &path).map(|()| (format!("removed {name}"), None))
                });
            }
            return Action::None;
        }
        let (Prompt::NewBranch(text, _) | Prompt::OpenBranch(text, _)) = prompt else {
            return Action::None;
        };
        match k.code {
            KeyCode::Esc => self.prompt = None,
            KeyCode::Char('c') if ctrl => self.prompt = None,
            KeyCode::Char('u') if ctrl => text.clear(),
            KeyCode::Backspace => {
                text.pop();
            }
            // A space in a branch name is refused by git, so it becomes a dash.
            KeyCode::Char(' ') => text.push('-'),
            KeyCode::Char(c) if !ctrl => text.push(c),
            KeyCode::Enter => {
                let branch = text.trim().to_string();
                let new = matches!(prompt, Prompt::NewBranch(..));
                let main = prompt.main().to_path_buf();
                self.prompt = None;
                if !branch.is_empty() {
                    self.make_worktree(main, branch, new);
                }
            }
            _ => {}
        }
        Action::None
    }
    /// Make a worktree for `branch` (a new one when `new`); then the account picker starts
    /// Claude in it, in a new tab of this workspace.
    fn make_worktree(&mut self, main: PathBuf, branch: String, new: bool) {
        let workspace = self.here.workspace.clone();
        self.run_job(move || {
            let (path, from) = if new {
                let (path, base) = worktree::create(&main, &branch)?;
                (path, format!(" from {base}"))
            } else {
                (worktree::open(&main, &branch)?, String::new())
            };
            let label = worktree::folder_for(&branch);
            Ok(match workspace {
                Some(workspace) => (
                    format!("worktree {branch}{from}"),
                    Some(Picker::Start {
                        workspace,
                        dir: path,
                        label,
                    }),
                ),
                None => (
                    format!(
                        "worktree {branch}{from} · claude not started: not in a herdr workspace"
                    ),
                    None,
                ),
            })
        });
    }

    /// The account picker that starts Claude in the selected repo or worktree, in a new
    /// tab of this workspace.
    fn start_agent_here(&mut self) -> Action {
        let Some((root, name)) = self.repo().map(|r| (r.root.clone(), r.name.clone())) else {
            return Action::None;
        };
        let Some(workspace) = self.here.workspace.clone() else {
            self.message = Some(("not in a herdr workspace".into(), true));
            return Action::None;
        };
        let label = Path::new(&name)
            .file_name()
            .map_or(name.clone(), |n| n.to_string_lossy().into_owned());
        Action::Exec(Picker::Start {
            workspace,
            dir: root,
            label,
        })
    }

    /// The account picker that moves the selected Claude session to another account.
    fn move_agent(&mut self) -> Action {
        let Some(a) = self.agent() else {
            return Action::None;
        };
        let refusal = if a.agent.as_deref() != Some("claude") {
            "only a Claude session moves to another account"
        } else if a.session.is_none() {
            "this Claude has no session yet: send it a message first"
        } else {
            return Action::Exec(Picker::Move { pane: a.id.clone() });
        };
        self.message = Some((refusal.into(), true));
        Action::None
    }

    fn run_job(&mut self, work: impl FnOnce() -> JobResult + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(work());
        });
        self.job = Some(rx);
        self.message = Some(("working…".into(), false));
    }

    /// Show the result of a finished worktree command. `None` while none finished; else
    /// the account picker to run, or a refresh of the repo list.
    pub fn poll_job(&mut self) -> Option<Action> {
        let rx = self.job.as_ref()?;
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => Err("the worktree command stopped".into()),
        };
        self.job = None;
        let (message, picker) = match result {
            Ok((m, picker)) => ((m, false), picker),
            Err(e) => ((e, true), None),
        };
        self.message = Some(message);
        Some(picker.map_or(Action::Refresh, Action::Exec))
    }

    fn toggle_scope(&mut self) {
        self.scope = self.scope.next();
        self.rescope();
    }

    /// Line to open the editor at: the top line when the text has the focus, else the
    /// first added line.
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

/// The lines `lo..=hi` of a diff or file tab as a quote for the agent: a header naming
/// the file and the lines (`src/app.rs:31-33`) and the quoted lines. In a diff the lines
/// keep their `+`/`-`/space sign; a file tab's lines lose their shared indent. Hunk and
/// meta lines are left out. `None` when nothing is left to quote.
pub fn quote_lines(
    lines: &[Line],
    lo: usize,
    hi: usize,
    diff_view: bool,
    path: &str,
) -> Option<(String, Vec<String>)> {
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
        None => format!(
            "{path}:{} (removed lines)",
            span(picked.iter().filter_map(|l| l.old).collect()).unwrap_or_default()
        ),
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

/// The status note for comments typed into the agent input while moater is maximized.
pub fn comments_note(n: usize, agent: &str) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{n} comment{s} in {agent} input, not sent")
}

/// One step of the repos view cursor, which walks each repo row and then its agent rows.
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

    #[test]
    fn the_panel_root_of_no_repo_asks_git_once_not_every_frame() {
        let app = App::new(Herdr::from_env(), View::Diff);
        crate::git::RUNS.with(|r| r.set(0));
        for _ in 0..10 {
            app.panel_root();
        }
        assert_eq!(crate::git::RUNS.with(std::cell::Cell::get), 0);
    }

    #[test]
    fn a_new_text_search_stops_the_one_before_and_closing_stops_the_last() {
        let root = crate::git::tests::temp_repo("grep-stop");
        std::fs::write(root.join("a.txt"), "needle\n").unwrap();
        crate::git::tests::sh(&root, &["add", "."]);
        let mut s = Search::new(Vec::new(), true);
        s.query = "needle".into();
        s.start_text(&root);
        let first = s.child.as_ref().map(std::process::Child::id).unwrap();
        s.start_text(&root);
        // Stopped and reaped: not even a zombie answers `kill -0` any more.
        assert!(!crate::accounts::pid_alive(u64::from(first)));
        let second = s.child.as_ref().map(std::process::Child::id).unwrap();
        drop(s);
        assert!(!crate::accounts::pid_alive(u64::from(second)));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    /// Pane width for the mouse tests.
    const WIDTH: usize = 100;

    fn click(column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn the_view_comes_from_moater_view_and_defaults_to_the_diff() {
        assert_eq!(View::from_env_value(Some("repos")), View::Repos);
        assert_eq!(View::from_env_value(Some("diff")), View::Diff);
        assert_eq!(View::from_env_value(None), View::Diff);
        assert_eq!(View::from_env_value(Some("search")), View::Diff);
    }

    #[test]
    fn tab_opens_the_changed_files_list_and_braces_step_without_it() {
        let mut app = comment_app();
        assert_eq!(app.focus, Focus::Diff);
        app.on_key(code(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Files);
        app.on_key(key('j'));
        assert_eq!(app.file_sel, 1);
        app.on_key(code(KeyCode::Enter));
        assert_eq!(app.focus, Focus::Diff);
        app.on_key(key('{'));
        assert_eq!((app.file_sel, app.focus), (0, Focus::Diff));
        app.on_key(key('}'));
        assert_eq!(app.file_sel, 1);
        // A click on the header row, under the tab bar, opens the list too.
        app.on_mouse(click(5, ui::TAB_BAR_ROWS), WIDTH);
        assert_eq!(app.focus, Focus::Files);
        // A click on a row of the list picks that file and closes the list.
        app.on_mouse(click(5, ui::TAB_BAR_ROWS + 1), WIDTH);
        assert_eq!((app.file_sel, app.focus), (0, Focus::Diff));
    }

    #[test]
    fn the_diff_view_has_no_repo_or_worktree_keys() {
        let mut app = comment_app();
        app.here.workspace = Some("w1".into());
        for c in ['s', 'x', '+', 'o', 'D', 'w'] {
            assert_eq!(app.on_key(key(c)), Action::None, "{c}");
            assert!(app.prompt.is_none(), "{c}");
        }
        assert_eq!(app.scope, Scope::Repo);
    }

    #[test]
    fn the_diff_view_opens_on_the_checkout_of_the_focused_pane() {
        let mut app = diff_app();
        let mut wt = repo(&[], &[]);
        wt.root = PathBuf::from("/r/.claude/worktrees/w");
        let here = Location {
            root: Some("/r".into()),
            checkout: Some(wt.root.clone()),
            tab: None,
            workspace: None,
        };
        app.apply(Snapshot {
            repos: vec![repo(&[], &[]), wt.clone()],
            here,
            gone: Vec::new(),
            error: None,
        });
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(wt.root));
    }

    /// A repos view app with a repo of two Claude agents and a repo with none.
    fn repos_app() -> App {
        let mut app = App::new(Herdr::from_env(), View::Repos);
        let mut a = repo(&[], &[]);
        let mut claude = agent("w1:p2");
        claude.session = Some("s-1".into());
        a.agents = vec![agent("w1:p1"), claude];
        let mut b = repo(&[], &[]);
        b.root = PathBuf::from("/r/.claude/worktrees/b");
        let here = Location {
            workspace: Some("w1".into()),
            ..Location::default()
        };
        app.apply(Snapshot {
            repos: vec![a, b],
            here,
            gone: Vec::new(),
            error: None,
        });
        app
    }

    #[test]
    fn enter_in_the_repos_view_focuses_an_agent_and_closes() {
        let mut app = repos_app();
        assert_eq!(app.focus, Focus::Repos);
        // The repo row goes to its first agent.
        assert_eq!(
            app.on_key(code(KeyCode::Enter)),
            Action::Focus("w1:p1".into())
        );
        app.on_key(key('j'));
        app.on_key(key('j'));
        assert_eq!(
            app.on_key(code(KeyCode::Enter)),
            Action::Focus("w1:p2".into())
        );
        // A repo with no agent: Enter does nothing.
        app.on_key(key('j'));
        assert_eq!((app.repo_sel, app.agent_sel), (1, None));
        assert_eq!(app.on_key(code(KeyCode::Enter)), Action::None);
        assert_eq!(app.on_key(code(KeyCode::Esc)), Action::Quit);
    }

    #[test]
    fn s_and_x_in_the_repos_view_run_the_account_picker_in_place() {
        let mut app = repos_app();
        let start = Picker::Start {
            workspace: "w1".into(),
            dir: PathBuf::from("/r"),
            label: "r".into(),
        };
        assert_eq!(app.on_key(key('s')), Action::Exec(start));
        app.agent_sel = Some(1);
        assert_eq!(
            app.on_key(key('x')),
            Action::Exec(Picker::Move {
                pane: "w1:p2".into()
            })
        );
    }

    #[test]
    fn a_new_worktree_then_runs_the_account_picker_in_place() {
        use crate::git::tests::{sh, temp_repo};
        let main = temp_repo("new-worktree-picker");
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        sh(&main, &["add", "a.txt"]);
        sh(&main, &["commit", "-q", "-m", "one"]);
        let mut app = App::new(Herdr::from_env(), View::Repos);
        app.here.workspace = Some("w1".into());
        app.make_worktree(main.clone(), "feat/x".into(), true);
        let action = loop {
            if let Some(a) = app.poll_job() {
                break a;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        };
        let dir = main.join(".claude/worktrees/feat-x");
        assert_eq!(
            action,
            Action::Exec(Picker::Start {
                workspace: "w1".into(),
                dir,
                label: "feat-x".into()
            })
        );
        std::fs::remove_dir_all(&main).unwrap();
    }

    /// An app with a five-line diff and no herdr pane, so no comment target exists and
    /// nothing is ever typed into a real pane.
    fn diff_app() -> App {
        let mut herdr = Herdr::from_env();
        herdr.self_pane = None;
        let mut app = App::new(herdr, View::Diff);
        let l = |kind, n: Option<u32>, text: &str| Line {
            kind,
            old: n,
            new: n,
            text: text.into(),
        };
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
        let file = |p: &str| crate::git::FileChange {
            status: " M".into(),
            path: p.into(),
            orig_path: None,
            added: None,
            removed: None,
        };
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
            session: None,
        }];
        app.repos = vec![r];
        app
    }

    #[test]
    fn the_wheel_over_the_text_keeps_an_open_comment_box() {
        let mut app = comment_app();
        app.on_key(key('v'));
        app.on_key(key('c'));
        assert!(app.comment.is_some());
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(wheel, WIDTH);
        assert_eq!(app.file_sel, 0);
        assert!(
            app.selection.is_some(),
            "the box is drawn only with a selection"
        );
    }

    #[test]
    fn the_comment_header_names_the_file_the_lines_came_from() {
        let mut app = comment_app();
        app.on_key(key('v'));
        // A refresh while lines are selected moves the file cursor (a.rs was committed).
        app.file_sel = 1;
        app.on_key(key('c'));
        assert_eq!(
            app.comment.as_ref().map(|c| c.header.as_str()),
            Some("a.rs:1")
        );
    }

    #[test]
    fn a_comment_box_that_opens_clears_the_no_agent_note() {
        let mut app = comment_app();
        app.message = Some((NO_AGENT_NOTE.into(), true));
        app.on_key(key('v'));
        app.on_key(key('c'));
        assert!(app.comment.is_some());
        assert_eq!(app.message, None);
    }

    #[test]
    fn esc_on_a_selection_reloads_the_diff() {
        let mut app = comment_app();
        app.on_key(key('v'));
        app.on_key(code(KeyCode::Esc));
        // The repo root does not exist, so the reload leaves no lines.
        assert!(app.diff.is_empty());
    }

    #[test]
    fn v_selects_lines_and_esc_clears_them() {
        let mut app = diff_app();
        app.on_key(key('v'));
        // The hunk line cannot be quoted, so the selection starts on the line after it.
        assert_eq!(app.selection, Some((1, 1)));
        assert_eq!(app.focus, Focus::Diff);
        app.on_key(key('j'));
        app.on_key(key('j'));
        assert_eq!(app.selection, Some((1, 3)));
        // No agent to send to: the box stays closed and the selection is kept.
        app.on_key(key('c'));
        assert!(app.comment.is_none());
        assert_eq!(app.selection, Some((1, 3)));
        assert!(app.message.as_ref().is_some_and(|(_, err)| *err));
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.selection, None);
    }

    #[test]
    fn a_mouse_drag_selects_lines() {
        let mut app = diff_app();
        let text_col = (ui::GUTTER + 5) as u16;
        // The header row is under the tab bar; the first diff line is the row after it.
        let first = ui::TAB_BAR_ROWS + 1;
        let at = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), text_col, first + 1), WIDTH);
        app.on_mouse(at(MouseEventKind::Drag(MouseButton::Left), text_col, first + 3), WIDTH);
        assert_eq!(app.selection, Some((1, 3)));
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), text_col, first + 3), WIDTH);
        assert_eq!(app.selection, Some((1, 3)));
        // A click on a line number selects that line for a comment.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), 2, first + 1), WIDTH);
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), 2, first + 1), WIDTH);
        assert_eq!(app.selection, Some((1, 1)));
        // A plain click on the text, after the line numbers, clears the selection.
        app.on_mouse(at(MouseEventKind::Down(MouseButton::Left), text_col, first + 1), WIDTH);
        app.on_mouse(at(MouseEventKind::Up(MouseButton::Left), text_col, first + 1), WIDTH);
        assert_eq!(app.selection, None);
    }

    /// A folder of files of its own per test (`name` and the process id), as the panel
    /// root, with a state folder beside it.
    fn panel_app(name: &str) -> (PathBuf, App) {
        let dir = std::env::temp_dir().join(format!("moater-panel-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.rs"), "    one();\n        two();\n}\n").unwrap();
        std::fs::write(root.join("b.rs"), "b\n").unwrap();
        std::fs::write(root.join("sub/c.rs"), "c\n").unwrap();
        // The search lists the files git knows.
        git_in(&root, &["init", "-q"]);
        git_in(&root, &["add", "-A"]);
        git_in(&root, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x"]);
        let mut app = comment_app();
        // The repo keeps its agent, so a comment has somewhere to go.
        app.repos[0].root = root.clone();
        app.repos[0].main_root = root.clone();
        app.repos[0].files.clear();
        app.here.root = Some(root);
        app.state_dir = Some(dir.join("state"));
        app.enter_root();
        (dir, app)
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    fn shown_name(app: &App) -> Option<String> {
        app.viewing
            .as_ref()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
    }

    #[test]
    fn the_tree_previews_then_opens_a_file_in_a_tab_and_hides() {
        let (dir, mut app) = panel_app("tree-open");
        app.on_key(key('t'));
        assert!(app.tree_shown);
        assert_eq!(app.focus, Focus::Tree);
        // Rows: .git/, sub/, a.rs, b.rs. j moves onto a.rs and shows it as a preview.
        app.on_key(key('j'));
        app.on_key(key('j'));
        assert_eq!(shown_name(&app).as_deref(), Some("a.rs"));
        assert!(app.tabs.open.is_empty(), "a preview is no tab yet");
        app.on_key(code(KeyCode::Enter));
        assert_eq!(app.tabs.open.len(), 1);
        assert!(!app.tree_shown);
        assert_eq!(app.focus, Focus::Diff);
        // The file tab has numbered lines, coloured.
        assert_eq!(app.diff.len(), 3);
        assert_eq!(app.colored.len(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn slash_opens_the_v010_search_and_enter_opens_the_hit() {
        let (dir, mut app) = panel_app("search-open");
        app.on_key(key('/'));
        assert!(app.tree_shown);
        // j and k are part of the query while the search is open.
        for c in "c.rs".chars() {
            app.on_key(key(c));
        }
        let ex = app.explorer.as_ref().unwrap();
        let s = ex.search.as_ref().unwrap();
        assert_eq!(s.files[s.hits[0]], "sub/c.rs");
        app.on_key(code(KeyCode::Enter));
        assert_eq!(shown_name(&app).as_deref(), Some("c.rs"));
        assert_eq!(app.tabs.open.len(), 1);
        assert!(!app.tree_shown);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Wait for the text search started by the last key, as the main loop does.
    fn settle(app: &mut App) {
        let late = Instant::now() + TEXT_SEARCH_DEBOUNCE;
        app.tick(late);
        for _ in 0..TEST_WAIT_STEPS {
            if !app.explorer.as_ref().unwrap().search.as_ref().unwrap().searching {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(TEST_WAIT_MS));
            app.tick(late);
        }
        panic!("the text search did not finish");
    }

    const TEST_WAIT_STEPS: usize = 200;
    const TEST_WAIT_MS: u64 = 10;

    #[test]
    fn tab_in_the_search_switches_to_text_and_enter_opens_the_line() {
        let (dir, mut app) = panel_app("text-search");
        app.on_key(key('/'));
        app.on_key(code(KeyCode::Tab));
        assert!(app.explorer.as_ref().unwrap().search.as_ref().unwrap().text);
        for c in "two *.rs".chars() {
            app.on_key(key(c));
        }
        settle(&mut app);
        let s = app.explorer.as_ref().unwrap().search.as_ref().unwrap();
        let found: Vec<_> = s.text_hits.iter().map(|h| (h.path.clone(), h.line)).collect();
        assert_eq!(found, [("a.rs".to_string(), 2)]);
        app.on_key(code(KeyCode::Enter));
        assert_eq!(shown_name(&app).as_deref(), Some("a.rs"));
        assert_eq!(app.cursor_line, Some(1));
        assert!(!app.tree_shown);
        // v starts the selection on that line.
        app.on_key(key('v'));
        assert_eq!(app.selection, Some((1, 1)));
        // The mode stays for the next search; Tab goes back to file names.
        app.on_key(code(KeyCode::Esc));
        app.on_key(key('/'));
        assert!(app.explorer.as_ref().unwrap().search.as_ref().unwrap().text);
        app.on_key(code(KeyCode::Tab));
        assert!(!app.explorer.as_ref().unwrap().search.as_ref().unwrap().text);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_with_many_text_hits_opens_to_its_lines() {
        let (dir, mut app) = panel_app("text-tree");
        app.on_key(key('/'));
        app.on_key(code(KeyCode::Tab));
        for c in "();".chars() {
            app.on_key(key(c));
        }
        settle(&mut app);
        let len = |app: &App| app.explorer.as_ref().unwrap().list_len();
        // One row: a.rs, with two matches folded under it.
        assert_eq!(len(&app), 1);
        app.on_key(code(KeyCode::Enter));
        assert_eq!(len(&app), 3, "Enter on a file with many matches lists them");
        assert!(app.tree_shown);
        app.on_key(code(KeyCode::Left));
        assert_eq!(len(&app), 1);
        app.on_key(code(KeyCode::Right));
        assert_eq!(len(&app), 3);
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Enter));
        assert_eq!(shown_name(&app).as_deref(), Some("a.rs"));
        assert_eq!(app.cursor_line, Some(1));
        assert!(!app.tree_shown);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stale_text_result_is_dropped() {
        let (dir, mut app) = panel_app("text-stale");
        app.on_key(key('/'));
        app.on_key(code(KeyCode::Tab));
        for c in "one".chars() {
            app.on_key(key(c));
        }
        app.tick(Instant::now() + TEXT_SEARCH_DEBOUNCE);
        // Typed while the first search ran: its result must not show for the new text.
        app.on_key(code(KeyCode::Backspace));
        app.on_key(code(KeyCode::Backspace));
        app.on_key(code(KeyCode::Backspace));
        for c in "zzz".chars() {
            app.on_key(key(c));
        }
        settle(&mut app);
        let s = app.explorer.as_ref().unwrap().search.as_ref().unwrap();
        assert!(s.text_hits.is_empty(), "{:?}", s.text_hits);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn start_search_shows_the_tree_with_the_search_focused() {
        let (dir, mut app) = panel_app("start-search");
        app.start_search();
        assert!(app.tree_shown);
        assert_eq!(app.focus, Focus::Tree);
        assert!(app.explorer.as_ref().unwrap().search.is_some());
        // Again (ctrl+b t on an open panel) keeps one search open.
        app.start_search();
        assert!(app.tree_shown && app.explorer.as_ref().unwrap().search.is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Open `names` as file tabs through the search, in order.
    fn open_tabs(app: &mut App, names: &[&str]) {
        for name in names {
            app.on_key(key('/'));
            for c in name.chars() {
                app.on_key(key(c));
            }
            app.on_key(code(KeyCode::Enter));
        }
    }

    #[test]
    fn brackets_walk_the_diff_tab_and_files_and_x_closes() {
        let (dir, mut app) = panel_app("tabs-walk");
        open_tabs(&mut app, &["a.rs", "b.rs"]);
        assert_eq!(shown_name(&app).as_deref(), Some("b.rs"));
        app.on_key(key(']'));
        assert_eq!(app.viewing, None, "past the last tab comes the Diff tab");
        app.on_key(key(']'));
        assert_eq!(shown_name(&app).as_deref(), Some("a.rs"));
        app.on_key(key('['));
        assert_eq!(app.viewing, None);
        app.on_key(key('['));
        assert_eq!(shown_name(&app).as_deref(), Some("b.rs"));
        app.on_key(key('x'));
        assert_eq!(app.tabs.open.len(), 1);
        assert_eq!(shown_name(&app).as_deref(), Some("a.rs"));
        app.on_key(key('x'));
        assert!(app.tabs.open.is_empty());
        assert_eq!(app.viewing, None);
        // The Diff tab never closes.
        app.on_key(key('x'));
        assert_eq!(app.viewing, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_tab_bar_and_its_buttons_take_clicks() {
        let (dir, mut app) = panel_app("tab-clicks");
        open_tabs(&mut app, &["a.rs"]);
        // Column 0 is the Diff tab.
        app.on_mouse(click(0, 0), WIDTH);
        assert_eq!(app.viewing, None);
        let a = app.tabs.bar(None, ui::tabs_width(WIDTH))[1].clone();
        app.on_mouse(click(a.start as u16, 0), WIDTH);
        assert_eq!(shown_name(&app).as_deref(), Some("a.rs"));
        let tree_col = ui::tabs_width(WIDTH) as u16 + 1;
        app.on_mouse(click(tree_col, 0), WIDTH);
        assert!(app.tree_shown);
        app.on_mouse(click(tree_col, 0), WIDTH);
        assert!(!app.tree_shown);
        // The × of a tab closes it.
        let a = app.tabs.bar(app.viewing.as_deref(), ui::tabs_width(WIDTH))[1].clone();
        app.on_mouse(click((a.start + a.width - 1) as u16, 0), WIDTH);
        assert!(app.tabs.open.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_tabs_and_the_shown_file_come_back_from_the_state_file() {
        let (dir, mut app) = panel_app("session");
        open_tabs(&mut app, &["a.rs", "b.rs"]);
        app.on_key(key('['));
        let (state, root, text) = app.session().unwrap();
        session::save(&state, &root, &text);
        let mut again = comment_app();
        again.repos.clear();
        again.here.root = Some(root);
        again.state_dir = Some(state);
        again.enter_root();
        let names: Vec<_> = again
            .tabs
            .open
            .iter()
            .map(|t| t.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.rs", "b.rs"]);
        assert_eq!(shown_name(&again).as_deref(), Some("a.rs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn file_lines_go_to_the_comment_with_their_path_and_no_indent() {
        let (dir, mut app) = panel_app("file-comment");
        open_tabs(&mut app, &["a.rs"]);
        app.on_key(key('v'));
        app.on_key(key('j'));
        app.on_key(key('c'));
        let c = app.comment.as_ref().expect("comment box");
        assert_eq!(c.header, "a.rs:1-2");
        assert_eq!(c.quote, ["one();", "    two();"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_diff_tab_keeps_its_scroll_while_a_file_shows() {
        let (dir, mut app) = panel_app("diff-scroll");
        let root = app.here.root.clone().unwrap();
        let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
        std::fs::write(root.join("a.rs"), long).unwrap();
        app.repos[0].files = vec![crate::git::FileChange {
            status: " M".into(),
            path: "a.rs".into(),
            orig_path: None,
            added: None,
            removed: None,
        }];
        app.diff_rows = 5;
        app.reload_diff();
        app.scroll = 7;
        open_tabs(&mut app, &["b.rs"]);
        assert_eq!(app.scroll, 0);
        app.on_key(key('['));
        assert_eq!(app.viewing, None);
        assert_eq!(app.scroll, 7);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `n` files `f0.rs`.. in the panel root, kept open as tabs.
    fn many_tabs(app: &mut App, n: usize) {
        let root = app.panel_root();
        for i in 0..n {
            let path = root.join(format!("f{i}.rs"));
            std::fs::write(&path, "x\n").unwrap();
            app.tabs.pin(&path, None);
        }
    }

    #[test]
    fn a_click_on_the_hidden_tabs_mark_shows_the_next_hidden_tab() {
        // 40 columns leave 29 for the tabs: Diff, two file tabs and the mark.
        const NARROW: usize = 40;
        let (dir, mut app) = panel_app("tab-overflow");
        many_tabs(&mut app, 10);
        app.on_mouse(click(0, 0), NARROW);
        assert_eq!(app.viewing, None);
        let bar = app.tabs.bar(None, ui::tabs_width(NARROW));
        let mark = bar.iter().find(|s| s.label.contains('›')).expect("a mark for the hidden tabs").clone();
        app.on_mouse(click(mark.start as u16, 0), NARROW);
        assert_eq!(shown_name(&app).as_deref(), Some("f2.rs"));
        // The left mark goes back to the nearest hidden tab on that side.
        for _ in 0..7 {
            app.on_key(key(']'));
        }
        assert_eq!(shown_name(&app).as_deref(), Some("f9.rs"));
        let bar = app.tabs.bar(app.viewing.as_deref(), ui::tabs_width(NARROW));
        let mark = bar.iter().find(|s| s.label.contains('‹')).expect("a mark for the tabs on the left").clone();
        app.on_mouse(click(mark.start as u16, 0), NARROW);
        assert_eq!(shown_name(&app).as_deref(), Some("f7.rs"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn closing_a_file_tab_keeps_the_place_of_the_diff_tab() {
        let (dir, mut app) = panel_app("close-keeps-diff");
        let root = app.here.root.clone().unwrap();
        let long: String = (0..40).map(|i| format!("line {i}\n")).collect();
        std::fs::write(root.join("a.rs"), long).unwrap();
        app.repos[0].files = vec![crate::git::FileChange {
            status: " M".into(),
            path: "a.rs".into(),
            orig_path: None,
            added: None,
            removed: None,
        }];
        app.diff_rows = 5;
        app.reload_diff();
        app.scroll = 7;
        open_tabs(&mut app, &["b.rs", "c.rs"]);
        app.on_key(key('x'));
        assert_eq!(shown_name(&app).as_deref(), Some("b.rs"));
        app.on_key(key('['));
        assert_eq!(app.viewing, None);
        assert_eq!(app.scroll, 7);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_line_mark_of_a_text_hit_goes_with_its_file() {
        let (dir, mut app) = panel_app("stale-mark");
        app.cursor_line = None;
        open_tabs(&mut app, &["a.rs"]);
        app.go_line(2);
        app.on_key(key('x'));
        assert_eq!(app.viewing, None);
        assert_eq!(app.cursor_line, None, "closing the last tab");

        open_tabs(&mut app, &["a.rs"]);
        app.go_line(2);
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        app.repos[0].root = other;
        app.enter_root();
        assert_eq!(app.viewing, None);
        assert_eq!(app.cursor_line, None, "another checkout");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_checkout_gets_its_own_tabs_back_after_a_switch() {
        let (dir, mut app) = panel_app("switch-tabs");
        let main = app.panel_root();
        open_tabs(&mut app, &["a.rs", "b.rs"]);
        let save = |app: &App| {
            let (state, root, text) = app.session().unwrap();
            session::save(&state, &root, &text);
        };
        save(&app);
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("o.rs"), "o\n").unwrap();
        app.repos[0].root = other.clone();
        app.enter_root();
        assert!(app.tabs.open.is_empty(), "no tab of the other checkout");
        app.tabs.pin(&other.join("o.rs"), None);
        app.on_key(key(']'));
        save(&app);
        app.repos[0].root = main.clone();
        app.enter_root();
        let names = |app: &App| app.tabs.open.iter().map(|t| t.path.clone()).collect::<Vec<_>>();
        assert_eq!(names(&app), [main.join("a.rs"), main.join("b.rs")]);
        assert_eq!(app.viewing, Some(main.join("b.rs")));
        // Steps walk only the tabs of this checkout.
        app.on_key(key(']'));
        app.on_key(key(']'));
        assert_eq!(app.viewing, Some(main.join("a.rs")));
        app.repos[0].root = other.clone();
        app.enter_root();
        assert_eq!(names(&app), [other.join("o.rs")]);
        assert_eq!(app.viewing, Some(other.join("o.rs")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    /// The Diff tab with 30 lines: "needle" on lines 2 and 25, twice on line 15, and a
    /// hunk line that holds it too but is not file text.
    fn find_app() -> App {
        let mut app = diff_app();
        app.diff = (0..30)
            .map(|i| Line {
                kind: if i == 0 { Kind::Hunk } else { Kind::Context },
                old: Some(i),
                new: Some(i),
                text: match i {
                    0 => "@@ needle @@".to_string(),
                    2 | 25 => "a needle".to_string(),
                    15 => "needle and NEEDLE".to_string(),
                    _ => format!("line {i}"),
                },
            })
            .collect();
        app.diff_rows = 10;
        app.text_cols = 40;
        app.scroll = 10;
        app
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(c));
        }
    }

    fn current(app: &App) -> (usize, usize) {
        let f = app.find.as_ref().unwrap();
        let m = f.matches[f.cur];
        (m.line, m.start)
    }

    #[test]
    fn ctrl_f_finds_from_the_top_line_and_steps_with_wrap() {
        let mut app = find_app();
        app.on_key(ctrl('f'));
        typed(&mut app, "needle");
        let f = app.find.as_ref().unwrap();
        // The hunk line is not searched; lower case matches NEEDLE too.
        assert_eq!(f.matches.len(), 4);
        assert_eq!(current(&app), (15, 0));
        assert_eq!(app.scroll, 10, "the match is on screen, so the view stays");
        app.on_key(code(KeyCode::Enter));
        assert_eq!(current(&app), (15, 11));
        app.on_key(code(KeyCode::Down));
        assert_eq!(current(&app), (25, 2));
        assert!(app.scroll <= 25 && 25 < app.scroll + app.diff_rows);
        // Past the last match comes the first, and the view goes there.
        app.on_key(code(KeyCode::Enter));
        assert_eq!(current(&app), (2, 2));
        assert!(app.scroll <= 2);
        app.on_key(code(KeyCode::Up));
        assert_eq!(current(&app), (25, 2));
        // A capital makes the case count.
        app.on_key(ctrl('u'));
        typed(&mut app, "NEEDLE");
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 1);
        app.on_key(code(KeyCode::Backspace));
        assert_eq!(app.find.as_ref().unwrap().text, "NEEDL");
    }

    #[test]
    fn a_refresh_finds_again_only_when_the_lines_changed() {
        let mut app = find_app();
        app.on_key(ctrl('f'));
        typed(&mut app, "needle");
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 4);
        // Emptied by hand: a find that runs again would fill it.
        app.find.as_mut().unwrap().matches.clear();
        app.refind_if_changed();
        assert!(app.find.as_ref().unwrap().matches.is_empty(), "same lines: no new find");
        app.diff[3].text = "one more needle".into();
        app.refind_if_changed();
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 5);
    }

    #[test]
    fn esc_closes_the_find_where_the_view_is_and_ctrl_f_keeps_the_text() {
        let mut app = find_app();
        app.on_key(ctrl('f'));
        typed(&mut app, "needle");
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Down));
        let (scroll, hscroll) = (app.scroll, app.hscroll);
        app.on_key(code(KeyCode::Esc));
        assert!(app.find.is_none());
        assert_eq!((app.scroll, app.hscroll), (scroll, hscroll));
        // Keys are the view's keys again.
        app.on_key(key('g'));
        assert_eq!(app.scroll, 0);
        app.on_key(ctrl('f'));
        assert_eq!(app.find.as_ref().unwrap().text, "needle");
        assert_eq!(app.find.as_ref().unwrap().matches.len(), 4);
    }

    #[test]
    fn a_match_off_screen_to_the_right_scrolls_into_view() {
        let mut app = find_app();
        app.diff[20].text = format!("{}far", "x".repeat(100));
        app.on_key(ctrl('f'));
        typed(&mut app, "far");
        assert_eq!(current(&app), (20, 100));
        assert!(app.hscroll <= 100 && 103 <= app.hscroll + app.text_cols);
        // Back at a match near the start, the view scrolls back left.
        app.on_key(ctrl('u'));
        typed(&mut app, "line 21");
        assert_eq!(app.hscroll, 0);
    }

    #[test]
    fn the_footer_note_counts_comments_in_the_agent_input() {
        assert_eq!(comments_note(1, "claude"), "1 comment in claude input, not sent");
        assert_eq!(comments_note(3, "claude"), "3 comments in claude input, not sent");
    }

    #[test]
    fn quote_lines_names_the_lines_and_keeps_diff_signs() {
        let l = |kind, old, new, text: &str| Line {
            kind,
            old,
            new,
            text: text.into(),
        };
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
        assert_eq!(
            (h.as_str(), q),
            ("src/a.rs:31 (removed lines)", vec!["-    old".to_string()])
        );
        assert_eq!(quote_lines(&lines, 0, 0, true, "src/a.rs"), None);
        assert_eq!(quote_lines(&lines, 9, 9, true, "src/a.rs"), None);
    }

    #[test]
    fn x_moves_only_a_claude_session_with_an_id() {
        let mut app = App::new(Herdr::from_env(), View::Repos);
        let mut r = repo(&[], &[]);
        let mut codex = agent("w:p1");
        codex.agent = Some("codex".into());
        r.agents = vec![codex, agent("w:p2")];
        app.apply(Snapshot {
            repos: vec![r],
            here: Location::default(),
            gone: Vec::new(),
            error: None,
        });
        app.agent_sel = Some(0);
        assert_eq!(app.on_key(key('x')), Action::None);
        assert_eq!(
            app.message.as_ref().map(|m| m.0.as_str()),
            Some("only a Claude session moves to another account")
        );
        app.agent_sel = Some(1);
        assert_eq!(app.on_key(key('x')), Action::None);
        assert_eq!(
            app.message.as_ref().map(|m| m.0.as_str()),
            Some("this Claude has no session yet: send it a message first")
        );
    }

    #[test]
    fn the_worktree_keys_ask_first_and_refuse_the_main_checkout() {
        let mut app = App::new(Herdr::from_env(), View::Repos);
        let mut wt = repo(&[], &[]);
        wt.root = PathBuf::from("/r/.claude/worktrees/w");
        let snap = |repos| Snapshot {
            repos,
            here: Location::default(),
            gone: Vec::new(),
            error: None,
        };
        app.apply(snap(vec![repo(&[], &[]), wt]));

        // The main checkout is never removed.
        app.on_key(key('D'));
        assert!(app.prompt.is_none());
        assert!(app.message.as_ref().is_some_and(|(_, err)| *err));

        // A worktree with an agent is not removed; without one, a question comes first.
        app.repo_sel = 1;
        app.repos[1].agents.push(agent("w1:p1"));
        app.on_key(key('D'));
        assert!(app.prompt.is_none());
        app.repos[1].agents.clear();
        // A shell or editor pane in it (no agent) stops it too.
        app.repos[1].panes = 1;
        app.on_key(key('D'));
        assert!(app.prompt.is_none(), "a pane works in the worktree");
        app.repos[1].panes = 0;
        app.on_key(key('D'));
        assert!(matches!(app.prompt, Some(Prompt::Remove(..))));
        app.on_key(key('n'));
        assert!(app.prompt.is_none() && app.job.is_none(), "only y removes");

        // A branch name: a space becomes a dash, Backspace and Esc work, other keys wait.
        app.on_key(key('+'));
        for c in "my fixx".chars() {
            app.on_key(key(c));
        }
        app.on_key(code(KeyCode::Backspace));
        assert!(matches!(&app.prompt, Some(Prompt::NewBranch(t, _)) if t == "my-fix"));
        app.on_key(key('q'));
        assert!(app.prompt.is_some(), "q is typed, it does not quit");
        app.on_key(code(KeyCode::Esc));
        assert!(app.prompt.is_none() && app.job.is_none());
    }

    #[test]
    fn an_open_question_keeps_its_repo() {
        let mut app = App::new(Herdr::from_env(), View::Repos);
        let here = Location {
            tab: Some("w1:t1".into()),
            workspace: Some("w1".into()),
            ..Location::default()
        };
        let mut other = repo(&["w1:t1"], &["w1"]);
        other.root = PathBuf::from("/o");
        other.main_root = PathBuf::from("/o");
        let snap = |repos: Vec<Repo>| Snapshot {
            repos,
            here: here.clone(),
            gone: Vec::new(),
            error: None,
        };
        app.apply(snap(vec![repo(&["w1:t1"], &["w1"]), other.clone()]));
        assert_eq!(
            app.repo().map(|r| r.root.clone()),
            Some(PathBuf::from("/r"))
        );
        app.on_key(key('+'));
        // While the question is open, the tab agent moves to the other repo.
        other.agents.push(agent("w1:p1"));
        app.apply(snap(vec![repo(&["w1:t1"], &["w1"]), other]));
        assert_eq!(
            app.repo().map(|r| r.root.clone()),
            Some(PathBuf::from("/r")),
            "the selection waits"
        );
        assert_eq!(
            app.prompt.as_ref().map(Prompt::main),
            Some(Path::new("/r")),
            "the question keeps its repo"
        );
    }

    fn repo(tabs: &[&str], workspaces: &[&str]) -> Repo {
        Repo {
            main_root: PathBuf::from("/r"),
            base: None,
            root: PathBuf::from("/r"),
            name: "r".into(),
            branch: String::new(),
            tabs: tabs.iter().map(|s| s.to_string()).collect(),
            workspaces: workspaces.iter().map(|s| s.to_string()).collect(),
            agents: Vec::new(),
            files: Vec::new(),
            error: None,
            loaded: true,
            panes: 0,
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
            session: None,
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
    fn the_repo_of_the_tab_agent_is_selected_until_the_user_picks_one() {
        let mut app = App::new(Herdr::from_env(), View::Repos);
        let main = repo(&["w1:t1"], &["w1"]);
        let mut wt = repo(&["w1:t1"], &["w1"]);
        wt.root = PathBuf::from("/r/.claude/worktrees/w");
        let mut a = agent("w1:p1");
        a.tab = "w1:t1".into();
        wt.agents = vec![a];
        let here = Location {
            root: Some(PathBuf::from("/r")),
            checkout: None,
            tab: Some("w1:t1".into()),
            workspace: Some("w1".into()),
        };
        let snap = |repos: Vec<Repo>| Snapshot {
            repos,
            here: here.clone(),
            gone: Vec::new(),
            error: None,
        };
        app.apply(snap(vec![main.clone(), wt.clone()]));
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(wt.root.clone()));
        // The user picks the main checkout: later refreshes keep it.
        app.on_key(key('k'));
        app.apply(snap(vec![main.clone(), wt.clone()]));
        assert_eq!(
            app.repo().map(|r| r.root.clone()),
            Some(PathBuf::from("/r"))
        );
    }

    #[test]
    fn the_diff_view_follows_the_tab_agent_into_its_worktree_and_a_follows_again() {
        let mut app = diff_app();
        let main = repo(&["w1:t1"], &["w1"]);
        let mut wt = repo(&["w1:t1"], &["w1"]);
        wt.root = PathBuf::from("/r/.claude/worktrees/w");
        let here = Location {
            root: Some(PathBuf::from("/r")),
            checkout: Some("/r".into()),
            tab: Some("w1:t1".into()),
            workspace: Some("w1".into()),
        };
        let snap = |repos: Vec<Repo>| Snapshot {
            repos,
            here: here.clone(),
            gone: Vec::new(),
            error: None,
        };
        app.apply(snap(vec![main.clone(), wt.clone()]));
        assert_eq!(
            app.repo().map(|r| r.root.clone()),
            Some(PathBuf::from("/r"))
        );
        // The agent of this tab, whose process runs in the main checkout, moves into the worktree.
        let mut a = agent("w1:p1");
        a.tab = "w1:t1".into();
        a.dir = "/r".into();
        wt.agents = vec![a];
        app.apply(snap(vec![main.clone(), wt.clone()]));
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(wt.root.clone()));
        app.on_key(key('a'));
        assert!(app.follow_agent);
    }

    #[test]
    fn a_shell_in_a_worktree_opens_on_it_while_the_tab_agent_works_in_main() {
        let mut app = diff_app();
        let mut main = repo(&["w1:t1"], &["w1"]);
        let mut a = agent("w1:p1");
        a.tab = "w1:t1".into();
        a.dir = "/r".into();
        main.agents = vec![a];
        let mut wt = repo(&["w1:t1"], &["w1"]);
        wt.root = PathBuf::from("/r/.claude/worktrees/w");
        let here = Location {
            root: Some(PathBuf::from("/r")),
            checkout: Some(wt.root.clone()),
            tab: Some("w1:t1".into()),
            workspace: Some("w1".into()),
        };
        let snap = || Snapshot { repos: vec![main.clone(), wt.clone()], here: here.clone(), gone: Vec::new(), error: None };
        app.apply(snap());
        app.apply(snap());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(wt.root.clone()));
        // `a` asks for the agent: the view goes to it and stays with it.
        app.on_key(key('a'));
        app.apply(snap());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(PathBuf::from("/r")));
    }

    fn rows_of(app: &App) -> Vec<(String, String, bool, bool)> {
        app.checkout_rows().into_iter().map(|r| (r.label, r.rel, r.current, r.gone)).collect()
    }

    #[test]
    fn w_lists_the_checkouts_and_enter_shows_one_until_a_follows_again() {
        let (dir, main) = crate::worker::tests::repo_with_worktrees("app-checkouts");
        let mut snap = crate::worker::tests::snapshot_of(&main);
        // The agent of this tab works in the main checkout: following keeps the panel there.
        snap.here.tab = Some("w1:t1".into());
        let mut a = agent("w1:p1");
        a.tab = "w1:t1".into();
        a.dir = main.display().to_string();
        snap.repos[0].agents = vec![a];
        let (repos, here, gone) = (snap.repos.clone(), snap.here.clone(), snap.gone.clone());
        let again = || Snapshot { repos: repos.clone(), here: here.clone(), gone: gone.clone(), error: None };
        let mut app = diff_app();
        app.apply(snap);
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(main.clone()));

        app.on_key(key('w'));
        let sel = |app: &App| app.checkouts.as_ref().map(|c| c.sel);
        assert_eq!(sel(&app), Some(0));
        let wt = |w: &str| format!(".claude/worktrees/{w}");
        let row = |l: &str, rel: String, current, gone| (l.to_string(), rel, current, gone);
        assert_eq!(
            rows_of(&app),
            [
                row("main", ".".into(), true, false),
                row("det", wt("det"), false, false),
                row("feat", wt("feat"), false, false),
                row("old", wt("old"), false, true),
            ]
        );
        app.on_key(code(KeyCode::Up));
        assert_eq!(sel(&app), Some(0));
        for _ in 0..5 {
            app.on_key(code(KeyCode::Down));
        }
        assert_eq!(sel(&app), Some(3));
        // A worktree whose folder is gone cannot be picked.
        app.on_key(code(KeyCode::Enter));
        assert_eq!(sel(&app), Some(3));
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(main.clone()));

        app.on_key(code(KeyCode::Up));
        app.on_key(code(KeyCode::Enter));
        let feat = main.join(".claude/worktrees/feat");
        assert!(app.checkouts.is_none());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(feat.clone()));
        assert_eq!(app.panel_root(), feat);
        assert_eq!(app.message, Some(("showing feat; a follows the agent again".into(), false)));
        // The next refresh does not take the panel back to the agent's checkout.
        app.apply(again());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(feat.clone()));

        // The list opens on the shown checkout; Esc closes it and changes nothing.
        app.on_key(key('w'));
        assert_eq!(sel(&app), Some(2));
        assert!(rows_of(&app)[2].2);
        app.on_key(code(KeyCode::Esc));
        assert!(app.checkouts.is_none());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(feat.clone()));

        app.on_key(key('a'));
        app.apply(again());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(main.clone()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn typing_in_the_worktree_list_filters_it_and_esc_clears_then_closes() {
        let (dir, main) = crate::worker::tests::repo_with_worktrees("app-checkout-search");
        let mut app = diff_app();
        app.apply(crate::worker::tests::snapshot_of(&main));
        let shown = |app: &App| app.checkout_hits().into_iter().map(|h| h.row.label).collect::<Vec<_>>();
        let sel = |app: &App| app.checkouts.as_ref().map(|c| c.sel);
        let typed = |app: &mut App, text: &str| text.chars().for_each(|c| _ = app.on_key(key(c)));
        app.on_key(key('w'));
        assert_eq!(shown(&app), ["main", "det", "feat", "old"]);
        // j types into the filter: no checkout has a j, and Enter then picks nothing.
        typed(&mut app, "j");
        assert_eq!(app.checkouts.as_ref().map(|c| c.query.as_str()), Some("j"));
        assert!(shown(&app).is_empty());
        app.on_key(code(KeyCode::Enter));
        assert!(app.checkouts.is_some());
        app.on_key(code(KeyCode::Backspace));
        assert_eq!(shown(&app), ["main", "det", "feat", "old"]);

        // Fuzzy, best match first, the cursor on it; the matched letters are marked.
        typed(&mut app, "de");
        assert_eq!(shown(&app).first().map(String::as_str), Some("det"));
        assert_eq!(sel(&app), Some(0));
        assert_eq!(app.checkout_hits()[0].label_marks, [0, 1]);
        app.on_key(code(KeyCode::Down));
        assert_eq!(sel(&app), Some(1));
        app.on_key(ctrl('p'));
        assert_eq!(sel(&app), Some(0));
        app.on_key(ctrl('n'));
        app.on_key(code(KeyCode::Up));
        assert_eq!(sel(&app), Some(0));

        // Esc clears the text first, then closes.
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.checkouts.as_ref().map(|c| c.query.as_str()), Some(""));
        assert_eq!(shown(&app).len(), 4);
        app.on_key(code(KeyCode::Esc));
        assert!(app.checkouts.is_none());

        // The path matches too.
        app.on_key(key('w'));
        typed(&mut app, "worktrees/det");
        assert_eq!(shown(&app), ["det"]);
        assert_eq!(app.checkout_hits()[0].rel_marks.len(), "worktrees/det".len());
        app.on_key(ctrl('u'));
        // A checkout whose folder is gone still cannot be picked.
        typed(&mut app, "old");
        assert_eq!(shown(&app).first().map(String::as_str), Some("old"));
        app.on_key(code(KeyCode::Enter));
        assert!(app.checkouts.is_some());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(main.clone()));
        app.on_key(ctrl('u'));
        typed(&mut app, "feat");
        app.on_key(code(KeyCode::Enter));
        assert!(app.checkouts.is_none());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(main.join(".claude/worktrees/feat")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn worktree_paths_are_shown_from_the_main_checkout() {
        let rel = |p: &str| relative(Path::new(p), Path::new("/r/main"));
        assert_eq!(rel("/r/main"), ".");
        assert_eq!(rel("/r/main/.claude/worktrees/w"), ".claude/worktrees/w");
        assert_eq!(rel("/r/feat"), "../feat");
        assert_eq!(rel("/t/w"), "../../t/w");
    }

    #[test]
    fn a_click_on_a_worktree_row_shows_it_and_a_click_below_the_rows_closes_the_list() {
        let mut app = diff_app();
        let main = repo(&[], &[]);
        let mut wt = repo(&[], &[]);
        wt.root = PathBuf::from("/r/.claude/worktrees/w");
        wt.branch = "w".into();
        let here = Location { root: Some("/r".into()), checkout: Some("/r".into()), tab: None, workspace: None };
        app.apply(Snapshot { repos: vec![main, wt.clone()], here, gone: Vec::new(), error: None });
        app.on_key(key('w'));
        // The list's title takes the header row; its rows follow.
        let first_row = ui::TAB_BAR_ROWS + 1;
        app.on_mouse(click(5, first_row + 1), WIDTH);
        assert!(app.checkouts.is_none());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(wt.root.clone()));
        app.on_key(key('w'));
        app.on_mouse(click(5, first_row + 4), WIDTH);
        assert!(app.checkouts.is_none());
        assert_eq!(app.repo().map(|r| r.root.clone()), Some(wt.root.clone()));
    }

    /// The main checkout `/r` and worktrees of it, one per branch, in that order.
    fn checkouts_of(branches: &[&str]) -> Vec<Repo> {
        let mut main = repo(&[], &[]);
        main.branch = "main".into();
        let mut out = vec![main];
        for b in branches {
            let mut wt = repo(&[], &[]);
            wt.root = PathBuf::from(format!("/r/.claude/worktrees/{b}"));
            wt.branch = (*b).into();
            out.push(wt);
        }
        out
    }

    fn here_main(tab: Option<&str>) -> Location {
        Location { root: Some("/r".into()), checkout: Some("/r".into()), tab: tab.map(Into::into), workspace: None }
    }

    fn snap_of(repos: Vec<Repo>, here: Location) -> Snapshot {
        Snapshot { repos, here, gone: Vec::new(), error: None }
    }

    fn selected_checkout(app: &App) -> Option<String> {
        let sel = app.checkouts.as_ref()?.sel;
        app.checkout_hits().into_iter().nth(sel).map(|h| h.row.label)
    }

    #[test]
    fn the_worktree_list_keeps_the_selected_checkout_when_a_refresh_reorders_it() {
        let mut app = diff_app();
        app.apply(snap_of(checkouts_of(&["a", "b"]), here_main(None)));
        app.on_key(key('w'));
        app.on_key(code(KeyCode::Down));
        assert_eq!(selected_checkout(&app).as_deref(), Some("a"));
        // An agent starts in b: the worker now lists b first.
        let mut repos = checkouts_of(&["a", "b"]);
        repos.swap(1, 2);
        app.apply(snap_of(repos, here_main(None)));
        assert_eq!(selected_checkout(&app).as_deref(), Some("a"));
        app.on_key(code(KeyCode::Enter));
        assert_eq!(app.repo().map(|r| r.branch.clone()).as_deref(), Some("a"));
    }

    #[test]
    fn the_worktree_list_cursor_stays_on_a_row_when_the_list_gets_shorter() {
        let mut app = diff_app();
        app.apply(snap_of(checkouts_of(&["a", "b"]), here_main(None)));
        app.on_key(key('w'));
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Down));
        assert_eq!(selected_checkout(&app).as_deref(), Some("b"));
        app.apply(snap_of(checkouts_of(&["a"]), here_main(None)));
        let sel = app.checkouts.as_ref().map(|c| c.sel);
        assert_eq!(sel, Some(1), "the cursor is clamped to the last row");
        assert_eq!(app.checkouts_offset(), 0);
        app.on_key(code(KeyCode::Enter));
        assert_eq!(app.repo().map(|r| r.branch.clone()).as_deref(), Some("a"));
    }

    #[test]
    fn the_tab_agent_is_not_followed_while_the_worktree_list_is_open() {
        let mut app = diff_app();
        app.apply(snap_of(checkouts_of(&["a"]), here_main(Some("w1:t1"))));
        app.on_key(key('w'));
        // The agent of this tab starts in a: the list stays on the checkout it opened on.
        let mut repos = checkouts_of(&["a"]);
        let mut a = agent("w1:p1");
        a.tab = "w1:t1".into();
        // Its process runs in the main checkout moater opened on, so it is followed.
        a.dir = "/r".into();
        repos[1].agents = vec![a];
        app.apply(snap_of(repos.clone(), here_main(Some("w1:t1"))));
        assert_eq!(app.repo().map(|r| r.branch.clone()).as_deref(), Some("main"));
        assert_eq!(selected_checkout(&app).as_deref(), Some("main"));
        app.on_key(code(KeyCode::Esc));
        app.apply(snap_of(repos, here_main(Some("w1:t1"))));
        assert_eq!(app.repo().map(|r| r.branch.clone()).as_deref(), Some("a"));
    }

    #[test]
    fn esc_on_the_worktree_filter_puts_the_cursor_on_the_shown_checkout() {
        let mut app = diff_app();
        app.apply(snap_of(checkouts_of(&["a", "b"]), here_main(None)));
        app.on_key(key('w'));
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Enter));
        app.on_key(key('w'));
        for c in "a".chars() {
            app.on_key(key(c));
        }
        app.on_key(code(KeyCode::Esc));
        assert_eq!(app.checkouts.as_ref().map(|c| c.query.as_str()), Some(""));
        assert_eq!(selected_checkout(&app).as_deref(), Some("b"));
    }

    #[test]
    fn a_picked_worktree_that_is_removed_gives_a_note_and_follows_again() {
        let mut app = diff_app();
        app.apply(snap_of(checkouts_of(&["a", "b"]), here_main(None)));
        app.on_key(key('w'));
        app.on_key(code(KeyCode::Down));
        app.on_key(code(KeyCode::Enter));
        assert!(!app.follow_agent);
        app.apply(snap_of(checkouts_of(&["b"]), here_main(None)));
        assert!(app.follow_agent);
        let shown = app.repo().map(|r| r.branch.clone()).unwrap();
        assert_eq!(app.message, Some((format!("a is gone; showing {shown}"), false)));
    }

    fn wheel(down: bool) -> MouseEvent {
        MouseEvent {
            kind: if down { MouseEventKind::ScrollDown } else { MouseEventKind::ScrollUp },
            column: 5,
            row: 5,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn the_help_scrolls_and_stops_at_its_last_line() {
        // A short pane: the help has more lines than rows.
        const SHORT_ROWS: usize = 5;
        for mut app in [diff_app(), repos_app()] {
            app.diff_rows = SHORT_ROWS;
            app.on_key(key('?'));
            let max = ui::help_max_scroll(&app);
            assert!(max > 0, "the help fits: nothing to scroll");
            app.on_key(key('j'));
            app.on_key(code(KeyCode::Down));
            assert_eq!(app.help_scroll, 2);
            app.on_key(key('k'));
            assert_eq!(app.help_scroll, 1);
            app.on_key(code(KeyCode::PageDown));
            assert_eq!(app.help_scroll, (1 + ui::help_rows(&app)).min(max));
            for _ in 0..max {
                app.on_key(code(KeyCode::PageDown));
            }
            assert_eq!(app.help_scroll, max, "clamped at the last line");
            app.on_key(code(KeyCode::PageUp));
            assert_eq!(app.help_scroll, max.saturating_sub(ui::help_rows(&app)));
            app.on_mouse(wheel(true), WIDTH);
            assert!(app.help);
            assert_eq!(app.help_scroll, (max.saturating_sub(ui::help_rows(&app)) + WHEEL_ROWS).min(max));
            for _ in 0..max {
                app.on_mouse(wheel(false), WIDTH);
            }
            assert_eq!(app.help_scroll, 0);
            assert!(app.help);
            // Any other key closes it; it opens again at the top.
            app.on_key(key('x'));
            assert!(!app.help);
            app.on_key(code(KeyCode::Down));
            app.on_key(key('?'));
            assert_eq!(app.help_scroll, 0);
        }
    }

    #[test]
    fn scope_filters_by_tab_then_workspace() {
        let here = Location {
            root: Some(PathBuf::from("/r")),
            checkout: None,
            tab: Some("w1:t1".into()),
            workspace: Some("w1".into()),
        };
        let mut elsewhere = repo(&["w1:t1"], &["w1"]);
        elsewhere.root = PathBuf::from("/other");
        elsewhere.main_root = PathBuf::from("/other");
        assert!(in_scope(&repo(&[], &[]), Scope::Repo, &here));
        assert!(!in_scope(&elsewhere, Scope::Repo, &here));
        // A worktree of the repo here is in the repo scope.
        let mut worktree = repo(&[], &[]);
        worktree.root = PathBuf::from("/r/.claude/worktrees/w");
        assert!(in_scope(&worktree, Scope::Repo, &here));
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
