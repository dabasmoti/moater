//! The side panel state of one repo, kept on disk so a closed and reopened pane comes back
//! as it was: the open file tabs and their scroll, the shown tab, open folders and the
//! tree cursor.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::tabs::OpenTab;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub tabs: Vec<OpenTab>,
    /// The shown file; `None` is the Diff tab.
    pub shown: Option<PathBuf>,
    /// Open folders, relative to the root, parents before children.
    pub open_dirs: Vec<PathBuf>,
    /// Tree row under the cursor, relative to the root.
    pub sel: Option<PathBuf>,
    pub top: usize,
}

/// moater's state folder: `$XDG_STATE_HOME/moater`, else `~/.local/state/moater`.
/// herdr/pane.sh writes its requests there too: keep both in step.
pub fn state_dir() -> Option<PathBuf> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let base = env("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(".local/state")))?;
    Some(base.join("moater"))
}

/// The state file of `root` in `dir`: one per repo.
pub fn file_for(dir: &Path, root: &Path) -> PathBuf {
    let name = root.to_string_lossy().replace('/', "%");
    dir.join(format!("session-{name}.json"))
}

/// The file through which herdr/pane.sh asks the running moater pane `pane_id` to show the
/// tree with the search box: a fixed folder, because macOS hides one process's environment
/// from another.
pub fn search_request_file(dir: &Path, pane_id: &str) -> PathBuf {
    dir.join(format!("search-{}", pane_id.replace(':', "_")))
}

/// True when a search request was waiting; it is removed, so it is taken once.
pub fn take_request(file: &Path) -> bool {
    std::fs::remove_file(file).is_ok()
}

pub fn to_json(s: &Session) -> String {
    let tabs: Vec<Value> = s
        .tabs
        .iter()
        .map(|t| json!({"path": t.path, "scroll": t.scroll, "hscroll": t.hscroll}))
        .collect();
    json!({
        "tabs": tabs,
        "shown": s.shown,
        "open_dirs": s.open_dirs,
        "sel": s.sel,
        "top": s.top,
    })
    .to_string()
}

/// The session in `text`; `None` when it is not a session. Unknown fields are ignored.
pub fn from_json(text: &str) -> Option<Session> {
    let v: Value = serde_json::from_str(text).ok()?;
    let path = |v: &Value| v.as_str().map(PathBuf::from);
    let num = |v: &Value| v.as_u64().map_or(0, |n| n as usize);
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    Some(Session {
        tabs: v["tabs"]
            .as_array()?
            .iter()
            .filter_map(|t| {
                Some(OpenTab {
                    path: path(&t["path"])?,
                    scroll: num(&t["scroll"]),
                    hscroll: num(&t["hscroll"]),
                })
            })
            .collect(),
        shown: path(&v["shown"]),
        open_dirs: list("open_dirs").iter().filter_map(path).collect(),
        sel: path(&v["sel"]),
        top: num(&v["top"]),
    })
}

pub fn load(dir: &Path, root: &Path) -> Option<Session> {
    from_json(&std::fs::read_to_string(file_for(dir, root)).ok()?)
}

/// Write `text` as the state of `root`, whole or not at all.
pub fn save(dir: &Path, root: &Path, text: &str) {
    let file = file_for(dir, root);
    let tmp = file.with_extension("tmp");
    // A failed save only loses the restore; the pane works on.
    let _ = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&tmp, text))
        .and_then(|()| std::fs::rename(&tmp, &file));
}

/// The state saved last, so the pane writes its state file only on a change. It is keyed
/// on the root as well as the text: after a switch to another checkout whose state text is
/// the same as the last one saved, that checkout's own file must still be written, or the
/// older tabs in it come back on the next load.
#[derive(Debug, Default)]
pub struct LastSaved(Option<(PathBuf, String)>);

impl LastSaved {
    /// True when `text` for `root` is not the state saved last; it is then taken as saved.
    pub fn needs_save(&mut self, root: &Path, text: &str) -> bool {
        if self.0.as_ref().is_some_and(|(r, t)| r == root && t == text) {
            return false;
        }
        self.0 = Some((root.to_path_buf(), text.to_string()));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Session {
        Session {
            tabs: vec![OpenTab {
                path: PathBuf::from("/r/a.rs"),
                scroll: 40,
                hscroll: 8,
            }],
            shown: Some(PathBuf::from("/r/b.rs")),
            open_dirs: vec![PathBuf::from("src"), PathBuf::from("src/ui")],
            sel: Some(PathBuf::from("src/ui/x.rs")),
            top: 12,
        }
    }

    #[test]
    fn a_new_checkout_is_saved_even_when_its_state_text_is_the_last_one_saved() {
        let mut last = LastSaved::default();
        let text = to_json(&sample());
        assert!(last.needs_save(Path::new("/r"), &text));
        assert!(!last.needs_save(Path::new("/r"), &text), "nothing changed");
        // Another checkout with the same state: its own file must be written, or the tabs
        // closed there come back from its older file.
        assert!(last.needs_save(Path::new("/r/.claude/worktrees/w"), &text));
        assert!(!last.needs_save(Path::new("/r/.claude/worktrees/w"), &text));
        assert!(last.needs_save(Path::new("/r/.claude/worktrees/w"), "{}"));
    }

    #[test]
    fn json_round_trip_and_bad_input() {
        let s = sample();
        assert_eq!(from_json(&to_json(&s)), Some(s));
        assert_eq!(from_json("not json"), None);
        assert_eq!(from_json("{}"), None);
        assert_eq!(from_json(r#"{"tabs": []}"#), Some(Session::default()));
        // A file of the older Explorer, which also saved a mode, still loads.
        assert_eq!(
            from_json(r#"{"explorer": true, "tabs": [], "top": 3}"#).map(|s| s.top),
            Some(3)
        );
    }

    #[test]
    fn save_then_load_per_root_and_a_request_is_taken_once() {
        let dir =
            std::env::temp_dir().join(format!("moater-session-save-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = Path::new("/r");
        assert_eq!(load(&dir, root), None);
        save(&dir, root, &to_json(&sample()));
        assert_eq!(load(&dir, root), Some(sample()));
        assert_eq!(load(&dir, Path::new("/other")), None);

        let req = search_request_file(&dir, "w1:p2");
        assert!(!take_request(&req));
        std::fs::write(&req, "").unwrap();
        assert!(take_request(&req));
        assert!(!take_request(&req));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
