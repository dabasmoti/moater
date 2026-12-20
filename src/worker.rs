//! Background refresh: reads the herdr panes, groups them by git repo and reads each
//! repo's changes, so a slow `git status` never blocks the UI.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use crate::claude;
use crate::git::{self, FileChange};
use crate::herdr::{Herdr, Pane};

#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
    /// The main checkout this repo belongs to: `root` itself, unless `root` is a linked
    /// git worktree.
    pub main_root: PathBuf,
    pub name: String,
    pub branch: String,
    /// For a linked worktree: the commit its branch left the main branch at, and that
    /// branch's name. Its files and diffs are against this commit, like a pull request.
    pub base: Option<(String, String)>,
    /// herdr tabs and workspaces with a pane in this repo.
    pub tabs: Vec<String>,
    pub workspaces: Vec<String>,
    /// Agent panes working in this repo.
    pub agents: Vec<Pane>,
    /// herdr panes of any kind (shell, editor, agent) whose folder is inside this checkout.
    /// A worktree with one is never removed: its program would lose its folder.
    pub panes: usize,
    pub files: Vec<FileChange>,
    pub error: Option<String>,
    /// Whether `files` was read. A worktree with no pane or agent, and not selected, is
    /// listed with its branch only: reading git for every worktree each refresh is too slow.
    pub loaded: bool,
}

impl Repo {
    pub fn totals(&self) -> (u32, u32) {
        self.files.iter().fold((0, 0), |(a, r), f| {
            (a + f.added.unwrap_or(0), r + f.removed.unwrap_or(0))
        })
    }
}

/// Where moater runs: the main checkout of the repo of its working directory, the checkout
/// itself (a worktree when moater opened in one), and its pane's tab and workspace (`None`
/// outside herdr).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Location {
    pub root: Option<PathBuf>,
    pub checkout: Option<PathBuf>,
    pub tab: Option<String>,
    pub workspace: Option<String>,
}

pub struct Snapshot {
    pub repos: Vec<Repo>,
    pub here: Location,
    /// Checkouts git still lists whose folder is gone, with their main checkout. They are
    /// not repos (nothing to read), but the worktree list shows them.
    pub gone: Vec<(PathBuf, git::Worktree)>,
    /// Set when herdr could not be read; the snapshot then holds the current directory's repo.
    pub error: Option<String>,
}

/// A request to the worker: refresh now, and when `Some`, the repo the UI selected, whose
/// files are read even when no pane works in it.
pub type Refresh = Option<PathBuf>;

