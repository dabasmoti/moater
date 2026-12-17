//! herdr/install-keys.sh on a throwaway config: the user's config never takes part.

use std::path::{Path, PathBuf};
use std::process::Command;

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/herdr/install-keys.sh");
const ORIGINAL: &str = "# my own herdr config\n";

/// A folder of its own for this test, with a fake herdr whose `config check` passes.
fn setup(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("moater-install-keys-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("herdr")).unwrap();
    let herdr = dir.join("fake-herdr");
    std::fs::write(&herdr, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&herdr, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    dir
}

fn install(dir: &Path) {
    let out = Command::new("sh")
        .arg(SCRIPT)
        .env("XDG_CONFIG_HOME", dir)
        .env("HERDR_BIN_PATH", dir.join("fake-herdr"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn a_second_run_keeps_the_backup_of_the_config_before_moater() {
    let dir = setup("rerun");
    let config = dir.join("herdr/config.toml");
    let backup = dir.join("herdr/config.toml.bak");
    std::fs::write(&config, ORIGINAL).unwrap();

    install(&dir);
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("moater.toggle")
    );
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), ORIGINAL);

    // Nothing to add: the backup stays as it was.
    install(&dir);
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), ORIGINAL);

    // A later run that adds keys again (the user cleared the config) does not overwrite it.
    std::fs::write(&config, "# edited later\n").unwrap();
    install(&dir);
    assert!(
        std::fs::read_to_string(&config)
            .unwrap()
            .contains("moater.usage")
    );
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), ORIGINAL);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_run_that_changes_nothing_makes_no_backup() {
    let dir = setup("nothing");
    install(&dir);
    std::fs::remove_file(dir.join("herdr/config.toml.bak")).unwrap();
    install(&dir);
    assert!(!dir.join("herdr/config.toml.bak").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
