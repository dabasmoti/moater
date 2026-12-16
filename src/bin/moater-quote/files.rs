//! File paths in agent output: find the words that look like paths, newest first.
//! Which of them exist is decided by the caller, against the pane's directory.

/// Chars that end a path word, besides whitespace.
const DELIMITERS: &[char] = &[
    '(', ')', '[', ']', '{', '}', '<', '>', '"', '\'', '`', ',', ';', '|',
];
/// Chars dropped from the end of a word: sentence punctuation after a path.
const TRAILING: &[char] = &['.', ',', ':', ';', '!', '?'];
/// Longest extension a bare `name.ext` word may have to count as a file name.
const MAX_EXT: usize = 8;

/// A path as written in the output, with the line number after it (`src/a.rs:42`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub path: String,
    pub line: Option<u32>,
}

fn words(line: &str) -> Vec<&str> {
    line.split(|c: char| c.is_whitespace() || DELIMITERS.contains(&c))
        .filter(|w| !w.is_empty())
        .collect()
}

/// `path:line` or `path:line:column` as the path and the line.
fn split_line(word: &str) -> (&str, Option<u32>) {
    let num = |s: &str| s.parse::<u32>().ok();
    let Some((head, last)) = word.rsplit_once(':').filter(|(_, n)| num(n).is_some()) else {
        return (word, None);
    };
    match head.rsplit_once(':').filter(|(_, n)| num(n).is_some()) {
        Some((path, line)) => (path, num(line)),
        None => (head, num(last)),
    }
}

/// `word` as a path candidate, or `None` when it does not look like a path.
pub fn parse(word: &str) -> Option<Candidate> {
    let word = word.trim_start_matches('@').trim_end_matches(TRAILING);
    if word.contains("://") {
        return None;
    }
    let (path, line) = split_line(word);
    let looks_like_path = path.contains('/') && path.chars().any(|c| c.is_alphanumeric());
    let looks_like_file = path.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=MAX_EXT).contains(&ext.len())
            && ext.chars().all(|c| c.is_ascii_alphanumeric())
            && ext.chars().any(|c| c.is_ascii_alphabetic())
    });
    (looks_like_path || looks_like_file).then(|| Candidate {
        path: path.to_string(),
        line,
    })
}

/// Path candidates in `lines`, newest (lowest on screen) line first and in reading order
/// inside a line, each path once. A word at
/// the end of a line is also tried joined with the first word of the next line, because
/// the agent's output wraps long paths.
pub fn candidates(lines: &[String]) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let mut push = |c: Candidate| {
        if !out.iter().any(|o| o.path == c.path) {
            out.push(c);
        }
    };
    for (i, line) in lines.iter().enumerate().rev() {
        let ws = words(line);
        let next_first = lines.get(i + 1).and_then(|n| words(n).first().copied());
        // Only a word that runs to the end of the line can continue on the next one.
        let runs_to_end = ws.last().is_some_and(|w| line.trim_end().ends_with(w));
        if let (Some(last), Some(next), true) = (ws.last(), next_first, runs_to_end)
            && let Some(c) = parse(&format!("{last}{next}"))
        {
            push(c);
        }
        for w in &ws {
            if let Some(c) = parse(w) {
                push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(path: &str, line: Option<u32>) -> Option<Candidate> {
        Some(Candidate {
            path: path.into(),
            line,
        })
    }

    #[test]
    fn parse_paths_lines_and_punctuation() {
        assert_eq!(parse("src/app.rs:42:7,"), c("src/app.rs", Some(42)));
        assert_eq!(parse("Cargo.toml."), c("Cargo.toml", None));
        assert_eq!(parse("@/abs/dir/file.py:3"), c("/abs/dir/file.py", Some(3)));
        assert_eq!(parse("training/hf"), c("training/hf", None));
        assert_eq!(parse("https://x.com/a.html"), None);
        assert_eq!(parse("3.14"), None);
        assert_eq!(parse("word"), None);
        assert_eq!(parse("/"), None);
    }

    #[test]
    fn candidates_newest_first_once_and_joined_across_wrap() {
        let lines: Vec<String> = [
            "edit src/a.rs and (README.md)",
            "now /long/path/to/fi",
            "le.rs then src/a.rs:9",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let paths: Vec<String> = candidates(&lines).into_iter().map(|c| c.path).collect();
        // Lines from the bottom up; inside a line, in reading order.
        assert_eq!(
            paths,
            ["le.rs", "src/a.rs", "/long/path/to/file.rs", "/long/path/to/fi", "README.md"]
        );
    }
}
