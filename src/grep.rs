//! The text mode of the tree search: `git grep` for a plain text, in a thread, with the
//! trailing glob words of the query as the files to look in.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};

/// Most result lines one search keeps; more is cut and said so.
pub const MAX_TEXT_HITS: usize = 500;
/// Most chars of a result line kept: wider than any panel, and a minified file's
/// megabyte-long line is not kept whole for each of its hits.
pub const MAX_HIT_CHARS: usize = 512;

/// A text query: the literal text and the pathspecs that limit the files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub specs: Vec<String>,
}

/// A word that names files rather than text: it has a glob char or ends with `/`.
fn is_spec(word: &str) -> bool {
    word.contains(['*', '?']) || word.ends_with('/')
}

/// Split `query` into the text and the trailing glob words: `fn main *.rs` looks for
/// "fn main" in `*.rs` files. Words before the last plain word are text even when they
/// look like globs, so a text can hold a `*`.
pub fn parse(query: &str) -> Query {
    let words: Vec<&str> = query.split_whitespace().collect();
    let text_end = words.iter().rposition(|w| !is_spec(w)).map_or(0, |i| i + 1);
    Query {
        text: words[..text_end].join(" "),
        specs: words[text_end..].iter().map(|w| w.to_string()).collect(),
    }
}

/// True when the search ignores case: the text has no upper-case letter (smart case).
pub fn ignore_case(text: &str) -> bool {
    !text.chars().any(char::is_uppercase)
}

/// The `git` arguments for `q`, one argv item each: no shell ever reads them. A glob
/// without a `/` matches in every folder, as `*.rs` means any Rust file. `--untracked`
/// searches new files too, as the file search lists them; .gitignore still applies.
pub fn argv(q: &Query) -> Vec<String> {
    let mut args: Vec<String> = ["grep", "--untracked", "-z", "-n", "-I", "--fixed-strings", "--no-color"]
        .map(String::from)
        .to_vec();
    if ignore_case(&q.text) {
        args.push("-i".into());
    }
    args.extend(["-e".to_string(), q.text.clone(), "--".to_string()]);
    for s in &q.specs {
        let glob = if s.contains('/') {
            s.clone()
        } else {
            format!("**/{s}")
        };
        args.push(format!(":(glob){glob}"));
    }
    args
}

/// One result line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Relative to the repo root.
    pub path: String,
    /// 1-based.
    pub line: u32,
    /// The line, trimmed and without control chars.
    pub text: String,
}

/// One line of `git grep -z -n`: path, NUL, line number, NUL, text. The NULs keep a path
/// with a `:` in it whole.
pub fn parse_hit(raw: &str) -> Option<Hit> {
    let mut parts = raw.splitn(3, '\0');
    let path = parts.next()?.to_string();
    let line = parts.next()?.parse().ok()?;
    let text = parts
        .next()?
        .trim_start()
        .chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control())
        .take(MAX_HIT_CHARS)
        .collect::<String>()
        .trim()
        .to_string();
    Some(Hit { path, line, text })
}

/// Start `git grep` for `q` in `root`; its output comes on the child's stdout, for `read`.
/// The caller owns the child, so it can stop a search that a newer one replaced.
pub fn spawn(root: &Path, q: &Query) -> Result<Child, String> {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(argv(q))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run git grep: {e}"))
}

/// Read the hits from a `git grep` output: at most `MAX_TEXT_HITS`, and whether more were
/// cut. When it stops early, dropping `out` ends git at its next write.
pub fn read(out: impl Read) -> (Vec<Hit>, bool) {
    let mut hits = Vec::new();
    for line in BufReader::new(out).split(b'\n') {
        let Ok(line) = line else { break };
        if hits.len() == MAX_TEXT_HITS {
            return (hits, true);
        }
        if let Some(h) = parse_hit(&String::from_utf8_lossy(&line)) {
            hits.push(h);
        }
    }
    (hits, false)
}

