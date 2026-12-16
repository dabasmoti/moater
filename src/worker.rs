//! Background refresh: reads the herdr panes, groups them by git repo and reads each
//! repo's changes, so a slow `git status` never blocks the UI.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use crate::git::{self, FileChange};
use crate::herdr::{Herdr, Pane};

#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
    pub name: String,
    pub branch: String,
    /// herdr tabs and workspaces with a pane in this repo.
    pub tabs: Vec<String>,
    pub workspaces: Vec<String>,
    /// Agent panes working in this repo.
    pub agents: Vec<Pane>,
    pub files: Vec<FileChange>,
    pub error: Option<String>,
}

impl Repo {
    pub fn totals(&self) -> (u32, u32) {
        self.files.iter().fold((0, 0), |(a, r), f| {
            (a + f.added.unwrap_or(0), r + f.removed.unwrap_or(0))
        })
    }
}

/// Where moater runs: the repo of its working directory, and its pane's tab and
/// workspace (`None` outside herdr).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Location {
    pub root: Option<PathBuf>,
    pub tab: Option<String>,
    pub workspace: Option<String>,
}

pub struct Snapshot {
    pub repos: Vec<Repo>,
    pub here: Location,
    /// Set when herdr could not be read; the snapshot then holds the current directory's repo.
    pub error: Option<String>,
}

/// Refresh every `every`, or at once when a message arrives on `refresh`.
/// The thread ends when the UI drops either channel.
pub fn spawn(herdr: Herdr, every: Duration, refresh: Receiver<()>, out: Sender<Snapshot>) {
    thread::spawn(move || {
        loop {
            if out.send(collect(&herdr)).is_err() {
                return;
            }
            match refresh.recv_timeout(every) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => while refresh.try_recv().is_ok() {},
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
}

fn collect(herdr: &Herdr) -> Snapshot {
    let (panes, error) = match herdr.panes() {
        Ok(p) => (p, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let mut repos: BTreeMap<PathBuf, Repo> = BTreeMap::new();
    let mut roots: HashMap<String, Option<PathBuf>> = HashMap::new();
    // Our own pane runs from the plugin folder, which is not a repo the user works in.
    for pane in panes
        .iter()
        .filter(|p| herdr.self_pane.as_ref() != Some(&p.id))
    {
        let root = roots
            .entry(pane.dir.clone())
            .or_insert_with(|| git::repo_root(Path::new(&pane.dir)))
            .clone();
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
    // The repo moater runs in is always listed, even when no other pane works in it.
    let root_here = std::env::current_dir().ok().and_then(|d| git::repo_root(&d));
    if let Some(root) = &root_here {
        repos.entry(root.clone()).or_insert_with(|| new_repo(root.clone()));
    }
    for repo in repos.values_mut() {
        repo.branch = git::branch(&repo.root);
        match git::changes(&repo.root) {
            Ok(files) => repo.files = files,
            Err(e) => repo.error = Some(e),
        }
    }
    // Read our location from the live pane list: the env values go stale when the pane moves.
    let me = panes.iter().find(|p| herdr.self_pane.as_ref() == Some(&p.id));
    let here = Location {
        root: root_here,
        tab: me.map(|p| p.tab.clone()).or_else(|| herdr.tab.clone()),
        workspace: me.map(|p| p.workspace.clone()).or_else(|| herdr.workspace.clone()),
    };
    Snapshot {
        repos: repos.into_values().collect(),
        here,
        error,
    }
}

fn new_repo(root: PathBuf) -> Repo {
    let name = root.file_name().map_or_else(
        || root.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    Repo {
        root,
        name,
        branch: String::new(),
        tabs: Vec::new(),
        workspaces: Vec::new(),
        agents: Vec::new(),
        files: Vec::new(),
        error: None,
    }
}
