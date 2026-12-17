//! Worktree actions from the repos view, as T3 Code offers them: start Claude in a
//! checkout (with the account you pick), make a worktree for a new or an existing branch,
//! remove a worktree. New worktrees go to `<main checkout>/.claude/worktrees/<branch>`, where
//! Claude Code puts its own, or beside a bare repo. These are the only git commands moater
//! runs that change a repo, and only on a key.

use std::path::{Path, PathBuf};

use crate::git;

/// Folder under the main checkout for new worktrees.
pub const WORKTREES_DIR: &str = ".claude/worktrees";

/// The folder name for a branch: one path part, so `team/fix` becomes `team-fix`.
pub fn folder_for(branch: &str) -> String {
    branch.replace('/', "-")
}

/// Refuse a branch name git refuses, or one that could be read as an option.
pub fn check_branch(main: &Path, branch: &str) -> Result<(), String> {
    if branch.is_empty() || branch.starts_with('-') {
        return Err(format!("not a branch name: {branch:?}"));
    }
    git::run(main, &["check-ref-format", "--branch", branch]).map_err(|_| format!("not a valid branch name: {branch}"))
}

/// Where a new worktree for `branch` goes, refused when the folder is taken. A bare repo has
/// no working tree to hold it, so it goes beside the repo.
fn new_path(main: &Path, branch: &str) -> Result<PathBuf, String> {
    let parent = if git::is_bare(main) { main.parent().unwrap_or(main).to_path_buf() } else { main.join(WORKTREES_DIR) };
    let path = parent.join(folder_for(branch));
    if path.exists() {
        return Err(format!("{} already exists", path.display()));
    }
    Ok(path)
}

/// Make git ignore `.claude/worktrees/` in the main checkout when nothing ignores it yet,
/// with a line in `.git/info/exclude` (not in a tracked file). Without it, a new worktree
/// shows as an untracked folder, and `git add -A` would commit it as an embedded repo.
fn ignore_worktrees_dir(main: &Path) -> Result<(), String> {
    if git::is_bare(main) || git::run(main, &["check-ignore", "-q", &format!("{WORKTREES_DIR}/")]).is_ok() {
        return Ok(());
    }
    let exclude = git::common_dir(main).ok_or("no git dir")?.join("info").join("exclude");
    if let Some(dir) = exclude.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let old = std::fs::read_to_string(&exclude).unwrap_or_default();
    let sep = if old.is_empty() || old.ends_with('\n') { "" } else { "\n" };
    let line = format!("{old}{sep}# moater: git worktrees made in this checkout\n/{WORKTREES_DIR}/\n");
    std::fs::write(&exclude, line).map_err(|e| format!("{}: {e}", exclude.display()))
}

fn path_str(p: &Path) -> Result<&str, String> {
    p.to_str().ok_or_else(|| "path is not UTF-8".to_string())
}

/// A worktree with the new branch `branch`, started from the main branch. The main branch
/// is fetched first so the work starts from the newest commit; without network the local
/// copy is used. The new branch does not track the main branch, so a plain `git push`
/// never goes to main. Returns the worktree's path and the branch it started from.
pub fn create(main: &Path, branch: &str) -> Result<(PathBuf, String), String> {
    check_branch(main, branch)?;
    let path = new_path(main, branch)?;
    let base = git::main_branch(main).ok_or("no main branch (origin/HEAD, origin/main, main, master)")?;
    if let Some((remote, name)) = base.split_once('/') {
        // Offline or refused: the local copy of the main branch is used.
        let _ = git::fetch(main, &[remote, name]);
    }
    ignore_worktrees_dir(main)?;
    git::run(main, &["worktree", "add", "--quiet", "--no-track", "-b", branch, path_str(&path)?, &base])?;
    Ok((path, base))
}

/// A worktree for the existing branch `branch`. git makes a local branch that tracks
/// `origin/<branch>` when only the remote one exists.
pub fn open(main: &Path, branch: &str) -> Result<PathBuf, String> {
    check_branch(main, branch)?;
    let path = new_path(main, branch)?;
    // A branch only on the remote needs the fetch; a local one works without it.
    let _ = git::fetch(main, &["origin", branch]);
    ignore_worktrees_dir(main)?;
    git::run(main, &["worktree", "add", "--quiet", path_str(&path)?, branch])?;
    Ok(path)
}

/// Remove the worktree at `path`. git refuses when it has uncommitted or untracked files;
/// its branch is kept.
pub fn remove(main: &Path, path: &Path) -> Result<(), String> {
    git::run(main, &["worktree", "remove", path_str(path)?])
}

/// The account picker binary, installed beside moater.
pub const ACCOUNTS_BIN: &str = "moater-accounts";

/// What the account picker does once it starts. The repos view replaces itself with the
/// picker instead of opening it as an overlay: herdr puts an overlay over the active pane,
/// so a second overlay would cover the first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Picker {
    /// Start claude in `dir`, in a new tab of `workspace` named `label`.
    Start { workspace: String, dir: PathBuf, label: String },
    /// Move the Claude session of `pane` to another account.
    Move { pane: String },
}

impl Picker {
    /// The env the picker reads, as the `accounts` plugin entry point gets it.
    pub fn env(&self) -> Result<Vec<(&'static str, String)>, String> {
        Ok(match self {
            Picker::Start { workspace, dir, label } => vec![
                ("MOATER_ACCOUNTS_MODE", "start".into()),
                ("MOATER_ACCOUNTS_DIR", path_str(dir)?.into()),
                ("MOATER_ACCOUNTS_WORKSPACE", workspace.clone()),
                ("MOATER_ACCOUNTS_LABEL", label.clone()),
            ],
            Picker::Move { pane } => vec![("MOATER_ACCOUNTS_MODE", "move".into()), ("MOATER_ACCOUNTS_PANE", pane.clone())],
        })
    }

