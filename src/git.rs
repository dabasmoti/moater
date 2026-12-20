//! Read-only git queries for one repo.
//!
//! Every call sets `GIT_OPTIONAL_LOCKS=0`, so a refresh never takes `index.lock`
//! while an agent commits in the same repo.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The hash of git's empty tree: the diff base for a repo with no commits yet.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// `git diff --no-index` exits with 1 when the files differ, which is the normal case here.
const NO_INDEX_DIFFERS: i32 = 1;
/// Larger untracked files are not read to count their lines.
const MAX_COUNT_BYTES: u64 = 4 * 1024 * 1024;
/// Context for the full-file view: large enough to show every line of any source file.
const FULL_CONTEXT: &str = "-U1000000";
const DEFAULT_CONTEXT: &str = "-U3";
/// Branches a worktree is compared with, first match wins, when `origin/HEAD` is not set.
const BASE_BRANCHES: [&str; 4] = ["origin/main", "origin/master", "main", "master"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    /// Porcelain v1 `XY` status, e.g. ` M`, `A `, `??`.
    pub status: String,
    pub path: String,
    /// Source path of a rename or copy.
    pub orig_path: Option<String>,
    /// Line counts against HEAD; `None` for binary or unreadable files.
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

impl FileChange {
    pub fn is_untracked(&self) -> bool {
        self.status == "??"
    }

    /// One status letter for display: the index letter if set, else the worktree letter.
    pub fn letter(&self) -> char {
        if self.is_untracked() {
            return '?';
        }
        self.status.chars().find(|c| *c != ' ').unwrap_or(' ')
    }
}

#[cfg(test)]
thread_local! {
    /// git processes this thread started: tests count the work of a refresh with it.
    pub static RUNS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The git processes this thread started: tests count the work of a refresh; 0 outside them.
fn runs_here() -> usize {
    #[cfg(test)]
    return RUNS.with(std::cell::Cell::get);
    #[cfg(not(test))]
    0
}

/// Count `n` git processes another thread started for this one, as if they ran here.
fn add_runs(n: usize) {
    #[cfg(test)]
    RUNS.with(|r| r.set(r.get() + n));
    let _ = n;
}

/// Run git in `dir`. Exit code 0 and the codes in `extra_ok` count as success.
fn git(dir: &Path, args: &[&str], extra_ok: &[i32]) -> Result<Vec<u8>, String> {
    #[cfg(test)]
    RUNS.with(|r| r.set(r.get() + 1));
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.quotepath=off", "-c", "color.ui=false"])
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let code = out.status.code().unwrap_or(-1);
    if code == 0 || extra_ok.contains(&code) {
        Ok(out.stdout)
    } else {
        Err(format!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn git_line(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git(dir, args, &[]).ok()?;
    let s = String::from_utf8_lossy(&out).trim().to_string();
    (!s.is_empty()).then_some(s)
}

pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    git_line(dir, &["rev-parse", "--show-toplevel"]).map(PathBuf::from)
}

/// What `branch()` and `worktrees()` put before the short commit id of a detached HEAD.
pub const DETACHED: &str = "detached@";

pub fn branch(root: &Path) -> String {
    git_line(root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .or_else(|| {
            git_line(root, &["rev-parse", "--short", "HEAD"]).map(|s| format!("{DETACHED}{s}"))
        })
        .unwrap_or_else(|| "(no commits)".into())
}

/// The main checkout of the repo at `root`: `root` itself, or for a linked worktree the
/// checkout that owns it. For the worktrees of a bare repo (`repo.git`) it is the bare repo,
/// so all of them have the same main.
pub fn main_root(root: &Path) -> PathBuf {
    let Some(common) = git_line(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).map(PathBuf::from)
    else {
        return root.to_path_buf();
    };
    if common.file_name().is_some_and(|n| n == ".git") {
        return common.parent().map_or_else(|| root.to_path_buf(), Path::to_path_buf);
    }
    if is_bare(&common) { common } else { root.to_path_buf() }
}

/// Whether `dir` is a bare repo: one with no working tree.
pub fn is_bare(dir: &Path) -> bool {
    git_line(dir, &["rev-parse", "--is-bare-repository"]).as_deref() == Some("true")
}

/// The git dir all checkouts of the repo at `dir` share (`.git` of the main checkout).
pub fn common_dir(dir: &Path) -> Option<PathBuf> {
    git_line(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).map(PathBuf::from)
}

/// Seconds a fetch before a new worktree may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// How often a running fetch is checked.
const FETCH_POLL: Duration = Duration::from_millis(50);
/// Seconds ssh may take to connect.
const SSH_CONNECT_TIMEOUT_SECS: u32 = 10;

/// The ssh command for a fetch moater runs: the user's own (`GIT_SSH_COMMAND` or
/// `core.sshCommand`, else `ssh`) in batch mode. ssh reads a passphrase or a host-key
/// question from the terminal, which is moater's screen, and nobody would answer it.
pub fn ssh_command(user: Option<&str>) -> String {
    let base = user.map(str::trim).filter(|c| !c.is_empty()).unwrap_or("ssh");
    format!("{base} -o BatchMode=yes -o ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}")
}

/// `git fetch --quiet <args>` in `dir`, with no prompt and at most `FETCH_TIMEOUT`.
pub fn fetch(dir: &Path, args: &[&str]) -> Result<(), String> {
    let user = std::env::var("GIT_SSH_COMMAND").ok().or_else(|| git_line(dir, &["config", "core.sshCommand"]));
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(["fetch", "--quiet"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_SSH_COMMAND", ssh_command(user.as_deref()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run_with_timeout(cmd, FETCH_TIMEOUT)
}

/// Run `cmd` and kill it when it takes longer than `limit`.
pub fn run_with_timeout(mut cmd: Command, limit: Duration) -> Result<(), String> {
    let mut child = cmd.spawn().map_err(|e| format!("cannot run git: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) if status.success() => return Ok(()),
            Some(status) => return Err(format!("git fetch failed ({status})")),
            None if start.elapsed() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git fetch timed out after {}s", limit.as_secs()));
            }
            None => std::thread::sleep(FETCH_POLL),
        }
    }
}

/// One checkout of a repo, from `git worktree list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub path: PathBuf,
    /// The branch name, or `detached@<short sha>` like `branch()`.
    pub branch: String,
    /// Its folder no longer exists (git calls it prunable): it can be listed, not shown.
    pub gone: bool,
}

/// Every checkout of the repo at `root`, the main one first. One whose folder no longer
/// exists is marked `gone`; git calls it prunable only once its admin files say so, so the
/// folder is checked too.
pub fn worktrees(root: &Path) -> Vec<Worktree> {
    let Ok(raw) = git(root, &["worktree", "list", "--porcelain", "-z"], &[]) else {
        return Vec::new();
    };
    let mut list = parse_worktrees(&raw);
    for w in &mut list {
        w.gone |= !w.path.is_dir();
    }
    list
}

/// Length of a short commit id, as `git rev-parse --short` gives it by default.
const SHORT_SHA: usize = 10;

/// Parse `git worktree list --porcelain -z`, the main checkout first. Prunable entries
/// (their folder is gone) are marked `gone`; bare repos are left out.
pub fn parse_worktrees(raw: &[u8]) -> Vec<Worktree> {
    let text = String::from_utf8_lossy(raw);
    let mut out = Vec::new();
    // Records are fields separated by NUL, records by an empty field.
    for record in text.split("\0\0") {
        let (mut path, mut branch, mut head) = (None, None, String::new());
        let (mut skip, mut gone) = (false, false);
        for field in record.split('\0') {
            if let Some(p) = field.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(b) = field.strip_prefix("branch ") {
                branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
            } else if let Some(h) = field.strip_prefix("HEAD ") {
                head = h.chars().take(SHORT_SHA).collect();
            }
            gone |= field.starts_with("prunable");
            skip |= field == "bare";
        }
        if let Some(path) = path.filter(|_| !skip) {
            let branch = branch.unwrap_or_else(|| format!("{DETACHED}{head}"));
            out.push(Worktree { path, branch, gone });
        }
    }
    out
}

/// The commit a worktree branch left its main branch at, and the main branch's name: the
/// merge base of HEAD with `origin/HEAD`, else the first of `BASE_BRANCHES` that exists.
pub fn branch_base(root: &Path) -> Option<(String, String)> {
    let name = main_branch(root)?;
    Some((merge_base(root, &name)?, name))
}

/// The merge base of HEAD with the branch `main`.
pub fn merge_base(root: &Path, main: &str) -> Option<String> {
    git_line(root, &["merge-base", "HEAD", main])
}

/// The commits of HEAD and of the branch `main`, from one process. A merge base stays the
/// same while both do, so this is all a refresh asks when neither moved.
pub fn heads(root: &Path, main: &str) -> Option<String> {
    git_line(root, &["rev-parse", "HEAD", &format!("{main}^{{commit}}")])
}

/// The branch new work starts from: `origin/HEAD`, else the first of `BASE_BRANCHES` that
/// exists.
pub fn main_branch(root: &Path) -> Option<String> {
    let head = git_line(root, &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"]);
    head.into_iter().chain(BASE_BRANCHES.iter().map(|b| b.to_string())).find(|b| {
        git(root, &["rev-parse", "--verify", "-q", &format!("{b}^{{commit}}")], &[]).is_ok()
    })
}

/// Run a git command that changes the repo (worktree add or remove), from the user's key.
pub fn run(dir: &Path, args: &[&str]) -> Result<(), String> {
    git(dir, args, &[]).map(drop)
}

fn diff_base(root: &Path) -> &'static str {
    if git(root, &["rev-parse", "--verify", "-q", "HEAD"], &[]).is_ok() {
        "HEAD"
    } else {
        EMPTY_TREE
    }
}

/// Every change against `base` (a commit), or with no base every uncommitted change
/// (staged, unstaged and untracked) against HEAD. With a base the list holds the files the
/// commits since `base` changed plus the uncommitted and untracked ones.
pub fn changes(root: &Path, base: Option<&str>) -> Result<Vec<FileChange>, String> {
    // `git status` takes the longest in a large repo and the diffs do not need it: it runs
    // beside them, so the panel's first diff comes sooner.
    let (status, tracked, numstat) = std::thread::scope(|s| {
        let status = s.spawn(|| {
            let out = git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"], &[]);
            (out, runs_here())
        });
        let tracked = base.map(|base| git(root, &["diff", base, "--name-status", "-z", "-M", "--no-ext-diff"], &[]));
        let numstat = git(
            root,
            &["diff", base.unwrap_or_else(|| diff_base(root)), "--numstat", "-z", "-M", "--no-ext-diff"],
            &[],
        );
        let (status, runs) = status.join().unwrap_or_else(|_| (Err("git status: its thread failed".into()), 0));
        add_runs(runs);
        (status, tracked, numstat)
    });
    let mut files = parse_status(&status?);
    if let Some(tracked) = tracked {
        files.retain(FileChange::is_untracked);
        files.extend(parse_name_status(&tracked?));
    }
    let numstat = numstat?;
    let counts = parse_numstat(&numstat);
    for f in &mut files {
        let (added, removed) = if f.is_untracked() {
            let n = count_lines(&root.join(&f.path));
            (n, n.map(|_| 0))
        } else {
            counts.get(&f.path).copied().unwrap_or((None, None))
        };
        f.added = added;
        f.removed = removed;
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Unified diff of one file against `base`, or HEAD with no base. `full` shows every line of
/// the file, not only hunks.
pub fn diff(root: &Path, file: &FileChange, full: bool, base: Option<&str>) -> Result<String, String> {
    let context = if full { FULL_CONTEXT } else { DEFAULT_CONTEXT };
    let out = if file.is_untracked() {
        git(
            root,
            &[
                "diff",
                "--no-index",
                "--no-ext-diff",
                context,
                "--",
                "/dev/null",
                &file.path,
            ],
            &[NO_INDEX_DIFFERS],
        )?
    } else {
        let mut args = vec![
            "diff",
            base.unwrap_or_else(|| diff_base(root)),
            "--no-ext-diff",
            "-M",
            context,
            "--",
        ];
        if let Some(orig) = &file.orig_path {
            args.push(orig);
        }
        args.push(&file.path);
        git(root, &args, &[])?
    };
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Parse `git status --porcelain=v1 -z`.
pub fn parse_status(raw: &[u8]) -> Vec<FileChange> {
    let mut out = Vec::new();
    let mut records = raw.split(|b| *b == 0).filter(|r| !r.is_empty());
    while let Some(rec) = records.next() {
        if rec.len() < 4 {
            continue;
        }
        let status = String::from_utf8_lossy(&rec[..2]).into_owned();
        let path = String::from_utf8_lossy(&rec[3..]).into_owned();
        // A rename or copy is followed by its source path as a separate record.
        let orig_path = status
            .contains(['R', 'C'])
            .then(|| {
                records
                    .next()
                    .map(|o| String::from_utf8_lossy(o).into_owned())
            })
            .flatten();
        // A nested repository is listed as `dir/`; it has no diff in this repo.
        if path.ends_with('/') {
            continue;
        }
        out.push(FileChange {
            status,
            path,
            orig_path,
            added: None,
            removed: None,
        });
    }
    out
}

/// Parse `git diff --name-status -z -M`: a status letter (with a score for a rename or copy)
/// and the path, or the old and the new path for a rename or copy.
pub fn parse_name_status(raw: &[u8]) -> Vec<FileChange> {
    let mut out = Vec::new();
    let mut tokens = raw.split(|b| *b == 0).filter(|t| !t.is_empty());
    while let Some(code) = tokens.next() {
        let Some(&letter) = code.first() else { continue };
        let Some(first) = tokens.next() else { break };
        let first = String::from_utf8_lossy(first).into_owned();
        let (path, orig_path) = if matches!(letter, b'R' | b'C') {
            match tokens.next() {
                Some(new) => (String::from_utf8_lossy(new).into_owned(), Some(first)),
                None => break,
            }
        } else {
            (first, None)
        };
        out.push(FileChange {
            // Shown like a staged change: the letter in the index column.
            status: format!("{} ", letter as char),
            path,
            orig_path,
            added: None,
            removed: None,
        });
    }
    out
}

/// Parse `git diff --numstat -z` into (added, removed) per new path. Binary files give `None`.
pub fn parse_numstat(raw: &[u8]) -> HashMap<String, (Option<u32>, Option<u32>)> {
    let mut out = HashMap::new();
    let mut tokens = raw.split(|b| *b == 0);
    while let Some(tok) = tokens.next() {
        let tok = String::from_utf8_lossy(tok);
        let mut parts = tok.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let path = if path.is_empty() {
            // A rename: the old and the new path follow as their own records.
            let _old = tokens.next();
            match tokens.next() {
                Some(new) => String::from_utf8_lossy(new).into_owned(),
                None => continue,
            }
        } else {
            path.to_string()
        };
        out.insert(path, (added.parse().ok(), removed.parse().ok()));
    }
    out
}

fn count_lines(path: &Path) -> Option<u32> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_COUNT_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.contains(&0) {
        return None;
    }
    let newlines = bytes.iter().filter(|b| **b == b'\n').count();
    let partial_last = usize::from(bytes.last().is_some_and(|b| *b != b'\n'));
    u32::try_from(newlines + partial_last).ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn status_parses_rename_untracked_and_nested_repo() {
        let raw = b" M src/a.rs\0R  new.rs\0old.rs\0?? notes.md\0?? nested/\0 D gone.txt\0";
        let files = parse_status(raw);
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["src/a.rs", "new.rs", "notes.md", "gone.txt"]);
        assert_eq!(files[1].orig_path.as_deref(), Some("old.rs"));
        assert_eq!(files[2].letter(), '?');
        assert_eq!(files[3].letter(), 'D');
    }

    #[test]
    fn numstat_parses_binary_and_rename() {
        let raw = b"3\t1\tsrc/a.rs\0-\t-\timg.png\x0010\t2\t\0old.rs\0new.rs\0";
        let counts = parse_numstat(raw);
        assert_eq!(counts["src/a.rs"], (Some(3), Some(1)));
        assert_eq!(counts["img.png"], (None, None));
        assert_eq!(counts["new.rs"], (Some(10), Some(2)));
        assert!(!counts.contains_key("old.rs"));
    }

    #[test]
    fn name_status_and_worktree_list_parse() {
        let files = parse_name_status(b"M\0src/a.rs\0R087\0old.rs\0new.rs\0D\0gone.txt\0");
        let got: Vec<_> = files.iter().map(|f| (f.letter(), f.path.as_str(), f.orig_path.as_deref())).collect();
        assert_eq!(got, [('M', "src/a.rs", None), ('R', "new.rs", Some("old.rs")), ('D', "gone.txt", None)]);
        let raw = b"worktree /r\0HEAD abc\0branch refs/heads/main\0\0worktree /r/.claude/worktrees/w\0HEAD def\0branch refs/heads/w\0\0worktree /gone\0HEAD 123\0detached\0prunable gitdir file points to non-existent location\0\0";
        let wt = |p: &str, b: &str| Worktree { path: PathBuf::from(p), branch: b.into(), gone: false };
        let gone = Worktree { path: PathBuf::from("/gone"), branch: "detached@123".into(), gone: true };
        assert_eq!(parse_worktrees(raw), [wt("/r", "main"), wt("/r/.claude/worktrees/w", "w"), gone]);
        let detached = b"worktree /d\0HEAD 0123456789abcdef\0detached\0\0";
        assert_eq!(parse_worktrees(detached), [wt("/d", "detached@0123456789")]);
        let bare = b"worktree /b.git\0bare\0\0";
        assert_eq!(parse_worktrees(bare), []);
    }

    #[test]
    fn a_worktree_whose_folder_was_deleted_is_listed_as_gone() {
        let repo = temp_repo("worktree-folder-gone");
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let old = repo.join(".claude/worktrees/old");
        sh(&repo, &["worktree", "add", "-q", "-b", "old", old.to_str().unwrap()]);
        fs::remove_dir_all(&old).unwrap();
        let listed: Vec<_> = worktrees(&repo).into_iter().map(|w| (w.branch, w.gone)).collect();
        assert_eq!(listed, [("main".to_string(), false), ("old".to_string(), true)]);
        fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn a_worktree_shows_its_commits_and_edits_against_main() {
        let repo = temp_repo("worktree-against-main");
        fs::write(repo.join("a.txt"), "one\n").unwrap();
        fs::write(repo.join("b.txt"), "keep\n").unwrap();
        sh(&repo, &["add", "."]);
        sh(&repo, &["commit", "-q", "-m", "init"]);
        let wt = repo.join(".claude/worktrees/w");
        sh(&repo, &["worktree", "add", "-q", "-b", "w", wt.to_str().unwrap()]);
        fs::write(wt.join("a.txt"), "one\ntwo\n").unwrap();
        sh(&wt, &["commit", "-q", "-am", "work"]);
        fs::write(wt.join("b.txt"), "kept\n").unwrap();
        fs::write(wt.join("new.txt"), "x\n").unwrap();

        let real = |p: &Path| fs::canonicalize(p).unwrap();
        assert_eq!(real(&main_root(&wt)), real(&repo));
        assert_eq!(real(&main_root(&repo)), real(&repo));
        let listed: Vec<_> = worktrees(&repo).iter().map(|w| (real(&w.path), w.branch.clone())).collect();
        assert_eq!(listed, [(real(&repo), "main".into()), (real(&wt), "w".into())]);
        let (base, name) = branch_base(&wt).unwrap();
        assert_eq!(name, "main");
        let files = changes(&wt, Some(&base)).unwrap();
        let got: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.letter(), f.added)).collect();
        // The committed a.txt shows too, not only the uncommitted b.txt and new.txt.
        assert_eq!(got, [("a.txt", 'M', Some(1)), ("b.txt", 'M', Some(1)), ("new.txt", '?', Some(1))]);
        let d = diff(&wt, &files[0], false, Some(&base)).unwrap();
        assert!(d.contains("+two"), "{d}");
        // Without a base only the uncommitted changes show.
        assert_eq!(changes(&wt, None).unwrap().len(), 2);
        fs::remove_dir_all(&repo).unwrap();
    }

    pub(crate) fn sh(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    /// A new repo in a folder of its own for the test `name`. The name and the pid keep it
    /// apart from parallel tests and test runs; a clock is too coarse (macOS gives microseconds).
    pub(crate) fn temp_repo(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("moater-test-{name}-{}", std::process::id()));
        // A folder left by a crashed run with the same pid.
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        sh(&dir, &["init", "-q", "-b", "main"]);
        dir
    }

    /// Parallel tests each get their own repo: a shared folder made `git init` fail once.
    #[test]
    fn repos_made_at_the_same_moment_are_apart() {
        const THREADS: usize = 8;
        let start = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
        let made: Vec<_> = (0..THREADS)
            .map(|i| {
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    temp_repo(&format!("parallel-{i}"))
                })
            })
            .collect();
        let mut dirs: Vec<PathBuf> = made.into_iter().map(|t| t.join().unwrap()).collect();
        dirs.sort();
        dirs.dedup();
        assert_eq!(dirs.len(), THREADS);
        for d in dirs {
            fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn changes_and_diff_on_a_real_repo() {
        let dir = temp_repo("changes-and-diff");
        // No commits yet: the base is the empty tree.
        fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        sh(&dir, &["add", "a.txt"]);
        let files = changes(&dir, None).unwrap();
        assert_eq!((files[0].added, files[0].removed), (Some(3), Some(0)));
        // An unborn branch still has a name.
        assert!(!branch(&dir).is_empty());

        sh(&dir, &["commit", "-q", "-m", "init"]);
        fs::write(dir.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        fs::write(dir.join("new.md"), "x\ny").unwrap();
        let files = changes(&dir, None).unwrap();
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "new.md"]);
        assert_eq!((files[0].added, files[0].removed), (Some(1), Some(1)));
        assert_eq!((files[1].added, files[1].removed), (Some(2), Some(0)));

        let modified = diff(&dir, &files[0], false, None).unwrap();
        assert!(modified.contains("-two\n+TWO"), "{modified}");
        let untracked = diff(&dir, &files[1], false, None).unwrap();
        assert!(untracked.contains("+x\n+y"), "{untracked}");
        let full = diff(&dir, &files[0], true, None).unwrap();
        assert!(
            full.contains(" one\n") && full.contains(" three\n"),
            "{full}"
        );

        assert_eq!(
            repo_root(&dir).map(|p| p.canonicalize().unwrap()),
            Some(dir.canonicalize().unwrap())
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
