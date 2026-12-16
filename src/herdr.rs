//! herdr access through its CLI. moater reads the pane list, opens an editor in a new
//! split pane and moves the focus to an agent pane. The only typing into a pane is a
//! comment on diff lines, in send.rs (shared with moater-quote), and only on the user's Enter
//! in the comment box.

use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::Value;

/// Share of the anchor pane that the editor split takes.
const EDITOR_SPLIT_RATIO: &str = "0.5";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    pub id: String,
    pub workspace: String,
    pub tab: String,
    /// Working directory of the pane's foreground process.
    pub dir: String,
    /// `claude`, `codex`, ... when herdr detected an agent in the pane.
    pub agent: Option<String>,
    pub status: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct Herdr {
    bin: String,
    /// This process's own pane, tab and workspace, from the env herdr sets in every pane.
    /// The tab and workspace go stale when the pane moves; the worker prefers the live pane list.
    pub self_pane: Option<String>,
    pub tab: Option<String>,
    pub workspace: Option<String>,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

impl Herdr {
    pub fn from_env() -> Self {
        Self {
            bin: env("HERDR_BIN_PATH").unwrap_or_else(|| "herdr".into()),
            self_pane: env("HERDR_PANE_ID"),
            tab: env("HERDR_TAB_ID"),
            workspace: env("HERDR_WORKSPACE_ID"),
        }
    }

    fn call(&self, args: &[&str]) -> Result<Value, String> {
        let out = Command::new(&self.bin)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("cannot run {}: {e}", self.bin))?;
        if !out.status.success() {
            return Err(format!(
                "herdr {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let msg: Value = serde_json::from_slice(&out.stdout)
            .map_err(|e| format!("herdr {}: bad JSON: {e}", args.join(" ")))?;
        if let Some(err) = msg.get("error") {
            return Err(format!("herdr {}: {err}", args.join(" ")));
        }
        Ok(msg.get("result").cloned().unwrap_or(Value::Null))
    }

    pub fn bin(&self) -> &str {
        &self.bin
    }

    /// The pane on the left of this one when it runs an agent: its id and agent name.
    pub fn left_agent(&self) -> Option<(String, String)> {
        let me = self.self_pane.as_deref()?;
        let n = self.call(&["pane", "neighbor", "--pane", me, "--direction", "left"]).ok()?;
        let id = n.pointer("/neighbor/neighbor_pane_id")?.as_str()?.to_string();
        let pane = self.call(&["pane", "get", &id]).ok()?;
        let agent = pane.pointer("/pane/agent")?.as_str().filter(|a| !a.is_empty())?.to_string();
        Some((id, agent))
    }

    pub fn panes(&self) -> Result<Vec<Pane>, String> {
        Ok(parse_panes(&self.call(&["pane", "list"])?))
    }

    /// Split this pane to the right and run `command` in the new pane's shell.
    /// The new pane closes itself when the command exits.
    pub fn open_in_split(&self, cwd: &Path, command: &str) -> Result<(), String> {
        let anchor = self
            .self_pane
            .as_deref()
            .ok_or("not running inside a herdr pane")?;
        let cwd = cwd.to_str().ok_or("repo path is not UTF-8")?;
        let split = self.call(&[
            "pane",
            "split",
            anchor,
            "--direction",
            "right",
            "--ratio",
            EDITOR_SPLIT_RATIO,
            "--cwd",
            cwd,
        ])?;
        let id = split
            .pointer("/pane/pane_id")
            .and_then(Value::as_str)
            .ok_or("herdr pane split: no pane_id in the answer")?;
        // The id goes into a shell line unquoted, so accept only the plain herdr id form.
        if !id.chars().all(|c| c.is_ascii_alphanumeric() || c == ':') {
            return Err(format!("unexpected pane id {id:?}"));
        }
        let close = format!("{} pane close {id}", shell_quote(&self.bin)?);
        self.call(&["pane", "run", id, &format!("{command}; {close}")])?;
        Ok(())
    }

    /// Move the herdr focus (workspace, tab and pane) to the agent in pane `pane_id`.
    pub fn focus_agent(&self, pane_id: &str) -> Result<(), String> {
        self.call(&["agent", "focus", pane_id]).map(drop)
    }
}

/// The file through which moater-quote's file picker asks the moater pane `pane_id` to
/// show a file: line 1 the absolute path, line 2 an optional line number. moater-quote
/// writes the same path (`open_request_path` in src/bin/moater-quote/main.rs): keep both in
/// step. A fixed folder, because macOS hides one process's environment from another.
pub fn open_request_path(pane_id: &str) -> Option<std::path::PathBuf> {
    Some(state_dir()?.join(format!("open-{}", pane_id.replace(':', "_"))))
}

/// moater's state folder: `$XDG_STATE_HOME/moater`, else `~/.local/state/moater`.
pub fn state_dir() -> Option<std::path::PathBuf> {
    let base = env("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| env("HOME").map(|h| Path::new(&h).join(".local/state")))?;
    Some(base.join("moater"))
}

/// Read and remove a pending open request: the path and the optional line.
pub fn take_open_request(file: &Path) -> Option<(std::path::PathBuf, Option<u32>)> {
    let text = std::fs::read_to_string(file).ok()?;
    let _ = std::fs::remove_file(file);
    let mut lines = text.lines();
    let path = std::path::PathBuf::from(lines.next()?.trim());
    let line = lines.next().and_then(|l| l.trim().parse().ok());
    path.is_absolute().then_some((path, line))
}

pub fn parse_panes(result: &Value) -> Vec<Pane> {
    let text = |p: &Value, k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let Some(panes) = result.get("panes").and_then(Value::as_array) else {
        return Vec::new();
    };
    panes
        .iter()
        .filter_map(|p| {
            let dir = [text(p, "foreground_cwd"), text(p, "cwd")]
                .into_iter()
                .find(|d| !d.is_empty())?;
            Some(Pane {
                id: text(p, "pane_id"),
                workspace: text(p, "workspace_id"),
                tab: text(p, "tab_id"),
                dir,
                agent: Some(text(p, "agent")).filter(|a| !a.is_empty()),
                status: text(p, "agent_status"),
                title: text(p, "terminal_title_stripped"),
            })
        })
        .collect()
}

/// The editor moater opens: `MOATER_EDITOR`, then `VISUAL`, then `EDITOR`, then `vi`.
pub fn editor_from_env() -> String {
    ["MOATER_EDITOR", "VISUAL", "EDITOR"]
        .into_iter()
        .find_map(env)
        .unwrap_or_else(|| "vi".into())
}

/// The shell line that opens `path` at `line` in `editor`. The editor string comes from the
/// user's own environment and is used as is; the path is quoted.
pub fn editor_command(editor: &str, path: &Path, line: Option<u32>) -> Result<String, String> {
    let p = path.to_str().ok_or("file path is not UTF-8")?;
    let name = editor
        .split_whitespace()
        .next()
        .and_then(|bin| Path::new(bin).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let args = match (name, line) {
        (_, None) => shell_quote(p)?,
        ("code" | "cursor", Some(l)) => format!("--goto {}", shell_quote(&format!("{p}:{l}"))?),
        ("subl" | "zed" | "hx" | "helix", Some(l)) => shell_quote(&format!("{p}:{l}"))?,
        (_, Some(l)) => format!("+{l} {}", shell_quote(p)?),
    };
    Ok(format!("{editor} {args}"))
}

/// Single-quote `s` for the pane's shell. The pane may run zsh, bash or fish, and they
/// disagree on escapes inside single quotes, so a quote, a backslash or a control
/// character is refused instead of escaped.
fn shell_quote(s: &str) -> Result<String, String> {
    if s.chars().any(|c| c == '\'' || c == '\\' || c.is_control()) {
        return Err(format!("cannot pass {s:?} to the shell safely"));
    }
    Ok(format!("'{s}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn panes_take_foreground_dir_and_agent() {
        let result = json!({"panes": [
            {"pane_id": "w6:p2", "workspace_id": "w6", "cwd": "/a", "foreground_cwd": "/b",
             "agent": "claude", "agent_status": "idle", "terminal_title_stripped": "t"},
            {"pane_id": "w6:p1", "workspace_id": "w6", "cwd": "/c", "foreground_cwd": "",
             "agent_status": "unknown"},
            {"pane_id": "w6:p3", "workspace_id": "w6"}
        ]});
        let panes = parse_panes(&result);
        assert_eq!(panes.len(), 2);
        assert_eq!(
            (panes[0].dir.as_str(), panes[0].agent.as_deref()),
            ("/b", Some("claude"))
        );
        assert_eq!(
            (panes[1].dir.as_str(), panes[1].agent.as_deref()),
            ("/c", None)
        );
    }

    #[test]
    fn editor_line_forms() {
        let p = Path::new("/r/src/a b.rs");
        assert_eq!(
            editor_command("vim", p, Some(7)).unwrap(),
            "vim +7 '/r/src/a b.rs'"
        );
        assert_eq!(
            editor_command("subl -w", p, Some(7)).unwrap(),
            "subl -w '/r/src/a b.rs:7'"
        );
        assert_eq!(
            editor_command("/usr/local/bin/code -w", p, Some(7)).unwrap(),
            "/usr/local/bin/code -w --goto '/r/src/a b.rs:7'"
        );
        assert_eq!(
            editor_command("nano", p, None).unwrap(),
            "nano '/r/src/a b.rs'"
        );
    }

    #[test]
    fn unsafe_paths_are_refused() {
        for bad in ["/r/it's.rs", "/r/a\\b.rs", "/r/a\nb.rs"] {
            assert!(
                editor_command("vim", Path::new(bad), None).is_err(),
                "{bad:?}"
            );
        }
        assert_eq!(
            editor_command("vim", Path::new("/r/$(rm -rf ~).rs"), None).unwrap(),
            "vim '/r/$(rm -rf ~).rs'"
        );
    }
}
