//! The Explorer: a lazily read directory tree of one root, and a fuzzy file-name search
//! over the repo's files.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Names that are never useful to list and that git does not report as ignored.
const ALWAYS_DIM: &[&str] = &[".git", ".DS_Store"];
/// Most search results kept.
pub const MAX_HITS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// Path from the tree root.
    pub rel: PathBuf,
    pub name: String,
    pub dir: bool,
    /// Git-ignored: shown dimmed, never searched.
    pub ignored: bool,
    pub depth: usize,
    pub open: bool,
}

/// The visible rows of the tree, in display order: an open directory is followed by its
/// children.
pub struct Tree {
    pub root: PathBuf,
    pub rows: Vec<Node>,
}

impl Tree {
    pub fn load(root: PathBuf) -> Tree {
        let rows = read_children(&root, Path::new(""), 0);
        Tree { root, rows }
    }

    /// Open a closed directory row, or close an open one.
    pub fn toggle(&mut self, i: usize) {
        let Some(node) = self.rows.get(i).filter(|n| n.dir) else {
            return;
        };
        if node.open {
            let end = self.subtree_end(i);
            self.rows.drain(i + 1..end);
            self.rows[i].open = false;
        } else {
            let children = read_children(&self.root, &node.rel, node.depth + 1);
            self.rows.splice(i + 1..i + 1, children);
            self.rows[i].open = true;
        }
    }

    /// Index after the last row under row `i`.
    fn subtree_end(&self, i: usize) -> usize {
        let depth = self.rows[i].depth;
        (i + 1..self.rows.len())
            .find(|&j| self.rows[j].depth <= depth)
            .unwrap_or(self.rows.len())
    }

    pub fn parent(&self, i: usize) -> Option<usize> {
        let depth = self.rows.get(i)?.depth;
        (0..i).rev().find(|&j| self.rows[j].depth < depth)
    }

    /// Open the directories above `rel` and return its row.
    pub fn reveal(&mut self, rel: &Path) -> Option<usize> {
        let mut at: Option<usize> = None;
        let mut prefix = PathBuf::new();
        for part in rel.components() {
            prefix.push(part);
            let from = at.map_or(0, |i| i + 1);
            let end = at.map_or(self.rows.len(), |i| self.subtree_end(i));
            let i = (from..end).find(|&j| self.rows[j].rel == prefix)?;
            if self.rows[i].dir && !self.rows[i].open && prefix != rel {
                self.toggle(i);
            }
            at = Some(i);
        }
        at
    }

    /// Read every open directory again, so new and deleted files show; keeps what is open.
    pub fn reload(&mut self) {
        let open = self.open_dirs();
        self.rows = read_children(&self.root, Path::new(""), 0);
        self.open_dirs_again(&open);
    }

    /// The open folders, parents before children.
    pub fn open_dirs(&self) -> Vec<PathBuf> {
        self.rows.iter().filter(|n| n.open).map(|n| n.rel.clone()).collect()
    }

    /// Open the folders in `dirs` (parents first) that still exist. One `git check-ignore`
    /// marks the rows of all of them: a saved session opens many folders at once, and in a
    /// large repo each git start costs tens of milliseconds before the first frame.
    pub fn open_dirs_again(&mut self, dirs: &[PathBuf]) {
        let mut added: Vec<PathBuf> = Vec::new();
        for rel in dirs {
            if let Some(i) = self.rows.iter().position(|n| &n.rel == rel && n.dir && !n.open) {
                let children = read_entries(&self.root, rel, self.rows[i].depth + 1);
                added.extend(children.iter().map(|n| n.rel.clone()));
                self.rows.splice(i + 1..i + 1, children);
                self.rows[i].open = true;
            }
        }
        let ignored: HashSet<PathBuf> = git_ignored(&self.root, added.iter().map(PathBuf::as_path)).into_iter().collect();
        for n in &mut self.rows {
            n.ignored |= ignored.contains(&n.rel);
        }
    }
}

/// The entries of `root/rel`: directories first, then by name, case ignored.
fn read_children(root: &Path, rel: &Path, depth: usize) -> Vec<Node> {
    let mut nodes = read_entries(root, rel, depth);
    let ignored = git_ignored(root, nodes.iter().map(|n| n.rel.as_path()));
    for n in &mut nodes {
        n.ignored |= ignored.contains(&n.rel);
    }
    nodes
}