    /// The command that runs the picker: `moater-accounts` beside `exe`, the running moater.
    pub fn command(&self, exe: &Path) -> Result<std::process::Command, String> {
        let mut cmd = std::process::Command::new(exe.with_file_name(ACCOUNTS_BIN));
        cmd.envs(self.env()?);
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetches_never_prompt_and_stop_in_time() {
        assert_eq!(git::ssh_command(None), "ssh -o BatchMode=yes -o ConnectTimeout=10");
        assert_eq!(git::ssh_command(Some("ssh -i k ")), "ssh -i k -o BatchMode=yes -o ConnectTimeout=10");
        let mut slow = std::process::Command::new("sleep");
        slow.arg("5");
        let start = std::time::Instant::now();
        let err = git::run_with_timeout(slow, std::time::Duration::from_millis(100)).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn the_picker_runs_beside_moater_with_the_overlay_env() {
        let start = Picker::Start { workspace: "w1".into(), dir: PathBuf::from("/r/wt"), label: "wt".into() };
        let cmd = start.command(Path::new("/x/target/release/moater")).unwrap();
        assert_eq!(cmd.get_program(), "/x/target/release/moater-accounts");
        let envs: Vec<(String, String)> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.unwrap().to_string_lossy().into_owned()))
            .collect();
        let want = [
            ("MOATER_ACCOUNTS_DIR", "/r/wt"),
            ("MOATER_ACCOUNTS_LABEL", "wt"),
            ("MOATER_ACCOUNTS_MODE", "start"),
            ("MOATER_ACCOUNTS_WORKSPACE", "w1"),
        ];
        assert_eq!(envs, want.map(|(k, v)| (k.to_string(), v.to_string())));
        let moving = Picker::Move { pane: "w1:p2".into() };
        assert_eq!(moving.env().unwrap(), [("MOATER_ACCOUNTS_MODE", "move".into()), ("MOATER_ACCOUNTS_PANE", "w1:p2".into())]);
    }

    #[test]
    fn branch_folders_and_names() {
        assert_eq!(folder_for("team/fix-1"), "team-fix-1");
        let here = Path::new(".");
        assert!(check_branch(here, "-rf").is_err());
        assert!(check_branch(here, "a..b").is_err());
        assert!(check_branch(here, "TEAM-1-ok").is_ok());
    }

    #[test]
    fn worktrees_are_made_and_removed_under_claude_worktrees() {
        use crate::git::tests::{sh, temp_repo};
        let main = temp_repo("worktrees-made-removed");
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        sh(&main, &["add", "a.txt"]);
        sh(&main, &["commit", "-q", "-m", "one"]);
        sh(&main, &["branch", "old/work"]);

        // No remote: the work starts from the local main branch.
        let (new, base) = create(&main, "team/new").unwrap();
        assert_eq!((new.clone(), base.as_str()), (main.join(".claude/worktrees/team-new"), "main"));
        assert_eq!(git::branch(&new), "team/new");
        assert!(create(&main, "team/new").unwrap_err().contains("already exists"));

        let old = open(&main, "old/work").unwrap();
        assert_eq!(git::branch(&old), "old/work");
        assert!(open(&main, "no-such-branch").is_err());

        std::fs::write(old.join("a.txt"), "edited\n").unwrap();
        assert!(remove(&main, &old).is_err(), "git keeps a worktree with uncommitted work");
        remove(&main, &new).unwrap();
        assert!(!new.exists());
        assert_eq!(git::branch(&main), "main");
    }

    /// A clone of a new repo with one commit, so it has `origin/main` and `origin/HEAD`.
    fn cloned_repo(name: &str) -> (PathBuf, PathBuf) {
        use crate::git::tests::{sh, temp_repo};
        let origin = temp_repo(name);
        std::fs::write(origin.join("a.txt"), "a\n").unwrap();
        sh(&origin, &["add", "a.txt"]);
        sh(&origin, &["commit", "-q", "-m", "one"]);
        let clone = origin.with_extension("clone");
        sh(&origin, &["clone", "-q", origin.to_str().unwrap(), clone.to_str().unwrap()]);
        (origin, clone)
    }

    #[test]
    fn a_new_branch_does_not_track_main_and_its_folder_is_ignored() {
        let (origin, main) = cloned_repo("new-branch-no-track");
        let (path, base) = create(&main, "feat").unwrap();
        assert_eq!(base, "origin/main");
        // A plain `git push` must not go to main.
        assert!(git::run(&path, &["rev-parse", "--abbrev-ref", "feat@{upstream}"]).is_err());
        // The main checkout does not list the worktree folder as untracked.
        let status = git::changes(&main, None).unwrap();
        assert!(status.is_empty(), "{status:?}");
        for d in [&origin, &main] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    #[test]
    fn a_bare_repo_is_the_main_and_new_worktrees_go_beside_it() {
        use crate::git::tests::sh;
        let (origin, clone) = cloned_repo("bare-main");
        let bare = origin.with_extension("git");
        sh(&origin, &["clone", "-q", "--bare", origin.to_str().unwrap(), bare.to_str().unwrap()]);
        let a = origin.with_extension("a");
        sh(&bare, &["worktree", "add", "-q", a.to_str().unwrap(), "main"]);
        let real = |p: &Path| p.canonicalize().unwrap();
        assert_eq!(real(&git::main_root(&a)), real(&bare));
        let (path, _) = create(&real(&bare), "feat").unwrap();
        assert_eq!(path, real(&bare).parent().unwrap().join("feat"));
        for d in [&origin, &clone, &bare, &a, &path] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }
}
