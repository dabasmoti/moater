//! herdr/quote.sh with a fake herdr and a throwaway HOME: the user's folders never take part.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/herdr/quote.sh");
const SELECTED: &str = "selected words";

/// A folder of its own for this test, with a fake herdr that only prints its arguments.
fn setup(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("moater-quote-sh-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    let herdr = dir.join("fake-herdr");
    std::fs::write(&herdr, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
    std::fs::set_permissions(&herdr, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

/// Run quote.sh with no plugin state dir; true when it worked.
fn run(dir: &Path) -> bool {
    Command::new("sh")
        .arg(SCRIPT)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir.join("home"))
        .env("TMPDIR", dir.join("tmp"))
        .env("HERDR_BIN_PATH", dir.join("fake-herdr"))
        .env("HERDR_PLUGIN_ID", "moater")
        .env(
            "HERDR_PLUGIN_CONTEXT_JSON",
            format!(r#"{{"focused_pane_id":"w:p1","selected_text":"{SELECTED}"}}"#),
        )
        .output()
        .unwrap()
        .status
        .success()
}

fn mode(p: &Path) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn without_a_plugin_state_dir_the_selection_goes_to_a_private_folder_in_home() {
    let dir = setup("private");
    assert!(run(&dir));
    let state = dir.join("home/.local/state/moater");
    assert_eq!(mode(&state), 0o700);
    assert_eq!(
        // jq ends its output with a newline.
        std::fs::read_to_string(state.join("quote-selection.txt"))
            .unwrap()
            .trim_end(),
        SELECTED
    );
    assert!(
        !dir.join("tmp").exists(),
        "nothing goes to the shared temp folder"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_link_planted_as_the_selection_file_is_not_written_through() {
    let dir = setup("link");
    let state = dir.join("home/.local/state/moater");
    std::fs::create_dir_all(&state).unwrap();
    let victim = dir.join("victim");
    std::fs::write(&victim, "keep").unwrap();
    std::os::unix::fs::symlink(&victim, state.join("quote-selection.txt")).unwrap();
    assert!(run(&dir));
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    assert!(
        std::fs::symlink_metadata(state.join("quote-selection.txt"))
            .unwrap()
            .is_file()
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// herdr 0.9 starts a plugin pane at the size of the first pane on screen and sizes it to its
/// own framed area only at the next layout request, so the popup was taller and wider than its
/// frame and lost its bottom rows (the comment box's hint and bottom border). quote.sh asks for
/// that layout pass with a resize that changes no split.
#[test]
fn the_popup_is_sized_to_its_frame_once_open() {
    let dir = setup("resize");
    let log = dir.join("calls.log");
    let herdr = dir.join("fake-herdr");
    std::fs::write(
        &herdr,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n[ \"$1 $2 $3\" = 'plugin pane open' ] && \
             echo '{{\"result\":{{\"plugin_pane\":{{\"pane\":{{\"pane_id\":\"w:p9\"}}}}}}}}'\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    assert!(run(&dir));
    let calls = std::fs::read_to_string(&log).unwrap();
    let calls: Vec<&str> = calls.lines().collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].starts_with("plugin pane open "), "{calls:?}");
    assert_eq!(calls[1], "pane resize --pane w:p9 --direction right --amount 0");
    std::fs::remove_dir_all(&dir).unwrap();
}
