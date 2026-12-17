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
    /// Set when herdr could not be read; the snapshot then holds the current directory's repo.
    pub error: Option<String>,
}

/// A request to the worker: refresh now, and when `Some`, the repo the UI selected, whose
/// files are read even when no pane works in it.
pub type Refresh = Option<PathBuf>;

/// Refresh every `every`, or at once when a message arrives on `refresh`.
/// The thread ends when the UI drops either channel.
pub fn spawn(herdr: Herdr, every: Duration, refresh: Receiver<Refresh>, out: Sender<Snapshot>) {
    thread::spawn(move || {
        let mut selected: Option<PathBuf> = None;
        let mut sessions = claude::Sessions::default();
        let mut cache = GitCache::default();
        loop {
            if out.send(collect(&herdr, selected.as_deref(), &mut sessions, &mut cache)).is_err() {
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

fn collect(
    herdr: &Herdr,
    selected: Option<&Path>,
    sessions: &mut claude::Sessions,
    cache: &mut GitCache,
) -> Snapshot {
    let (panes, error) = match herdr.panes() {
        Ok(p) => (p, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let mut repos: BTreeMap<PathBuf, Repo> = BTreeMap::new();
    // Every folder a pane is in: its process folder and, for Claude, its session's folder.
    let mut pane_dirs: Vec<PathBuf> = Vec::new();
    let mut roots: HashMap<String, Option<PathBuf>> = HashMap::new();
    let config_dirs = claude::config_dirs();
    // Our own pane runs from the plugin folder, which is not a repo the user works in.
    for pane in panes
        .iter()
        .filter(|p| herdr.self_pane.as_ref() != Some(&p.id))
    {
        // A Claude agent can work in a worktree while its process stays in the main checkout.
        let dir = pane
            .session
            .as_deref()
            .and_then(|s| sessions.session_dir(&config_dirs, &pane.dir, s))
            .map_or_else(|| pane.dir.clone(), |d| d.display().to_string());
        pane_dirs.push(PathBuf::from(&pane.dir));
        pane_dirs.push(PathBuf::from(&dir));
        let root = pane_root(&[Path::new(&dir), Path::new(&pane.dir)], |d| {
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
            repo.agents.push(pane.clone());
        }
    }
    let shown: Vec<&str> = panes.iter().filter_map(|p| p.session.as_deref()).collect();
    sessions.retain(&shown);
    // The repo moater runs in is always listed, even when no other pane works in it.
    let root_here = std::env::current_dir().ok().and_then(|d| git::repo_root(&d));
    if let Some(root) = &root_here {
        repos.entry(root.clone()).or_insert_with(|| new_repo(root.clone()));
    }
    // Repos a pane works in (and the one here) are read every refresh; worktrees added below
    // only when selected.
    let mut active: Vec<PathBuf> = repos.keys().cloned().collect();
    active.extend(selected.map(Path::to_path_buf));
    add_worktrees(&mut repos, cache);
    cache.retain(|p| repos.contains_key(p) || root_here.as_deref() == Some(p));
    count_panes(&mut repos, &pane_dirs);
    let cache = &*cache;
    thread::scope(|s| {
        for repo in repos.values_mut().filter(|r| active.contains(&r.root)) {
            s.spawn(move || load(repo, cache));
        }
    });
    // Read our location from the live pane list: the env values go stale when the pane moves.
    let me = panes.iter().find(|p| herdr.self_pane.as_ref() == Some(&p.id));
    let here = Location {
        root: root_here.as_deref().map(|r| cache.main_root(r)),
        checkout: root_here,
        tab: me.map(|p| p.tab.clone()).or_else(|| herdr.tab.clone()),
        workspace: me.map(|p| p.workspace.clone()).or_else(|| herdr.workspace.clone()),
    };
    let mut repos: Vec<Repo> = repos.into_values().collect();
    repos.sort_by_key(row_order);
    Snapshot {
        repos,
        here,
        error,
    }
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
/// the tab and workspace scopes show them with it.
fn add_worktrees(repos: &mut BTreeMap<PathBuf, Repo>, cache: &GitCache) {
    let mut mains: BTreeMap<PathBuf, (Vec<String>, Vec<String>)> = BTreeMap::new();
    for repo in repos.values_mut() {
        repo.main_root = cache.main_root(&repo.root);
        let (tabs, workspaces) = mains.entry(repo.main_root.clone()).or_default();
        tabs.extend(repo.tabs.iter().cloned());
        workspaces.extend(repo.workspaces.iter().cloned());
    }
    for (main, (tabs, workspaces)) in mains {
        for wt in git::worktrees(&main) {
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
mod tests {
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

    /// Merge main into the worktree branch, so its merge base moves.
    fn sh_merge_into(wt: &Path) {
        crate::git::tests::sh(wt, &["merge", "-q", "--no-edit", "main"]);
    }
}
