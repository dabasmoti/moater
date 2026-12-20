//! herdr/repos.sh and herdr/accounts.sh with a fake herdr and a throwaway HOME: no real
//! herdr and none of the user's folders take part.
//!
//! herdr 0.9 starts a plugin pane at the size of the first pane on screen and sizes it to its
//! own framed area only at the next layout request, so an overlay was larger than its frame
//! and lost its bottom rows. Both scripts ask for that layout pass with a resize that changes
//! no split, as quote.sh does.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const REPOS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/herdr/repos.sh");
const ACCOUNTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/herdr/accounts.sh");
/// The reply of the fake `plugin pane open`, which the scripts must pass on.
const OPENED: &str = r#"{"result":{"plugin_pane":{"pane":{"pane_id":"w:p9"}}}}"#;
/// The exit status of a fake `plugin pane open` that fails.
const OPEN_FAILED: i32 = 3;
const RESIZE: &str = "pane resize --pane w:p9 --direction right --amount 0";

/// A folder of its own for this test, with a fake herdr that logs each call to `calls.log`.
/// A file `open-fails` or `resize-fails` in the folder makes that call fail.
fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("moater-overlay-sh-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let d = dir.display();
    let herdr = dir.join("fake-herdr");
    std::fs::write(
        &herdr,
        format!(
            r#"#!/bin/sh
echo "$*" >> '{d}/calls.log'
case "$1 $2 $3" in
  'plugin pane open')
    if [ -e '{d}/open-fails' ]; then echo '{{"error":"refused"}}'; exit {OPEN_FAILED}; fi
    echo '{OPENED}' ;;
  'pane resize --pane') [ -e '{d}/resize-fails' ] && exit 1 ;;
  'pane get w:p1') echo '{{"result":{{"pane":{{"cwd":"/tmp","workspace_id":"w"}}}}}}' ;;
esac
exit 0
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

fn run(dir: &Path, script: &str, args: &[&str]) -> Output {
    Command::new("sh")
        .arg(script)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.join("home"))
        .env("HERDR_BIN_PATH", dir.join("fake-herdr"))
        .env("HERDR_PLUGIN_ID", "moater")
        .env(
            "HERDR_PLUGIN_CONTEXT_JSON",
            r#"{"focused_pane_id":"w:p1","focused_pane_cwd":"/tmp"}"#,
        )
        .output()
        .unwrap()
}

fn calls(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls.log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

/// Each script, with the herdr calls it makes before the open.
fn scripts() -> [(&'static str, &'static str, &'static [&'static str], usize); 2] {
    [
        ("repos", REPOS, &[], 0),
        ("accounts", ACCOUNTS, &["start"], 1),
    ]
}

#[test]
fn the_overlay_is_sized_to_its_frame_once_open() {
    for (name, script, args, before) in scripts() {
        let dir = setup(&format!("{name}-resize"));
        let out = run(&dir, script, args);
        assert!(out.status.success(), "{name}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            OPENED,
            "{name}: the open's reply"
        );
        let calls = calls(&dir);
        assert_eq!(calls.len(), before + 2, "{name}: {calls:?}");
        assert!(
            calls[before].starts_with("plugin pane open "),
            "{name}: {calls:?}"
        );
        assert_eq!(calls[before + 1], RESIZE, "{name}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_failed_resize_leaves_the_open_as_it_was() {
    for (name, script, args, _) in scripts() {
        let dir = setup(&format!("{name}-resize-fails"));
        std::fs::write(dir.join("resize-fails"), "").unwrap();
        let out = run(&dir, script, args);
        assert!(out.status.success(), "{name}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            OPENED,
            "{name}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[test]
fn a_failed_open_keeps_its_reply_and_exit_status_and_resizes_nothing() {
    for (name, script, args, _) in scripts() {
        let dir = setup(&format!("{name}-open-fails"));
        std::fs::write(dir.join("open-fails"), "").unwrap();
        let out = run(&dir, script, args);
        assert_eq!(out.status.code(), Some(OPEN_FAILED), "{name}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("refused"),
            "{name}: {out:?}"
        );
        assert!(
            !calls(&dir).iter().any(|c| c.starts_with("pane resize")),
            "{name}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
