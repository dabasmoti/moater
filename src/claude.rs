//! Where a Claude Code agent works now. herdr reports the directory the `claude` process
//! started in, but Claude can move into a git worktree (for example
//! `<repo>/.claude/worktrees/<name>`) without changing its process directory. Claude writes
//! the current directory into every message of its session log,
//! `~/.claude/projects/<start dir with every non-alphanumeric char as ->/<session id>.jsonl`,
//! so the last message gives it. With several accounts, each keeps its logs in its own
//! config folder, so every account's folder is searched. Read-only.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::accounts;

/// Bytes first read from the end of a session log: enough for the last messages, small
/// enough to read on every refresh. Logs grow to many MiB.
const TAIL_BYTES: u64 = 256 * 1024;
/// A message larger than the tail (a pasted image) makes the read grow by this factor...
const TAIL_GROWTH: u64 = 4;
/// ...up to this size. A log is read again only when it changed (see `Sessions`).
const MAX_TAIL_BYTES: u64 = 64 * 1024 * 1024;

/// The folder name Claude Code gives the session logs of a start directory.
pub fn project_dir_name(dir: &str) -> String {
    dir.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// The config folders whose `projects` hold session logs: this process's own, then every
/// Claude account on the machine. It scans `$HOME`, so a refresh calls it once.
pub fn config_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Some(home) = accounts::home() {
        for a in accounts::discover(&home) {
            let d = a.data_dir(&home);
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
    }
    dirs
}

/// The id becomes a file name: refuse anything that could leave the folder.
fn is_session_id(session: &str) -> bool {
    !session.is_empty() && session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The session log of `session`, started in `start_dir`. Another start directory is tried
/// too, because a resumed session keeps the folder it was first logged in.
fn transcript(projects: &Path, start_dir: &str, session: &str) -> Option<PathBuf> {
    if !is_session_id(session) {
        return None;
    }
    let file = format!("{session}.jsonl");
    let first = projects.join(project_dir_name(start_dir)).join(&file);
    if first.is_file() {
        return Some(first);
    }
    std::fs::read_dir(projects)
        .ok()?
        .filter_map(Result::ok)
        .map(|d| d.path().join(&file))
        .find(|p| p.is_file())
}

/// The `cwd` of the last message in the session log at `path` that has one. The read
/// starts with the last `TAIL_BYTES` and grows while no full line with a `cwd` is in it.
#[cfg(test)]
pub fn last_cwd(path: &Path) -> Option<PathBuf> {
    last_cwd_since(path, 0)?.0
}

/// Like `last_cwd`, but reads only the bytes after offset `from`: the lines a log got since
/// it was last read. Gives the folder found (if any) and the bytes read.
fn last_cwd_since(path: &Path, from: u64) -> Option<(Option<PathBuf>, u64)> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let new = len.saturating_sub(from);
    let mut window = TAIL_BYTES.min(new);
    loop {
        f.seek(SeekFrom::Start(len - window)).ok()?;
        let mut tail = Vec::new();
        f.read_to_end(&mut tail).ok()?;
        // The first line can be cut by the seek; it then fails to parse and is skipped.
        let found = String::from_utf8_lossy(&tail).lines().rev().find_map(|line| {
            let msg: Value = serde_json::from_str(line).ok()?;
            msg.get("cwd")?.as_str().filter(|c| !c.is_empty()).map(PathBuf::from)
        });
        if found.is_some() || window >= new || window >= MAX_TAIL_BYTES {
            return Some((found, window));
        }
        window = (window * TAIL_GROWTH).min(MAX_TAIL_BYTES).min(new);
    }
}

/// The log of `session` in the data folders `dirs`. A session moved to another account
/// has a log in both; the one written last is the one Claude works in.
fn newest_log(dirs: &[PathBuf], start_dir: &str, session: &str) -> Option<PathBuf> {
    dirs.iter()
        .filter_map(|d| transcript(&d.join("projects"), start_dir, session))
        .max_by_key(|log| modified(log))
}

fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// What a session log gave when it was last read: its length and time then, and the folder.
struct Seen {
    len: u64,
    modified: Option<SystemTime>,
    dir: Option<PathBuf>,
}

/// Session lookups kept from one refresh to the next. Every Claude pane is looked up every
/// refresh, so the search of all project folders and the read of the log happen only when
/// something changed.
#[derive(Default)]
pub struct Sessions {
    /// The log found for each session id.
    logs: HashMap<String, PathBuf>,
    /// What each log gave when it was last read.
    cwds: HashMap<PathBuf, Seen>,
    /// Searches of every project folder, and log reads: the tests count them.
    scans: usize,
    reads: usize,
}

impl Sessions {
    /// The directory the Claude session `session` (started in `start_dir`) works in now,
    /// when it still exists. `dirs` comes from `config_dirs`.
    pub fn session_dir(&mut self, dirs: &[PathBuf], start_dir: &str, session: &str) -> Option<PathBuf> {
        if !is_session_id(session) {
            return None;
        }
        let log = self.log(dirs, start_dir, session)?;
        self.last_cwd(&log).filter(|d| d.is_dir())
    }

    /// Forget the sessions not in `shown`: a closed pane's log must not stay cached.
    pub fn retain(&mut self, shown: &[&str]) {
        self.logs.retain(|id, _| shown.contains(&id.as_str()));
        let logs: Vec<&PathBuf> = self.logs.values().collect();
        self.cwds.retain(|p, _| logs.contains(&p));
    }

    /// The newest log of `session`. Once found, the same project folder is checked in each
    /// account (one stat each): a move copies the log to that folder of the new account.
    /// Only when it is in none of them are all folders searched again.
    fn log(&mut self, dirs: &[PathBuf], start_dir: &str, session: &str) -> Option<PathBuf> {
        let folder = self.logs.get(session).and_then(|l| l.parent()?.file_name().map(PathBuf::from));
        let file = format!("{session}.jsonl");
        let cached = folder.and_then(|folder| {
            dirs.iter()
                .map(|d| d.join("projects").join(&folder).join(&file))
                .filter_map(|p| Some((std::fs::metadata(&p).ok().filter(|m| m.is_file())?.modified().ok(), p)))
                .max_by_key(|(t, _)| *t)
                .map(|(_, p)| p)
        });
        let log = match cached {
            Some(log) => log,
            None => {
                self.scans += 1;
                newest_log(dirs, start_dir, session)?
            }
        };
        self.logs.insert(session.to_string(), log.clone());
        Some(log)
    }

    /// The last folder in `log`. An unchanged log (same length and time) is not read; a
    /// grown one is read from where the last read ended, and keeps the old folder when its
    /// new lines name none.
    fn last_cwd(&mut self, log: &Path) -> Option<PathBuf> {
        let meta = std::fs::metadata(log).ok()?;
        let (len, modified) = (meta.len(), meta.modified().ok());
        let seen = self.cwds.get(log);
        if let Some(s) = seen
            && s.len == len
            && s.modified == modified
        {
            return s.dir.clone();
        }
        // A log only grows; one that did not grow was rewritten and is read from the start.
        let from = seen.filter(|s| s.len < len).map_or(0, |s| s.len);
        self.reads += 1;
        let (found, _) = last_cwd_since(log, from)?;
        let dir = found.or_else(|| seen.and_then(|s| s.dir.clone()));
        self.cwds.insert(log.to_path_buf(), Seen { len, modified, dir: dir.clone() });
        dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_in_two_accounts_reads_the_newest_log() {
        let dir = std::env::temp_dir().join(format!("moater-newest-{}", std::process::id()));
        let (old, new) = (dir.join("a"), dir.join("b"));
        for (d, cwd) in [(&old, "/old"), (&new, "/new")] {
            let p = d.join("projects").join(project_dir_name("/r"));
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("s-1.jsonl"), format!("{{\"cwd\":\"{cwd}\"}}\n")).unwrap();
        }
        let stale = std::fs::File::options().write(true).open(old.join("projects").join(project_dir_name("/r")).join("s-1.jsonl")).unwrap();
        stale.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60)).unwrap();
        // The stale copy comes first in the account order.
        let log = newest_log(&[old.clone(), new.clone()], "/r", "s-1").unwrap();
        assert!(log.starts_with(&new), "{}", log.display());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn project_dir_name_matches_claude_code() {
        assert_eq!(
            project_dir_name("/Users/me/proj/.claude/worktrees/feature"),
            "-Users-me-proj--claude-worktrees-feature"
        );
    }

    #[test]
    fn the_last_cwd_and_the_log_lookup() {
        let dir = std::env::temp_dir().join(format!("moater-claude-{}", std::process::id()));
        let projects = dir.join("projects");
        let other = projects.join("-elsewhere");
        std::fs::create_dir_all(&other).unwrap();
        let log = other.join("abc-1.jsonl");
        let lines = [
            r#"{"type":"user","cwd":"/r"}"#,
            r#"{"type":"assistant","cwd":"/r/.claude/worktrees/w"}"#,
            r#"{"type":"system","subtype":"away_summary"}"#,
            r#"{"type":"user","cwd":"/r/.claude/worktrees/w/sub"}"#,
            r#"{"type":"summary"}"#,
        ];
        std::fs::write(&log, lines.join("\n")).unwrap();
        // Not under the start directory's folder: found by the search of all folders.
        let found = transcript(&projects, "/r", "abc-1");
        assert_eq!(found.as_deref(), Some(log.as_path()));
        assert_eq!(last_cwd(&log), Some(PathBuf::from("/r/.claude/worktrees/w/sub")));
        assert_eq!(transcript(&projects, "/r", "../x"), None);
        assert_eq!(transcript(&projects, "/r", "missing"), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_last_line_larger_than_the_tail_still_gives_the_folder() {
        let dir = std::env::temp_dir().join(format!("moater-claude-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("s.jsonl");
        // A pasted screenshot makes one message line larger than the first read.
        let big = "x".repeat(usize::try_from(TAIL_BYTES).unwrap() * 3);
        let text = format!("{{\"cwd\":\"/r\"}}\n{{\"cwd\":\"/r/w\",\"image\":\"{big}\"}}\n");
        std::fs::write(&log, text).unwrap();
        assert_eq!(last_cwd(&log), Some(PathBuf::from("/r/w")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_refresh_reuses_the_found_log_and_reads_only_a_changed_log() {
        let dir = std::env::temp_dir().join(format!("moater-sessions-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (a, b) = (dir.join("a"), dir.join("b"));
        // The log is not in the start directory's folder: finding it takes a scan.
        let p = a.join("projects").join("-elsewhere");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::create_dir_all(b.join("projects")).unwrap();
        let wt = dir.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let log = p.join("s-1.jsonl");
        std::fs::write(&log, format!("{{\"cwd\":\"{}\"}}\n", wt.display())).unwrap();
        let dirs = [a.clone(), b.clone()];
        let mut sessions = Sessions::default();
        for _ in 0..3 {
            assert_eq!(sessions.session_dir(&dirs, "/r", "s-1"), Some(wt.clone()));
        }
        assert_eq!((sessions.scans, sessions.reads), (1, 1));
        // The log grows: only then is it read again.
        let mut f = std::fs::File::options().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut f, b"{\"type\":\"summary\"}\n").unwrap();
        assert_eq!(sessions.session_dir(&dirs, "/r", "s-1"), Some(wt.clone()));
        assert_eq!((sessions.scans, sessions.reads), (1, 2));
        // A move copies the log to the same folder of another account: found without a scan.
        let moved = dir.join("moved");
        std::fs::create_dir_all(&moved).unwrap();
        let q = b.join("projects").join("-elsewhere");
        std::fs::create_dir_all(&q).unwrap();
        std::fs::write(q.join("s-1.jsonl"), format!("{{\"cwd\":\"{}\"}}\n", moved.display())).unwrap();
        let old = std::fs::File::options().write(true).open(&log).unwrap();
        old.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60)).unwrap();
        assert_eq!(sessions.session_dir(&dirs, "/r", "s-1"), Some(moved));
        assert_eq!(sessions.scans, 1);
        // Sessions no longer shown leave the cache.
        sessions.retain(&[]);
        assert!(sessions.logs.is_empty() && sessions.cwds.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_grown_log_reads_only_its_new_lines() {
        let dir = std::env::temp_dir().join(format!("moater-claude-grow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("s.jsonl");
        // The old part has a line larger than the tail; the new part has no folder.
        let big = "x".repeat(usize::try_from(TAIL_BYTES).unwrap() * 3);
        std::fs::write(&log, format!("{{\"cwd\":\"/r\",\"i\":\"{big}\"}}\n")).unwrap();
        let old_len = std::fs::metadata(&log).unwrap().len();
        let mut f = std::fs::File::options().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut f, b"{\"type\":\"summary\"}\n").unwrap();
        let (dir_found, read) = last_cwd_since(&log, old_len).unwrap();
        assert_eq!(dir_found, None);
        assert!(read < TAIL_BYTES, "{read}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