/// Refresh every `every`, or at once when a message arrives on `refresh`. `cwd` is the
/// folder moater runs in. With `here_first`, the first refresh sends a snapshot of only the
/// checkout there and the repos of its tab before the full one (see `collect`).
/// The thread ends when the UI drops either channel.
pub fn spawn(herdr: Herdr, cwd: Option<PathBuf>, here_first: bool, every: Duration, refresh: Receiver<Refresh>, out: Sender<Snapshot>) {
    thread::spawn(move || {
        let mut selected: Option<PathBuf> = None;
        let mut sessions = claude::Sessions::default();
        let mut cache = GitCache::default();
        // Only the first refresh sends the panel's own checkout ahead: later ones replace a
        // full list, which must not shrink for a moment.
        let mut early = here_first;
        loop {
            let snap = collect(&herdr, cwd.as_deref(), selected.as_deref(), &mut sessions, &mut cache, early.then_some(&out));
            early = false;
            if out.send(snap).is_err() {
                return;
            }
            let mut take = |r: Refresh| {
                if r.is_some() {
                    selected = r;
                }
            };
            match refresh.recv_timeout(every) {
                Ok(r) => {
                    take(r);
                    while let Ok(r) = refresh.try_recv() {
                        take(r);
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
}

/// A worktree's base (`git::branch_base`), with the HEAD and main commits it was found at.
type CachedBase = (String, (String, String));

/// git facts kept from one refresh to the next, so a refresh in which nothing moved starts
/// only the git processes that read changes.
#[derive(Default)]
pub struct GitCache {
    /// The main checkout of each checkout: it does not change while the checkout exists.
    main_roots: Mutex<HashMap<PathBuf, PathBuf>>,
    /// The base of each linked worktree, and the HEAD and main commits it was found at.
    bases: Mutex<HashMap<PathBuf, CachedBase>>,
}

impl GitCache {
    fn main_root(&self, root: &Path) -> PathBuf {
        let mut known = self.main_roots.lock().unwrap_or_else(|e| e.into_inner());
        known.entry(root.to_path_buf()).or_insert_with(|| git::main_root(root)).clone()
    }

    /// `git::branch_base` of `root`. While HEAD and the main branch stay at the commits of
    /// the last refresh, the base is the same and one `rev-parse` checks that. The main
    /// branch's name is found once; it is found again only when that branch is gone.
    fn base(&self, root: &Path) -> Option<(String, String)> {
        let old = self.bases.lock().unwrap_or_else(|e| e.into_inner()).get(root).cloned();
        let found = match old {
            Some((key, (sha, name))) => match git::heads(root, &name) {
                Some(now) if now == key => Some((key, (sha, name))),
                Some(now) => git::merge_base(root, &name).map(|sha| (now, (sha, name))),
                None => None,
            },
            None => None,
        };
        let found = found.or_else(|| {
            let (sha, name) = git::branch_base(root)?;
            Some((git::heads(root, &name)?, (sha, name)))
        });
        let mut bases = self.bases.lock().unwrap_or_else(|e| e.into_inner());
        match &found {
            Some(entry) => bases.insert(root.to_path_buf(), entry.clone()),
            None => bases.remove(root),
        };
        found.map(|(_, base)| base)
    }

    /// Forget checkouts that are no longer listed: removed worktrees.
    fn retain(&mut self, listed: impl Fn(&Path) -> bool) {
        self.main_roots.get_mut().unwrap_or_else(|e| e.into_inner()).retain(|k, _| listed(k));
        self.bases.get_mut().unwrap_or_else(|e| e.into_inner()).retain(|k, _| listed(k));
    }
}

/// Read the panes and the changes of the repos they work in. With `early`, the checkout
/// moater runs in and the repos of its tab's panes are read first and sent there at once, so
/// the panel shows its own diff before the rest is read: a large repo with many worktrees
/// takes seconds for all of them.
fn collect(
    herdr: &Herdr,
    cwd: Option<&Path>,
    selected: Option<&Path>,
    sessions: &mut claude::Sessions,
    cache: &mut GitCache,
    early: Option<&Sender<Snapshot>>,
) -> Snapshot {
    let (panes, error) = match herdr.panes() {
        Ok(p) => (p, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let config_dirs = claude::config_dirs();
    // Our own pane runs from the plugin folder, which is not a repo the user works in.
    // A Claude agent can work in a worktree while its process stays in the main checkout:
    // each other pane comes with the folder it works in.
    let others: Vec<(&Pane, String)> = panes
        .iter()
        .filter(|p| herdr.self_pane.as_ref() != Some(&p.id))
        .map(|pane| {
            let dir = pane
                .session
                .as_deref()
                .and_then(|s| sessions.session_dir(&config_dirs, &pane.dir, s))
                .map_or_else(|| pane.dir.clone(), |d| d.display().to_string());
            (pane, dir)
        })
        .collect();
    // Every folder a pane is in: its process folder and, for Claude, its session's folder.
    let pane_dirs: Vec<PathBuf> = others
        .iter()
        .flat_map(|(pane, dir)| [PathBuf::from(&pane.dir), PathBuf::from(dir)])
        .collect();
    let shown: Vec<&str> = panes.iter().filter_map(|p| p.session.as_deref()).collect();
    sessions.retain(&shown);
    let mut roots: HashMap<String, Option<PathBuf>> = HashMap::new();
    // The repo moater runs in is always listed, even when no other pane works in it.
    let root_here = cwd.and_then(git::repo_root);
    // Read our location from the live pane list: the env values go stale when the pane moves.
    let me = panes.iter().find(|p| herdr.self_pane.as_ref() == Some(&p.id));
    let here = Location {
        root: root_here.as_deref().map(|r| cache.main_root(r)),
        checkout: root_here.clone(),
        tab: me.map(|p| p.tab.clone()).or_else(|| herdr.tab.clone()),
        workspace: me.map(|p| p.workspace.clone()).or_else(|| herdr.workspace.clone()),
    };
    // Repos read for the early snapshot; this refresh does not read them again.
    let mut done: BTreeMap<PathBuf, Repo> = BTreeMap::new();
    if let Some(out) = early {
        // What the first frame shows: `App::apply` selects the checkout here, then follows
        // an agent of this tab.
        let in_tab = others.iter().filter(|(p, _)| here.tab.as_ref() == Some(&p.tab));
        let mut repos = group(in_tab, &mut roots);
        if let Some(root) = &root_here {
            repos.entry(root.clone()).or_insert_with(|| new_repo(root.clone()));
        }
        for repo in repos.values_mut() {
            repo.main_root = cache.main_root(&repo.root);
        }
        count_panes(&mut repos, &pane_dirs);
        load_all(repos.values_mut().collect(), cache);
        let mut rows: Vec<Repo> = repos.values().cloned().collect();
        rows.sort_by_key(row_order);
        // A UI that is gone also fails the send of the full snapshot, which ends the worker.
        let _ = out.send(Snapshot { repos: rows, here: here.clone(), gone: Vec::new(), error: error.clone() });
        done = repos;
    }
    let mut repos = group(others.iter(), &mut roots);
    if let Some(root) = &root_here {
        repos.entry(root.clone()).or_insert_with(|| new_repo(root.clone()));
    }
    // Repos a pane works in (and the one here) are read every refresh; worktrees added below
    // only when selected.
    let mut active: Vec<PathBuf> = repos.keys().cloned().collect();
    active.extend(selected.map(Path::to_path_buf));
    let gone = add_worktrees(&mut repos, cache);
    cache.retain(|p| repos.contains_key(p) || root_here.as_deref() == Some(p));
    count_panes(&mut repos, &pane_dirs);
    for repo in repos.values_mut() {
        if let Some(read) = done.remove(&repo.root) {
            repo.branch = read.branch;
            repo.base = read.base;
            repo.files = read.files;
            repo.error = read.error;
            repo.loaded = read.loaded;
        }
    }
    load_all(repos.values_mut().filter(|r| active.contains(&r.root) && !r.loaded).collect(), cache);
    let mut repos: Vec<Repo> = repos.into_values().collect();
    repos.sort_by_key(row_order);
    Snapshot {
        repos,
        here,
        gone,
        error,
    }
}

/// The repos `panes` work in, each pane given with the folder it works in, with their tabs,
/// workspaces and agents. `roots` keeps the repo of each folder already asked.
fn group<'a>(
    panes: impl Iterator<Item = &'a (&'a Pane, String)>,
    roots: &mut HashMap<String, Option<PathBuf>>,
) -> BTreeMap<PathBuf, Repo> {
    let mut repos: BTreeMap<PathBuf, Repo> = BTreeMap::new();
    for (pane, dir) in panes {
        let root = pane_root(&[Path::new(dir), Path::new(&pane.dir)], |d| {
            roots
                .entry(d.display().to_string())
                .or_insert_with(|| git::repo_root(d))
                .clone()
        });
        let Some(root) = root else { continue };
        let repo = repos.entry(root.clone()).or_insert_with(|| new_repo(root));
        if !repo.tabs.contains(&pane.tab) {
            repo.tabs.push(pane.tab.clone());
        }
        if !repo.workspaces.contains(&pane.workspace) {
            repo.workspaces.push(pane.workspace.clone());
        }
        if pane.agent.is_some() {
            repo.agents.push((*pane).clone());
        }
    }
    repos
}

/// Repos whose changes are read at once. Each read runs `git status` over the whole
/// checkout; in a large repo many of them at once fight for the disk and the CPU, and the
/// last one ends later than if they ran a few at a time.
const GIT_THREADS: usize = 4;

/// `load` every repo in `repos`, `GIT_THREADS` at a time.
fn load_all(repos: Vec<&mut Repo>, cache: &GitCache) {
    for_each_bounded(repos, GIT_THREADS, |repo| load(repo, cache));
}

/// The repo a pane works in: the repo of the first of `dirs` (its Claude session's folder,
/// then its process folder) that is in one.
/// A session folder outside git (`/add-dir ~/notes`) must not hide the agent.
fn pane_root(dirs: &[&Path], mut root_of: impl FnMut(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
    dirs.iter().find_map(|d| root_of(d))
}

/// Count for each checkout the pane folders inside it. A folder in a worktree is also inside
/// its main checkout when the worktree lies under it; that count only matters for worktrees.
/// Paths are compared resolved: `git worktree list` can give a symlinked path where herdr
/// gives the real one, and a missed pane would let `D` remove the folder a shell is in.
fn count_panes(repos: &mut BTreeMap<PathBuf, Repo>, pane_dirs: &[PathBuf]) {
    let dirs: Vec<PathBuf> = pane_dirs.iter().map(|d| resolved(d)).collect();
    for repo in repos.values_mut() {
        let root = resolved(&repo.root);
        repo.panes = dirs.iter().filter(|d| d.starts_with(&root)).count();
    }
}

/// `p` with symlinks resolved, or as it is when it cannot be (a folder that is gone).
pub fn resolved(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// Rows of one repo stay together: the main checkout, then its worktrees with an agent,
/// then the other worktrees, each group by name.
fn row_order(r: &Repo) -> (PathBuf, bool, bool, String) {
    (r.main_root.clone(), r.root != r.main_root, r.agents.is_empty(), r.name.to_lowercase())
}

/// Read a repo's branch, its base when it is a linked worktree, and its changed files.
fn load(repo: &mut Repo, cache: &GitCache) {
    repo.branch = git::branch(&repo.root);
    if repo.root != repo.main_root {
        repo.base = cache.base(&repo.root);
    }
    match git::changes(&repo.root, repo.base.as_ref().map(|(sha, _)| sha.as_str())) {
        Ok(files) => repo.files = files,
        Err(e) => repo.error = Some(e),
    }
    repo.loaded = true;
}

/// Set each repo's main checkout, and add every checkout git lists for it (worktrees in
/// `.claude/worktrees`, `~/.t3`, `~/.codex` or anywhere else) with its branch, even when no
/// pane works in them. They take the tabs and workspaces of the repo's listed checkouts, so
/// the tab and workspace scopes show them with it. Returns the checkouts whose folder is
/// gone, with their main checkout.
fn add_worktrees(repos: &mut BTreeMap<PathBuf, Repo>, cache: &GitCache) -> Vec<(PathBuf, git::Worktree)> {
    let mut gone = Vec::new();
    let mut mains: BTreeMap<PathBuf, (Vec<String>, Vec<String>)> = BTreeMap::new();
    for repo in repos.values_mut() {
        repo.main_root = cache.main_root(&repo.root);
        let (tabs, workspaces) = mains.entry(repo.main_root.clone()).or_default();
        tabs.extend(repo.tabs.iter().cloned());
        workspaces.extend(repo.workspaces.iter().cloned());
    }
    for (main, (tabs, workspaces)) in mains {
        for wt in git::worktrees(&main) {
            // A gone folder has nothing to read; it is only listed.
            if wt.gone {
                gone.push((main.clone(), wt));
                continue;
            }
            let repo = repos.entry(wt.path.clone()).or_insert_with(|| new_repo(wt.path));
            // A repo a pane works in already has the main git gave it; only a repo that was
            // its own main (or is new) takes this one.
            if repo.main_root == repo.root {
                repo.main_root = main.clone();
            }
            // A worktree folder named like the repo (`~/.codex/worktrees/abcd/repo`) gets its
            // parent folder too, so the rows can be told apart.
            if repo.root != main && repo.root.file_name() == main.file_name()
                && let Some(parent) = repo.root.parent().and_then(Path::file_name)
            {
                repo.name = format!("{}/{}", parent.to_string_lossy(), repo.name);
            }
            if repo.branch.is_empty() {
                repo.branch = wt.branch;
            }
            for t in &tabs {
                if !repo.tabs.contains(t) {
                    repo.tabs.push(t.clone());
                }
            }
            for w in &workspaces {
                if !repo.workspaces.contains(w) {
                    repo.workspaces.push(w.clone());
                }
            }
        }
    }
    gone
}

/// Run `f` on every item, on at most `limit` threads at once.
fn for_each_bounded<T: Send>(items: Vec<T>, limit: usize, f: impl Fn(T) + Sync) {
    let threads = limit.min(items.len());
    let queue = Mutex::new(items.into_iter());
    let next = || queue.lock().unwrap_or_else(|e| e.into_inner()).next();
    thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                while let Some(item) = next() {
                    f(item);
                }
            });
        }
    });
}

fn new_repo(root: PathBuf) -> Repo {
    let name = root.file_name().map_or_else(
        || root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    Repo {
        main_root: root.clone(),
        root,
        name,
        branch: String::new(),
        base: None,
        tabs: Vec::new(),
        workspaces: Vec::new(),
        agents: Vec::new(),
        files: Vec::new(),
        error: None,
        loaded: false,
        panes: 0,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn a_claude_session_folder_outside_git_keeps_the_pane_in_its_process_repo() {
        // `/add-dir ~/notes`: the session log names a folder that is in no repo.
        let root_of = |d: &Path| d.starts_with("/r").then(|| PathBuf::from("/r"));
        assert_eq!(pane_root(&[Path::new("/notes"), Path::new("/r/src")], root_of), Some(PathBuf::from("/r")));
        assert_eq!(pane_root(&[Path::new("/r/x"), Path::new("/notes")], root_of), Some(PathBuf::from("/r")));
        assert_eq!(pane_root(&[Path::new("/notes"), Path::new("/tmp")], root_of), None);
    }

    #[test]
    fn a_pane_counts_for_a_checkout_git_lists_through_a_symlink() {
        let dir = std::env::temp_dir().join(format!("moater-count-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let real = dir.join("real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // git lists the worktree by its symlinked path; herdr gives the shell's real folder.
        let mut repos = BTreeMap::from([(link.clone(), new_repo(link.clone()))]);
        count_panes(&mut repos, &[real.join("src")]);
        assert_eq!(repos[&link].panes, 1);
        // And the other way round.
        let mut repos = BTreeMap::from([(real.clone(), new_repo(real.clone()))]);
        count_panes(&mut repos, &[link.join("src")]);
        assert_eq!(repos[&real].panes, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn panes_of_any_kind_count_for_the_checkout_they_are_in() {
        let mut repos = BTreeMap::new();
        for root in ["/r", "/r/.claude/worktrees/w", "/r/.claude/worktrees/x"] {
            repos.insert(PathBuf::from(root), new_repo(PathBuf::from(root)));
        }
        // A shell in w's sub folder, and a Claude whose process is in /r but works in x.
        let dirs = ["/r/.claude/worktrees/w/src", "/r", "/r/.claude/worktrees/x"].map(PathBuf::from);
        count_panes(&mut repos, &dirs);
        let count = |repos: &BTreeMap<PathBuf, Repo>, r: &str| repos[Path::new(r)].panes;
        assert_eq!((count(&repos, "/r/.claude/worktrees/w"), count(&repos, "/r/.claude/worktrees/x")), (1, 1));
        // A folder that only starts with the same letters is not inside.
        count_panes(&mut repos, &[PathBuf::from("/r/.claude/worktrees/wx")]);
        assert_eq!(count(&repos, "/r/.claude/worktrees/w"), 0);
    }

    /// 4 repos with 2 worktrees each; a pane works in each main checkout and its first
    /// worktree. Gives the repos map as `collect` builds it from the panes, and the active roots.
    fn four_repos(name: &str) -> (PathBuf, BTreeMap<PathBuf, Repo>, Vec<PathBuf>) {
        use crate::git::tests::sh;
        let dir = std::env::temp_dir().join(format!("moater-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut repos = BTreeMap::new();
        for i in 0..4 {
            let r = resolved(&{ let r = dir.join(format!("r{i}")); std::fs::create_dir_all(&r).unwrap(); r });
            sh(&r, &["init", "-q", "-b", "main"]);
            std::fs::write(r.join("a"), "a\n").unwrap();
            sh(&r, &["add", "."]);
            sh(&r, &["commit", "-q", "-m", "i"]);
            for w in ["w0", "w1"] {
                sh(&r, &["worktree", "add", "-q", "-b", w, r.join(".claude/worktrees").join(w).to_str().unwrap()]);
            }
            for root in [r.clone(), r.join(".claude/worktrees/w0")] {
                repos.insert(root.clone(), new_repo(root));
            }
        }
        let active = repos.keys().cloned().collect();
        (dir, repos, active)
    }

    /// One refresh of the git work of `collect`, on this thread so `git::RUNS` counts it.
    fn refresh(base: &BTreeMap<PathBuf, Repo>, active: &[PathBuf], cache: &GitCache) -> (usize, BTreeMap<PathBuf, Repo>) {
        let mut repos = base.clone();
        crate::git::RUNS.with(|r| r.set(0));
        add_worktrees(&mut repos, cache);
        for repo in repos.values_mut().filter(|r| active.contains(&r.root)) {
            load(repo, cache);
        }
        (crate::git::RUNS.with(std::cell::Cell::get), repos)
    }

    #[test]
    fn a_refresh_with_nothing_changed_asks_git_only_for_status_and_diffs() {
        let (dir, repos, active) = four_repos("refresh-count");
        let cache = GitCache::default();
        let (first, _) = refresh(&repos, &active, &cache);
        let (second, _) = refresh(&repos, &active, &cache);
        // Per main checkout: worktree list, branch, status, diff base, numstat (5);
        // per active worktree: branch, the HEAD/main check, status, name-status, numstat (5).
        const NOTHING_CHANGED: usize = 4 * 5 + 4 * 5;
        assert_eq!(second, NOTHING_CHANGED, "first refresh {first}");
        // A commit in a worktree moves its HEAD, and the main branch moves on: the base follows.
        let wt = dir.join("r0/.claude/worktrees/w0");
        crate::git::tests::sh(&wt, &["commit", "-q", "--allow-empty", "-m", "w"]);
        let main = dir.join("r0");
        std::fs::write(main.join("b"), "b\n").unwrap();
        crate::git::tests::sh(&main, &["add", "."]);
        crate::git::tests::sh(&main, &["commit", "-q", "-m", "m"]);
        sh_merge_into(&wt);
        let (_, after) = refresh(&repos, &active, &cache);
        let fresh = git::branch_base(&wt).unwrap();
        assert_eq!(after[&resolved(&wt)].base.as_ref(), Some(&fresh));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A repo with a branch worktree, a detached one and one whose folder was deleted, in a
    /// folder of its own for the test `name`. Gives the folder and the main checkout.
    pub(crate) fn repo_with_worktrees(name: &str) -> (PathBuf, PathBuf) {
        use crate::git::tests::sh;
        let dir = std::env::temp_dir().join(format!("moater-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let main = dir.join("repo");
        std::fs::create_dir_all(&main).unwrap();
        let main = resolved(&main);
        sh(&main, &["init", "-q", "-b", "main"]);
        sh(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let at = |w: &str| main.join(".claude/worktrees").join(w).display().to_string();
        sh(&main, &["worktree", "add", "-q", "-b", "feat", &at("feat")]);
        sh(&main, &["worktree", "add", "-q", "--detach", &at("det")]);
        sh(&main, &["worktree", "add", "-q", "-b", "old", &at("old")]);
        std::fs::remove_dir_all(at("old")).unwrap();
        (dir, main)
    }

    /// The snapshot a refresh makes of `main` and its checkouts, each loaded, with moater
    /// in `main`.
    pub(crate) fn snapshot_of(main: &Path) -> Snapshot {
        let cache = GitCache::default();
        let mut repos = BTreeMap::from([(main.to_path_buf(), new_repo(main.to_path_buf()))]);
        let gone = add_worktrees(&mut repos, &cache);
        for repo in repos.values_mut() {
            load(repo, &cache);
        }
        let mut repos: Vec<Repo> = repos.into_values().collect();
        repos.sort_by_key(row_order);
        let here = Location { root: Some(main.to_path_buf()), checkout: Some(main.to_path_buf()), tab: None, workspace: None };
        Snapshot { repos, here, gone, error: None }
    }

    #[test]
    fn a_worktree_whose_folder_is_gone_is_not_a_repo_but_is_reported() {
        let (dir, main) = repo_with_worktrees("checkouts-gone");
        let snap = snapshot_of(&main);
        let wt = main.join(".claude/worktrees");
        let roots: Vec<_> = snap.repos.iter().map(|r| (r.root.clone(), r.branch.clone())).collect();
        assert_eq!(roots, [(main.clone(), "main".into()), (wt.join("det"), roots[1].1.clone()), (wt.join("feat"), "feat".into())]);
        assert!(roots[1].1.starts_with("detached@"), "{roots:?}");
        let gone: Vec<_> = snap.gone.iter().map(|(m, w)| (m.clone(), w.path.clone(), w.branch.clone(), w.gone)).collect();
        assert_eq!(gone, [(main.clone(), wt.join("old"), "old".into(), true)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A repo at `dir/name` with one commit and one uncommitted change.
    fn changed_repo(dir: &Path, name: &str) -> PathBuf {
        use crate::git::tests::sh;
        let r = dir.join(name);
        std::fs::create_dir_all(&r).unwrap();
        let r = resolved(&r);
        sh(&r, &["init", "-q", "-b", "main"]);
        std::fs::write(r.join("a"), "a\n").unwrap();
        sh(&r, &["add", "."]);
        sh(&r, &["commit", "-q", "-m", "i"]);
        std::fs::write(r.join("a"), "b\n").unwrap();
        r
    }

    #[test]
    fn the_first_snapshot_holds_the_panel_checkout_before_the_other_repos_are_read() {
        let dir = std::env::temp_dir().join(format!("moater-here-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (here, other) = (changed_repo(&dir, "here"), changed_repo(&dir, "other"));
        // herdr's pane list: the panel and a shell in its tab, and a shell in another tab.
        let pane = |id: &str, tab: &str, cwd: &Path| {
            serde_json::json!({"pane_id": id, "workspace_id": "w1", "tab_id": tab, "cwd": cwd.display().to_string()})
        };
        let list = serde_json::json!({"result": {"panes": [
            pane("w1:p1", "w1:t1", &here), pane("w1:p2", "w1:t1", &here), pane("w1:p3", "w1:t2", &other)
        ]}});
        std::fs::write(dir.join("panes.json"), list.to_string()).unwrap();
        let bin = dir.join("herdr");
        std::fs::write(&bin, format!("#!/bin/sh\ncat '{}'\n", dir.join("panes.json").display())).unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let herdr = Herdr::with_bin(bin.to_str().unwrap(), "w1:p1", "w1:t1");
        let (refresh_tx, refresh_rx) = std::sync::mpsc::channel();
        let (out_tx, out_rx) = std::sync::mpsc::channel();
        const NO_TIMED_REFRESH: Duration = Duration::from_secs(3600);
        const WAIT: Duration = Duration::from_secs(30);
        spawn(herdr, Some(here.clone()), true, NO_TIMED_REFRESH, refresh_rx, out_tx);
        let loaded = |s: &Snapshot| -> Vec<(PathBuf, usize)> {
            s.repos.iter().filter(|r| r.loaded).map(|r| (r.root.clone(), r.files.len())).collect()
        };
        let first = out_rx.recv_timeout(WAIT).unwrap();
        assert_eq!(loaded(&first), [(here.clone(), 1)]);
        assert_eq!(first.here.checkout.as_ref(), Some(&here));
        let full = out_rx.recv_timeout(WAIT).unwrap();
        assert_eq!(loaded(&full), [(here.clone(), 1), (other.clone(), 1)]);
        drop(refresh_tx);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bounded_work_runs_every_item_and_never_more_than_the_limit_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const LIMIT: usize = 3;
        const ITEMS: usize = 20;
        let (now, most, done) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
        for_each_bounded((0..ITEMS).collect(), LIMIT, |_| {
            let n = now.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(n, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(5));
            now.fetch_sub(1, Ordering::SeqCst);
            done.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(done.into_inner(), ITEMS);
        assert!(most.into_inner() <= LIMIT);
    }

    /// Merge main into the worktree branch, so its merge base moves.
    fn sh_merge_into(wt: &Path) {
        crate::git::tests::sh(wt, &["merge", "-q", "--no-edit", "main"]);
    }
}