/// Stop a search and reap its process. It may have ended already; that is no error.
pub fn stop(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Run the search in `root` to its end: the hits, at most `MAX_TEXT_HITS`, and whether
/// more were cut. An empty text finds nothing.
#[cfg(test)]
pub fn run(root: &Path, q: &Query) -> Result<(Vec<Hit>, bool), String> {
    if q.text.is_empty() {
        return Ok((Vec::new(), false));
    }
    let mut child = spawn(root, q)?;
    let out = child.stdout.take().ok_or("git grep: no output")?;
    let found = read(out);
    stop(child);
    Ok(found)
}

/// One row of the result tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub depth: usize,
    pub kind: RowKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowKind {
    /// A folder that holds matches, with `/` at the end; a chain of folders that each hold
    /// only one folder is one row, `a/b/`.
    Dir(String),
    /// A file with matches: its path from the root, its name, the index of its first hit,
    /// how many it has, and whether its matches show under it.
    File {
        path: String,
        name: String,
        first: usize,
        count: usize,
        open: bool,
    },
    /// One match of an open file: an index into the hits.
    Match(usize),
}

/// A folder of the tree being built: its folders by name and its files by path.
#[derive(Default)]
struct Node {
    dirs: BTreeMap<String, Node>,
    files: BTreeMap<String, Vec<usize>>,
}

/// The hits as a tree, like the file tree: folders first, then files, each by name. The
/// files whose paths are in `open` list their matches under them.
pub fn tree_rows(hits: &[Hit], open: &HashSet<String>) -> Vec<Row> {
    let mut top = Node::default();
    for (i, h) in hits.iter().enumerate() {
        let mut node = &mut top;
        let mut parts: Vec<&str> = h.path.split('/').collect();
        parts.pop();
        for part in parts {
            node = node.dirs.entry(part.to_string()).or_default();
        }
        node.files.entry(h.path.clone()).or_default().push(i);
    }
    let mut rows = Vec::new();
    walk(&top, 0, open, &mut rows);
    rows
}

fn walk(node: &Node, depth: usize, open: &HashSet<String>, rows: &mut Vec<Row>) {
    for (name, mut dir) in &node.dirs {
        let mut name = format!("{name}/");
        while dir.files.is_empty() && dir.dirs.len() == 1 {
            let (child, next) = dir.dirs.iter().next().expect("one folder");
            name.push_str(&format!("{child}/"));
            dir = next;
        }
        rows.push(Row {
            depth,
            kind: RowKind::Dir(name),
        });
        walk(dir, depth + 1, open, rows);
    }
    for (path, ids) in &node.files {
        let is_open = open.contains(path);
        rows.push(Row {
            depth,
            kind: RowKind::File {
                path: path.clone(),
                name: path.rsplit('/').next().unwrap_or(path).to_string(),
                first: ids[0],
                count: ids.len(),
                open: is_open,
            },
        });
        if is_open {
            rows.extend(ids.iter().map(|&i| Row {
                depth: depth + 1,
                kind: RowKind::Match(i),
            }));
        }
    }
}

/// Finds a literal text in lines, for the highlight. It is made once per search or frame
/// and used on many lines, so the text is lower-cased once and no line costs an allocation
/// per char position.
pub struct Matcher {
    text: String,
    /// `text` lower-cased, when case is ignored.
    lower: Option<String>,
    /// Chars in `text`: a match covers as many chars of the line.
    chars: usize,
}

impl Matcher {
    /// A matcher with smart case, as git grep searched: no capital letter ignores case.
    pub fn new(text: &str) -> Self {
        Self::with_fold(text, ignore_case(text))
    }

    pub fn with_fold(text: &str, fold: bool) -> Self {
        Self {
            text: text.to_string(),
            lower: fold.then(|| text.to_lowercase()),
            chars: text.chars().count(),
        }
    }

    /// Byte ranges of the text in `line`, left to right, not overlapping.
    pub fn ranges(&self, line: &str) -> Vec<(usize, usize)> {
        if self.text.is_empty() {
            return Vec::new();
        }
        let Some(lower) = &self.lower else {
            return line.match_indices(self.text.as_str()).map(|(i, m)| (i, i + m.len())).collect();
        };
        if line.is_ascii() && lower.is_ascii() {
            return ascii_ranges(line.as_bytes(), lower.as_bytes());
        }
        // Lower-casing can change byte lengths and char counts, so a candidate is the next
        // `chars` chars of the line, compared folded char by char.
        let mut out = Vec::new();
        let mut i = 0;
        while i < line.len() {
            let window = &line[i..];
            let mut ends = window.char_indices().map(|(j, _)| j).chain(std::iter::once(window.len()));
            let Some(end) = ends.nth(self.chars) else { break };
            if window[..end].chars().flat_map(char::to_lowercase).eq(lower.chars()) {
                out.push((i, i + end));
                i += end;
            } else {
                i += window.chars().next().map_or(1, char::len_utf8);
            }
        }
        out
    }
}

/// `Matcher::ranges` of a lower-case ASCII text in an ASCII line: one byte is one char,
/// so the bytes compare directly. A non-ASCII line can fold into ASCII (the Kelvin sign
/// into `k`) and takes the char path.
fn ascii_ranges(line: &[u8], lower: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + lower.len() <= line.len() {
        if line[i..i + lower.len()].eq_ignore_ascii_case(lower) {
            out.push((i, i + lower.len()));
            i += lower.len();
        } else {
            i += 1;
        }
    }
    out
}

/// Byte ranges of `text` in `line`, case folded when `fold`, for the highlight.
#[cfg(test)]
pub fn match_ranges(line: &str, text: &str, fold: bool) -> Vec<(usize, usize)> {
    Matcher::with_fold(text, fold).ranges(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(path: &str, line: u32) -> Hit {
        Hit {
            path: path.into(),
            line,
            text: format!("t{line}"),
        }
    }

    /// Rows as text: indent, then `dir/`, `file (n)` with `+` when open, or `:line`.
    fn shown(hits: &[Hit], open: &[&str]) -> Vec<String> {
        let open: HashSet<String> = open.iter().map(|s| s.to_string()).collect();
        tree_rows(hits, &open)
            .iter()
            .map(|r| {
                let pad = "  ".repeat(r.depth);
                match &r.kind {
                    RowKind::Dir(name) => format!("{pad}{name}"),
                    RowKind::File {
                        name, count, open, ..
                    } => format!("{pad}{name} ({count}){}", if *open { "+" } else { "" }),
                    RowKind::Match(i) => format!("{pad}:{}", hits[*i].line),
                }
            })
            .collect()
    }

    #[test]
    fn hits_become_a_tree_of_folders_files_and_open_matches() {
        let hits = [
            hit("z.rs", 1),
            hit("src/a/b/deep.rs", 4),
            hit("src/main.rs", 2),
            hit("src/main.rs", 9),
            hit("a:b.md", 3),
            hit("src/lib/x.rs", 5),
        ];
        assert_eq!(
            shown(&hits, &[]),
            [
                "src/",
                "  a/b/",
                "    deep.rs (1)",
                "  lib/",
                "    x.rs (1)",
                "  main.rs (2)",
                "a:b.md (1)",
                "z.rs (1)",
            ]
        );
        assert_eq!(
            shown(&hits, &["src/main.rs"])[5..8],
            ["  main.rs (2)+", "    :2", "    :9"]
        );
        // A file's first match is the one it shows beside its name.
        let rows = tree_rows(&hits, &HashSet::new());
        let RowKind::File { path, first, .. } = &rows[5].kind else {
            panic!("a file row")
        };
        assert_eq!((path.as_str(), hits[*first].line), ("src/main.rs", 2));
    }

    #[test]
    fn a_single_folder_chain_at_the_top_is_one_row() {
        let hits = [hit("one/two/three/f.rs", 1), hit("one/two/three/g.rs", 2)];
        assert_eq!(
            shown(&hits, &[]),
            ["one/two/three/", "  f.rs (1)", "  g.rs (1)"]
        );
    }

    fn q(text: &str, specs: &[&str]) -> Query {
        Query {
            text: text.into(),
            specs: specs.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn trailing_globs_are_pathspecs_and_the_rest_is_the_text() {
        assert_eq!(parse("fn main *.rs"), q("fn main", &["*.rs"]));
        assert_eq!(parse("  fn   main  "), q("fn main", &[]));
        assert_eq!(parse("todo src/ *.t?"), q("todo", &["src/", "*.t?"]));
        // A glob before a plain word is text.
        assert_eq!(parse("a * b"), q("a * b", &[]));
        assert_eq!(parse("*.rs"), q("", &["*.rs"]));
    }

    #[test]
    fn the_argv_is_fixed_text_with_smart_case_and_glob_pathspecs() {
        let args = argv(&q("fn main", &["*.rs", "src/", "docs/*.md"]));
        assert_eq!(
            args,
            [
                "grep",
                "--untracked",
                "-z",
                "-n",
                "-I",
                "--fixed-strings",
                "--no-color",
                "-i",
                "-e",
                "fn main",
                "--",
                ":(glob)**/*.rs",
                ":(glob)src/",
                ":(glob)docs/*.md",
            ]
        );
        assert!(!argv(&q("Main", &[])).contains(&"-i".to_string()));
        // A text that starts with a dash stays a text, after -e.
        let args = argv(&q("-x", &[]));
        let e = args.iter().position(|a| a == "-e").unwrap();
        assert_eq!(args[e + 1], "-x");
    }

    #[test]
    fn a_result_line_keeps_a_path_with_colons_and_cleans_the_text() {
        assert_eq!(
            parse_hit("a:b.rs\u{0}12\u{0}\t  let x = 1;\u{7} "),
            Some(Hit {
                path: "a:b.rs".into(),
                line: 12,
                text: "let x = 1;".into()
            })
        );
        assert_eq!(parse_hit("no nul here"), None);
    }

    #[test]
    fn a_new_untracked_file_is_searched_but_an_ignored_one_is_not() {
        let dir = std::env::temp_dir().join(format!("moater-grep-untracked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| assert!(Command::new("git").arg("-C").arg(&dir).args(args).status().unwrap().success());
        git(&["init", "-q"]);
        std::fs::write(dir.join("tracked.txt"), "needle\n").unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored.txt\n").unwrap();
        git(&["add", "-A"]);
        std::fs::write(dir.join("new.txt"), "needle\n").unwrap();
        std::fs::write(dir.join("ignored.txt"), "needle\n").unwrap();
        let (hits, _) = run(&dir, &parse("needle")).unwrap();
        let mut paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["new.txt", "tracked.txt"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_long_line_is_cut_while_it_is_parsed() {
        let long = "x".repeat(MAX_HIT_CHARS * 20);
        let h = parse_hit(&format!("f\u{0}1\u{0}   {long}")).unwrap();
        assert_eq!(h.text.chars().count(), MAX_HIT_CHARS);
    }

    /// The first version of `match_ranges`: one lower-cased String per char position. The
    /// fast one must give the same ranges.
    fn reference_ranges(line: &str, text: &str, fold: bool) -> Vec<(usize, usize)> {
        let starts: Vec<usize> = line.char_indices().map(|(i, _)| i).collect();
        let n = text.chars().count();
        let same = |a: &str| if fold { a.to_lowercase() == text.to_lowercase() } else { a == text };
        let (mut out, mut k) = (Vec::new(), 0);
        while k + n <= starts.len() {
            let end = starts.get(k + n).copied().unwrap_or(line.len());
            if same(&line[starts[k]..end]) {
                out.push((starts[k], end));
                k += n;
            } else {
                k += 1;
            }
        }
        out
    }

    #[test]
    fn the_matcher_finds_what_the_first_version_found() {
        let lines = ["Fn main fn", "é fn É", "aaaa", "\u{212A}ey KEY", "ab\u{0130}", "ÉÉé", "xİx i̇", "İ", "ß SS ss", "", "fnfnfn", "日本語 fn 日本"];
        let texts = ["fn", "é", "aa", "key", "ab", "Éé", "i̇", "İ", "ss", "a", "fnfn", "本語 f", "x"];
        for line in lines {
            for text in texts {
                for fold in [true, false] {
                    assert_eq!(Matcher::with_fold(text, fold).ranges(line), reference_ranges(line, text, fold), "{line:?} {text:?} {fold}");
                }
            }
        }
        assert!(Matcher::new("").ranges("abc").is_empty());
        // Smart case: a capital letter makes the text match its case only.
        assert_eq!(Matcher::new("Fn").ranges("fn Fn"), [(3, 5)]);
    }

    #[test]
    fn matches_are_found_with_and_without_case() {
        assert_eq!(match_ranges("Fn main fn", "fn", true), [(0, 2), (8, 10)]);
        assert_eq!(match_ranges("Fn main fn", "fn", false), [(8, 10)]);
        assert_eq!(match_ranges("é fn", "fn", true), [(3, 5)]);
    }

    #[test]
    fn a_real_repo_is_searched_with_case_globs_and_a_cap() {
        let dir = std::env::temp_dir().join(format!("moater-grep-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/x")).unwrap();
        std::fs::write(dir.join("src/x/a.rs"), "fn main() {}\nFN MAIN\n").unwrap();
        std::fs::write(dir.join("b:c.md"), "fn main\n").unwrap();
        let many: String = (0..MAX_TEXT_HITS + 5).map(|_| "hit\n").collect();
        std::fs::write(dir.join("many.txt"), many).unwrap();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(&dir)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        let (hits, capped) = run(&dir, &parse("fn main *.rs")).unwrap();
        let found: Vec<_> = hits.iter().map(|h| (h.path.as_str(), h.line)).collect();
        assert_eq!(found, [("src/x/a.rs", 1), ("src/x/a.rs", 2)]);
        assert!(!capped);
        let (hits, _) = run(&dir, &parse("fn main")).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().any(|h| h.path == "b:c.md"));
        let (hits, _) = run(&dir, &parse("FN MAIN")).unwrap();
        assert_eq!(hits.len(), 1, "upper case matches its case only");
        let (hits, capped) = run(&dir, &parse("hit")).unwrap();
        assert_eq!(hits.len(), MAX_TEXT_HITS);
        assert!(capped);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
