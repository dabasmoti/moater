//! The Explorer state of one repo, kept on disk so a closed and reopened pane comes back
//! as it was: the mode, open tabs and their scroll, the shown file, open folders and the
//! tree cursor.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::tabs::OpenTab;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    pub explorer: bool,
    pub tabs: Vec<OpenTab>,
    pub shown: Option<PathBuf>,
    /// Open folders, relative to the root, parents before children.
    pub open_dirs: Vec<PathBuf>,
    /// Tree row under the cursor, relative to the root.
    pub sel: Option<PathBuf>,
    pub top: usize,
}

/// The state file of `root`: one per repo, under the moater state folder.
pub fn file_for(root: &Path) -> Option<PathBuf> {
    let name = root.to_string_lossy().replace('/', "%");
    Some(crate::herdr::state_dir()?.join(format!("session-{name}.json")))
}

pub fn to_json(s: &Session) -> String {
    let tabs: Vec<Value> = s
        .tabs
        .iter()
        .map(|t| json!({"path": t.path, "scroll": t.scroll, "hscroll": t.hscroll}))
        .collect();
    json!({
        "explorer": s.explorer,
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
        explorer: v["explorer"].as_bool()?,
        tabs: list("tabs")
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

pub fn load(root: &Path) -> Option<Session> {
    from_json(&std::fs::read_to_string(file_for(root)?).ok()?)
}

/// Write `text` as the state of `root`, whole or not at all.
pub fn save(root: &Path, text: &str) {
    let Some(file) = file_for(root) else { return };
    let tmp = file.with_extension("tmp");
    // A failed save only loses the restore; the pane works on.
    let _ = file
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&tmp, text))
        .and_then(|()| std::fs::rename(&tmp, &file));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_and_bad_input() {
        let s = Session {
            explorer: true,
            tabs: vec![OpenTab {
                path: PathBuf::from("/r/a.rs"),
                scroll: 40,
                hscroll: 8,
            }],
            shown: Some(PathBuf::from("/r/b.rs")),
            open_dirs: vec![PathBuf::from("src"), PathBuf::from("src/ui")],
            sel: Some(PathBuf::from("src/ui/x.rs")),
            top: 12,
        };
        assert_eq!(from_json(&to_json(&s)), Some(s));
        assert_eq!(from_json("not json"), None);
        assert_eq!(from_json("{}"), None);
        assert_eq!(from_json(r#"{"explorer": false}"#), Some(Session::default()));
    }
}