/// `read_children` without asking git which entries it ignores.
fn read_entries(root: &Path, rel: &Path, depth: usize) -> Vec<Node> {
    let Ok(entries) = std::fs::read_dir(root.join(rel)) else {
        return Vec::new();
    };
    let mut nodes: Vec<Node> = entries
        .flatten()
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            // A symlink to a directory opens like a directory.
            let dir = e.path().is_dir();
            Node {
                rel: rel.join(&name),
                ignored: ALWAYS_DIM.contains(&name.as_str()),
                name,
                dir,
                depth,
                open: false,
            }
        })
        .collect();
    nodes.sort_by(|a, b| {
        b.dir
            .cmp(&a.dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    nodes
}

#[cfg(test)]
thread_local! {
    /// `git check-ignore` processes this thread started: tests count them.
    static CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The paths in `paths` that git ignores in the repo at `root`; none outside a repo.
fn git_ignored<'a>(root: &Path, paths: impl Iterator<Item = &'a Path>) -> Vec<PathBuf> {
    let input: Vec<u8> = paths
        .flat_map(|p| {
            p.to_string_lossy()
                .into_owned()
                .into_bytes()
                .into_iter()
                .chain([0])
        })
        .collect();
    if input.is_empty() {
        return Vec::new();
    }
    #[cfg(test)]
    CHECKS.with(|c| c.set(c.get() + 1));
    let Ok(mut child) = Command::new("git")
        .args([
            "-C",
            &root.to_string_lossy(),
            "check-ignore",
            // With the index, git checks each path against every index entry: in a repo of
            // tens of thousands of files a folder of a few thousand takes most of a second.
            // Tracked files are taken out below instead.
            "--no-index",
            "--stdin",
            "-z",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    // Feed git from another thread: it writes answers while it reads, and a big folder
    // fills the output pipe before the input is all sent.
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        })
    });
    let out = child.wait_with_output();
    if let Some(w) = writer {
        let _ = w.join();
    }
    let Ok(out) = out else {
        return Vec::new();
    };
    let mut matched: Vec<PathBuf> = nul_paths(&out.stdout);
    if matched.is_empty() {
        return matched;
    }
    // `--no-index` also gives tracked files a pattern matches, which git does not ignore.
    let tracked: HashSet<PathBuf> = tracked_in(root, &matched).into_iter().collect();
    matched.retain(|p| !tracked.contains(p));
    matched
}

/// The tracked files in the folders that hold `paths`, relative to `root`. A path at the
/// top of the repo lists every tracked file, which one index read gives at once.
fn tracked_in(root: &Path, paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut parents: Vec<&Path> = paths.iter().map(|p| p.parent().unwrap_or(Path::new(""))).collect();
    parents.sort();
    parents.dedup();
    let whole_repo = parents.iter().any(|p| p.as_os_str().is_empty());
    // Folder names are taken as they are, not as patterns.
    let specs: Vec<String> = if whole_repo {
        Vec::new()
    } else {
        parents.iter().map(|p| format!(":(literal){}", p.display())).collect()
    };
    let out = Command::new("git")
        .args(["-C", &root.to_string_lossy(), "ls-files", "-z", "--"])
        .args(&specs)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    out.map(|o| nul_paths(&o.stdout)).unwrap_or_default()
}

/// The paths in git's `-z` output.
fn nul_paths(raw: &[u8]) -> Vec<PathBuf> {
    raw.split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| PathBuf::from(String::from_utf8_lossy(p).into_owned()))
        .collect()
}

