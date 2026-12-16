//! Read-only git queries for one repo.
//!
//! Every call sets `GIT_OPTIONAL_LOCKS=0`, so a refresh never takes `index.lock`
//! while an agent commits in the same repo.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The hash of git's empty tree: the diff base for a repo with no commits yet.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// `git diff --no-index` exits with 1 when the files differ, which is the normal case here.
const NO_INDEX_DIFFERS: i32 = 1;
/// Larger untracked files are not read to count their lines.
const MAX_COUNT_BYTES: u64 = 4 * 1024 * 1024;
/// Context for the full-file view: large enough to show every line of any source file.
const FULL_CONTEXT: &str = "-U1000000";
const DEFAULT_CONTEXT: &str = "-U3";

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

/// Run git in `dir`. Exit code 0 and the codes in `extra_ok` count as success.
fn git(dir: &Path, args: &[&str], extra_ok: &[i32]) -> Result<Vec<u8>, String> {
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

pub fn branch(root: &Path) -> String {
    git_line(root, &["symbolic-ref", "--short", "-q", "HEAD"])
        .or_else(|| {
            git_line(root, &["rev-parse", "--short", "HEAD"]).map(|s| format!("detached@{s}"))
        })
        .unwrap_or_else(|| "(no commits)".into())
}

fn diff_base(root: &Path) -> &'static str {
    if git(root, &["rev-parse", "--verify", "-q", "HEAD"], &[]).is_ok() {
        "HEAD"
    } else {
        EMPTY_TREE
    }
}

/// Every uncommitted change (staged, unstaged and untracked), with line counts against HEAD.
pub fn changes(root: &Path) -> Result<Vec<FileChange>, String> {
    let status = git(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        &[],
    )?;
    let mut files = parse_status(&status);
    let numstat = git(
        root,
        &[
            "diff",
            diff_base(root),
            "--numstat",
            "-z",
            "-M",
            "--no-ext-diff",
        ],
        &[],
    )?;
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

/// Unified diff of one file against HEAD. `full` shows every line of the file, not only hunks.
pub fn diff(root: &Path, file: &FileChange, full: bool) -> Result<String, String> {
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
            diff_base(root),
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
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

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
        let raw = b"3\t1\tsrc/a.rs\0-\t-\timg.png\0010\t2\t\0old.rs\0new.rs\0";
        let counts = parse_numstat(raw);
        assert_eq!(counts["src/a.rs"], (Some(3), Some(1)));
        assert_eq!(counts["img.png"], (None, None));
        assert_eq!(counts["new.rs"], (Some(10), Some(2)));
        assert!(!counts.contains_key("old.rs"));
    }

    fn sh(dir: &Path, args: &[&str]) {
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

    fn temp_repo() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("moater-test-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        sh(&dir, &["init", "-q"]);
        dir
    }

    #[test]
    fn changes_and_diff_on_a_real_repo() {
        let dir = temp_repo();
        // No commits yet: the base is the empty tree.
        fs::write(dir.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        sh(&dir, &["add", "a.txt"]);
        let files = changes(&dir).unwrap();
        assert_eq!((files[0].added, files[0].removed), (Some(3), Some(0)));
        // An unborn branch still has a name.
        assert!(!branch(&dir).is_empty());

        sh(&dir, &["commit", "-q", "-m", "init"]);
        fs::write(dir.join("a.txt"), "one\nTWO\nthree\n").unwrap();
        fs::write(dir.join("new.md"), "x\ny").unwrap();
        let files = changes(&dir).unwrap();
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "new.md"]);
        assert_eq!((files[0].added, files[0].removed), (Some(1), Some(1)));
        assert_eq!((files[1].added, files[1].removed), (Some(2), Some(0)));

        let modified = diff(&dir, &files[0], false).unwrap();
        assert!(modified.contains("-two\n+TWO"), "{modified}");
        let untracked = diff(&dir, &files[1], false).unwrap();
        assert!(untracked.contains("+x\n+y"), "{untracked}");
        let full = diff(&dir, &files[0], true).unwrap();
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
