//! Parse unified diff text into display lines with old and new line numbers.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Meta,
    Hunk,
    Context,
    Add,
    Del,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub kind: Kind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
}

/// A whole file as numbered context lines, so the diff view can show it unchanged.
/// A NUL byte marks a binary file, which is refused.
pub fn file_lines(bytes: &[u8]) -> Result<Vec<Line>, String> {
    if bytes.contains(&0) {
        return Err("binary file".into());
    }
    Ok(String::from_utf8_lossy(bytes)
        .lines()
        .zip(1..)
        .map(|(text, n)| Line {
            kind: Kind::Context,
            old: None,
            new: Some(n),
            text: text.to_string(),
        })
        .collect())
}

/// File header lines that only repeat what the title row already shows.
const HIDDEN_HEADERS: [&str; 4] = ["diff --git ", "index ", "--- ", "+++ "];

pub fn parse(text: &str) -> Vec<Line> {
    let mut out = Vec::new();
    let (mut old, mut new) = (0u32, 0u32);
    let mut in_header = true;
    for raw in text.lines() {
        if raw.starts_with("diff --git ") {
            in_header = true;
            continue;
        }
        if let Some(rest) = raw.strip_prefix("@@") {
            in_header = false;
            if let Some((o, n)) = hunk_starts(rest) {
                (old, new) = (o, n);
            }
            out.push(line(Kind::Hunk, None, None, raw));
            continue;
        }
        if in_header {
            if !HIDDEN_HEADERS.iter().any(|h| raw.starts_with(h)) {
                out.push(line(Kind::Meta, None, None, raw));
            }
            continue;
        }
        match raw.as_bytes().first() {
            Some(b'+') => {
                out.push(line(Kind::Add, None, Some(new), &raw[1..]));
                new += 1;
            }
            Some(b'-') => {
                out.push(line(Kind::Del, Some(old), None, &raw[1..]));
                old += 1;
            }
            Some(b'\\') => out.push(line(Kind::Meta, None, None, raw)),
            // A context line; some tools strip the leading space of an empty one.
            _ => {
                let text = raw.strip_prefix(' ').unwrap_or(raw);
                out.push(line(Kind::Context, Some(old), Some(new), text));
                old += 1;
                new += 1;
            }
        }
    }
    out
}

/// Indexes of the hunk header lines, for next/previous hunk jumps.
pub fn hunk_indices(lines: &[Line]) -> Vec<usize> {
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.kind == Kind::Hunk)
        .map(|(i, _)| i)
        .collect()
}

fn line(kind: Kind, old: Option<u32>, new: Option<u32>, text: &str) -> Line {
    Line {
        kind,
        old,
        new,
        text: text.to_string(),
    }
}

/// Start lines from the part after `@@`, e.g. ` -7,6 +7,8 @@ fn x`.
fn hunk_starts(rest: &str) -> Option<(u32, u32)> {
    let mut tokens = rest.split_whitespace();
    let start = |t: &str, sign: char| -> Option<u32> {
        t.strip_prefix(sign)?.split(',').next()?.parse().ok()
    };
    let old = start(tokens.next()?, '-')?;
    let new = start(tokens.next()?, '+')?;
    Some((old, new))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_lines_numbers_text_and_refuses_binary() {
        let lines = file_lines(b"a\n\nc").unwrap();
        let numbered: Vec<_> = lines.iter().map(|l| (l.new, l.text.as_str())).collect();
        assert_eq!(numbered, [(Some(1), "a"), (Some(2), ""), (Some(3), "c")]);
        assert!(
            lines
                .iter()
                .all(|l| l.kind == Kind::Context && l.old.is_none())
        );
        assert!(file_lines(b"x\0y").is_err());
    }

    const SAMPLE: &str = "\
diff --git a/f.rs b/f.rs
index 1111111..2222222 100644
--- a/f.rs
+++ b/f.rs
@@ -7,3 +7,4 @@ fn main() {
 keep
-old
+new
+added
 tail
\\ No newline at end of file
";

    #[test]
    fn numbers_and_kinds() {
        let lines = parse(SAMPLE);
        let kinds: Vec<_> = lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            [
                Kind::Hunk,
                Kind::Context,
                Kind::Del,
                Kind::Add,
                Kind::Add,
                Kind::Context,
                Kind::Meta
            ]
        );
        assert_eq!((lines[1].old, lines[1].new), (Some(7), Some(7)));
        assert_eq!((lines[2].old, lines[2].text.as_str()), (Some(8), "old"));
        assert_eq!((lines[3].new, lines[4].new), (Some(8), Some(9)));
        assert_eq!((lines[5].old, lines[5].new), (Some(9), Some(10)));
        assert_eq!(hunk_indices(&lines), [0]);
    }

    #[test]
    fn header_meta_lines_stay_and_file_headers_hide() {
        let text = "diff --git a/x b/x\nnew file mode 100644\nindex 0000000..1\n--- /dev/null\n+++ b/x\n@@ -0,0 +1 @@\n+a\n";
        let lines = parse(text);
        assert_eq!(lines[0].text, "new file mode 100644");
        assert_eq!(lines[2].new, Some(1));
    }

    #[test]
    fn a_deleted_line_that_looks_like_a_header_stays_a_deletion() {
        let lines = parse("@@ -1 +0,0 @@\n--- not a header\n");
        assert_eq!(
            (lines[1].kind, lines[1].text.as_str()),
            (Kind::Del, "-- not a header")
        );
    }
}