/// The files the search looks through: tracked and untracked, not ignored, relative to
/// `root`. Outside a git repo the list is empty.
pub fn search_files(root: &Path) -> Vec<String> {
    let Ok(out) = Command::new("git")
        .args([
            "-C",
            &root.to_string_lossy(),
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let mut files: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    // A file deleted but not staged is still listed.
    files.retain(|f| root.join(f).is_file());
    files.dedup();
    files
}

const MATCH: i64 = 1;
/// A run of letters weighs more than scattered word starts: "fit" in `fit.py` must beat
/// f-i-t in `factory-iam.tf`.
const CONSECUTIVE: i64 = 10;
const WORD_START: i64 = 6;
/// A term is a substring of the file name.
const IN_NAME: i64 = 40;
/// A term matches inside the file name only as scattered letters.
const IN_NAME_SCATTERED: i64 = 10;

/// Score of `term` as a subsequence of `p`, greedy from the first char at `start`;
/// `on_match` gets the index of each char of `p` that matches.
fn greedy(term: &[char], p: &[char], start: usize, mut on_match: impl FnMut(usize)) -> Option<i64> {
    let mut total = 0;
    let mut prev: Option<usize> = None;
    let mut ti = 0;
    for (i, &c) in p.iter().enumerate().skip(start) {
        if ti == term.len() {
            break;
        }
        if c != term[ti] {
            continue;
        }
        total += MATCH;
        if i > 0 && prev == Some(i - 1) {
            total += CONSECUTIVE;
        }
        if i == 0 || matches!(p[i - 1], '/' | '_' | '-' | '.' | ' ') {
            total += WORD_START;
        }
        on_match(i);
        prev = Some(i);
        ti += 1;
    }
    (ti == term.len()).then_some(total)
}

/// Best score of `term` in `p`: greedy from every place its first char occurs, because
/// the first occurrence is often not the best (the `s` of "research" before `sft`).
fn term_score(term: &[char], p: &[char]) -> Option<i64> {
    (0..p.len())
        .filter(|&i| p[i] == term[0])
        .filter_map(|i| greedy(term, p, i, |_| {}))
        .max()
}

/// The char indexes of `text` that the terms of `query` match, case ignored, sorted: for
/// each term the letters of its best-scoring place, to mark what a fuzzy filter matched.
pub fn positions(query: &str, text: &str) -> Vec<usize> {
    // Char by char, so an index here is an index into `text`'s chars.
    let fold = |c: char| c.to_lowercase().next().unwrap_or(c);
    let p: Vec<char> = text.chars().map(fold).collect();
    let mut out = Vec::new();
    for term in query.split_whitespace() {
        let t: Vec<char> = term.chars().map(fold).collect();
        // The first place wins a tie, as it reads first.
        let best = (0..p.len())
            .filter(|&i| p[i] == t[0])
            .filter_map(|i| greedy(&t, &p, i, |_| {}).map(|s| (s, std::cmp::Reverse(i))))
            .max();
        if let Some((_, std::cmp::Reverse(start))) = best {
            greedy(&t, &p, start, |i| out.push(i));
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// How well `query` matches `path`, case ignored; `None` when it does not. Each
/// space-separated term must match as a subsequence. Higher is better: runs of letters,
/// starts of words and matches in the file name count most, and a shorter path wins a tie.
pub fn score(query: &str, path: &str) -> Option<i64> {
    let p: Vec<char> = path.to_lowercase().chars().collect();
    let name_start = p.iter().rposition(|c| *c == '/').map_or(0, |i| i + 1);
    let mut total = 0;
    for term in query.to_lowercase().split_whitespace() {
        let t: Vec<char> = term.chars().collect();
        let whole = term_score(&t, &p)?;
        let name = &p[name_start..];
        let bonus = if name.windows(t.len()).any(|w| w == t.as_slice()) { IN_NAME } else { IN_NAME_SCATTERED };
        let in_name = term_score(&t, name).map(|s| s + bonus);
        total += whole.max(in_name.unwrap_or(0));
    }
    Some(total * 100 - p.len() as i64)
}

/// Indexes of `files` that match `query`, best first, at most `MAX_HITS`.
pub fn search(files: &[String], query: &str) -> Vec<usize> {
    let mut hits: Vec<(i64, usize)> = files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| score(query, f).map(|s| (s, i)))
        .collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().take(MAX_HITS).map(|(_, i)| i).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(t: &Tree) -> Vec<String> {
        t.rows
            .iter()
            .map(|n| format!("{}{}", "  ".repeat(n.depth), n.name))
            .collect()
    }

    #[test]
    fn tree_lists_dirs_first_toggles_reveals_and_marks_ignored() {
        let dir = std::env::temp_dir().join(format!("moater-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in [
            "b.txt",
            "A.md",
            "src/main.rs",
            "src/ui/draw.rs",
            "target/out.bin",
        ] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();

        let mut t = Tree::load(dir.clone());
        assert_eq!(
            names(&t),
            [".git", "src", "target", ".gitignore", "A.md", "b.txt"]
        );
        let ignored: Vec<&str> = t
            .rows
            .iter()
            .filter(|n| n.ignored)
            .map(|n| n.name.as_str())
            .collect();
        assert_eq!(ignored, [".git", "target"]);

        let i = t.reveal(Path::new("src/ui/draw.rs")).unwrap();
        assert_eq!(t.rows[i].name, "draw.rs");
        assert_eq!(names(&t)[1..5], ["src", "  ui", "    draw.rs", "  main.rs"]);
        assert_eq!(t.parent(i), Some(2));

        std::fs::write(dir.join("src/new.rs"), "x").unwrap();
        t.reload();
        assert!(names(&t).contains(&"  new.rs".to_string()));
        assert!(names(&t).contains(&"    draw.rs".to_string()));

        t.toggle(1);
        assert_eq!(names(&t)[1..3], ["src", "target"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reopening_saved_folders_checks_ignores_once_and_marks_the_ignored_files() {
        let dir = std::env::temp_dir().join(format!("moater-reopen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in ["a/b/c/keep.rs", "a/b/c/skip.log", "a/b/x.log", "d/y.rs"] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        Command::new("git").args(["init", "-q"]).current_dir(&dir).status().unwrap();
        let mut t = Tree::load(dir.clone());
        CHECKS.with(|c| c.set(0));
        // A saved session opens many folders at once: each must not start its own git.
        t.open_dirs_again(&["a", "a/b", "a/b/c", "d"].map(PathBuf::from));
        assert_eq!(CHECKS.with(std::cell::Cell::get), 1);
        let ignored: Vec<&str> = t.rows.iter().filter(|n| n.ignored).map(|n| n.name.as_str()).collect();
        assert_eq!(ignored, [".git", "skip.log", "x.log"]);
        assert_eq!(t.open_dirs(), ["a", "a/b", "a/b/c", "d"].map(PathBuf::from));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tracked_file_that_a_pattern_matches_is_not_ignored() {
        let dir = std::env::temp_dir().join(format!("moater-tracked-ignored-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in ["keep.log", "skip.log", "sub/kept.log", "sub/other.log", "sub/[x].log"] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "x").unwrap();
        }
        let git = |args: &[&str]| Command::new("git").args(args).current_dir(&dir).status().unwrap();
        git(&["init", "-q"]);
        // Added before the pattern, or with -f: tracked, so git does not ignore them.
        git(&["add", "keep.log", "sub/kept.log", "sub/[[]x].log"]);
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        let mut t = Tree::load(dir.clone());
        t.open_dirs_again(&[PathBuf::from("sub")]);
        let ignored: Vec<&str> = t.rows.iter().filter(|n| n.ignored).map(|n| n.name.as_str()).collect();
        assert_eq!(ignored, [".git", "other.log", "skip.log"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_of_many_ignored_files_opens_without_hanging() {
        // More ignored paths than a pipe holds (64 KiB): git must be read while it is fed.
        const FILES: usize = 4000;
        let dir = std::env::temp_dir().join(format!("moater-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        for i in 0..FILES {
            std::fs::write(logs.join(format!("{i:0>40}.log")), "").unwrap();
        }
        std::fs::write(dir.join(".gitignore"), "*.log\n").unwrap();
        Command::new("git").args(["init", "-q"]).current_dir(&dir).status().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let root = dir.clone();
        std::thread::spawn(move || {
            let mut t = Tree::load(root);
            let i = t.rows.iter().position(|n| n.name == "logs").unwrap();
            t.toggle(i);
            let _ = tx.send(t.rows.iter().filter(|n| n.ignored && n.name.ends_with(".log")).count());
        });
        let ignored = rx.recv_timeout(std::time::Duration::from_secs(30));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(ignored, Ok(FILES), "opening the folder hung or missed ignored files");
    }

    #[test]
    fn positions_mark_the_best_place_of_each_term() {
        // "fit" scores best as the run in `fit.py`, not as scattered letters before it.
        assert_eq!(positions("fit", "Fixtures/fit.py"), [9, 10, 11]);
        assert_eq!(positions("FE wt", "feat wt"), [0, 1, 5, 6]);
        assert!(positions("zz", "feat").is_empty());
        assert!(positions("", "feat").is_empty());
    }

    #[test]
    fn search_prefers_name_matches_word_starts_and_short_paths() {
        let files: Vec<String> = [
            "lab_research/agentic_sft/training/fit.py",
            "fixtures/item.py",
            "docs/fitness/plan.py",
            "src/fit.py",
            "README.md",
            "infra/host/_modules/2-platform-services/software-factory-iam.tf",
            "research/agentic_sft/x.py",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let found = |q: &str| {
            search(&files, q)
                .into_iter()
                .map(|i| files[i].as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            found("fit.py")[..2],
            ["src/fit.py", "lab_research/agentic_sft/training/fit.py"]
        );
        assert_eq!(
            found("sft fit")[0],
            "lab_research/agentic_sft/training/fit.py"
        );
        assert_eq!(found("readme"), ["README.md"]);
        assert!(found("zzz").is_empty());
    }
}
