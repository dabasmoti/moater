//! A small syntax highlighter for the file view: comments, strings, numbers, keywords,
//! types and keys. It works line by line with a little state for block comments and
//! Python triple-quoted strings. It is not a parser, so rare cases get a wrong colour;
//! it never changes the text.

use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Python,
    Script,
    Shell,
    Yaml,
    Toml,
    Json,
    Markdown,
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tok {
    Plain,
    Comment,
    Str,
    Number,
    Keyword,
    Type,
    /// A YAML, TOML or JSON key, a TOML section, a Markdown heading.
    Key,
}

/// What an unfinished construct carries into the next line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum State {
    #[default]
    Normal,
    BlockComment,
    /// Inside a Python string opened with this triple quote char.
    Triple(char),
    /// Inside a Markdown ``` fence.
    Fence,
}

const RUST_KW: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern",
    "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while",
];
const PYTHON_KW: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class", "continue",
    "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if", "import",
    "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "self", "try",
    "while", "with", "yield",
];
const SCRIPT_KW: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "null",
    "of",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "yield",
];
const SHELL_KW: &[&str] = &[
    "case", "do", "done", "elif", "else", "esac", "exec", "exit", "export", "fi", "for",
    "function", "if", "in", "local", "return", "set", "then", "while",
];
const VALUE_KW: &[&str] = &["true", "false", "null", "yes", "no", "on", "off", "~"];

pub fn lang_for(path: &Path) -> Lang {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "rs" => Lang::Rust,
        "py" | "pyi" => Lang::Python,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => Lang::Script,
        "sh" | "bash" | "zsh" | "fish" => Lang::Shell,
        "yaml" | "yml" => Lang::Yaml,
        "toml" | "lock" if name != "package-lock.json" => Lang::Toml,
        "json" | "jsonc" | "jsonl" => Lang::Json,
        "md" | "mdx" | "markdown" => Lang::Markdown,
        _ if name == "Dockerfile" || name.starts_with(".env") => Lang::Shell,
        _ => Lang::Plain,
    }
}

/// `line` cut into coloured pieces that join back to exactly `line`.
pub fn line(lang: Lang, line: &str, state: &mut State) -> Vec<(String, Tok)> {
    let chars: Vec<char> = line.chars().collect();
    let mut out = Pieces::default();
    match lang {
        Lang::Plain => out.push(line, Tok::Plain),
        Lang::Markdown => markdown(&chars, state, &mut out),
        Lang::Yaml | Lang::Toml => keyed(lang, &chars, &mut out),
        _ => code(lang, &chars, state, &mut out),
    }
    out.0
}

#[derive(Default)]
struct Pieces(Vec<(String, Tok)>);

impl Pieces {
    /// Add text, merged into the last piece when the colour is the same.
    fn push(&mut self, text: &str, tok: Tok) {
        if text.is_empty() {
            return;
        }
        match self.0.last_mut() {
            Some((t, k)) if *k == tok => t.push_str(text),
            _ => self.0.push((text.to_string(), tok)),
        }
    }

    fn chars(&mut self, chars: &[char], tok: Tok) {
        self.push(&chars.iter().collect::<String>(), tok);
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn starts(chars: &[char], i: usize, s: &str) -> bool {
    s.chars()
        .enumerate()
        .all(|(k, c)| chars.get(i + k) == Some(&c))
}

/// End (exclusive) of a string that opens at `i` with `q`, honouring backslash escapes;
/// the line end when it does not close.
fn string_end(chars: &[char], i: usize, q: char) -> usize {
    let mut j = i + 1;
    while j < chars.len() {
        match chars[j] {
            '\\' => j += 2,
            c if c == q => return j + 1,
            _ => j += 1,
        }
    }
    chars.len()
}

/// Rust, Python, JS/TS, shell and JSON: comments, strings, numbers, words.
fn code(lang: Lang, chars: &[char], state: &mut State, out: &mut Pieces) {
    let line_comment: &[&str] = match lang {
        Lang::Rust | Lang::Script => &["//"],
        Lang::Python | Lang::Shell => &["#"],
        _ => &[],
    };
    let block = matches!(lang, Lang::Rust | Lang::Script);
    let keywords = match lang {
        Lang::Rust => RUST_KW,
        Lang::Python => PYTHON_KW,
        Lang::Script => SCRIPT_KW,
        Lang::Shell => SHELL_KW,
        _ => VALUE_KW,
    };
    let mut i = 0;
    while i < chars.len() {
        // Carry-over from the line before.
        if *state == State::BlockComment {
            let end = (i..chars.len())
                .find(|&j| starts(chars, j, "*/"))
                .map(|j| j + 2);
            out.chars(&chars[i..end.unwrap_or(chars.len())], Tok::Comment);
            match end {
                Some(e) => (i, *state) = (e, State::Normal),
                None => return,
            }
            continue;
        }
        if let State::Triple(q) = *state {
            let close: String = [q; 3].iter().collect();
            let end = (i..chars.len())
                .find(|&j| starts(chars, j, &close))
                .map(|j| j + 3);
            out.chars(&chars[i..end.unwrap_or(chars.len())], Tok::Str);
            match end {
                Some(e) => (i, *state) = (e, State::Normal),
                None => return,
            }
            continue;
        }
        let c = chars[i];
        let word_start = i == 0 || !is_ident(chars[i - 1]);
        if line_comment.iter().any(|m| starts(chars, i, m))
            && (lang != Lang::Shell || i == 0 || chars[i - 1].is_whitespace())
        {
            out.chars(&chars[i..], Tok::Comment);
            return;
        }
        if block && starts(chars, i, "/*") {
            *state = State::BlockComment;
            out.chars(&chars[i..i + 2], Tok::Comment);
            i += 2;
            continue;
        }
        if lang == Lang::Python && (starts(chars, i, "\"\"\"") || starts(chars, i, "'''")) {
            *state = State::Triple(c);
            out.chars(&chars[i..i + 3], Tok::Str);
            i += 3;
            continue;
        }
        let quote = match c {
            '"' => true,
            '`' => matches!(lang, Lang::Script | Lang::Shell),
            // In Rust a single quote also starts a lifetime: only `'x'` and `'\n'` are chars.
            '\'' if lang == Lang::Rust => {
                chars.get(i + 2) == Some(&'\'') || (chars.get(i + 1) == Some(&'\\'))
            }
            '\'' => lang != Lang::Json,
            _ => false,
        };
        if quote {
            let end = string_end(chars, i, c);
            // A JSON string followed by `:` is a key.
            let rest = chars[end..].iter().find(|c| !c.is_whitespace());
            let tok = if lang == Lang::Json && rest == Some(&':') {
                Tok::Key
            } else {
                Tok::Str
            };
            out.chars(&chars[i..end], tok);
            i = end;
            continue;
        }
        if c.is_ascii_digit() && word_start {
            let end = (i..chars.len())
                .find(|&j| !(is_ident(chars[j]) || chars[j] == '.'))
                .unwrap_or(chars.len());
            out.chars(&chars[i..end], Tok::Number);
            i = end;
            continue;
        }
        if is_ident(c) && word_start {
            let end = (i..chars.len())
                .find(|&j| !is_ident(chars[j]))
                .unwrap_or(chars.len());
            let word: String = chars[i..end].iter().collect();
            let tok = if keywords.contains(&word.as_str()) {
                Tok::Keyword
            } else if matches!(lang, Lang::Rust | Lang::Script | Lang::Python)
                && word.starts_with(|c: char| c.is_ascii_uppercase())
            {
                Tok::Type
            } else {
                Tok::Plain
            };
            out.push(&word, tok);
            i = end;
            continue;
        }
        out.push(&c.to_string(), Tok::Plain);
        i += 1;
    }
}

/// YAML and TOML: `key:` / `key =`, `[section]`, values, comments.
fn keyed(lang: Lang, chars: &[char], out: &mut Pieces) {
    let text: String = chars.iter().collect();
    let trimmed = text.trim_start();
    let indent = chars.len() - trimmed.chars().count();
    out.chars(&chars[..indent], Tok::Plain);
    let body = &chars[indent..];
    if body.first() == Some(&'#') {
        out.chars(body, Tok::Comment);
        return;
    }
    if lang == Lang::Toml && body.first() == Some(&'[') {
        let end = comment_start(body).unwrap_or(body.len());
        out.chars(&body[..end], Tok::Key);
        out.chars(&body[end..], Tok::Comment);
        return;
    }
    let mut i = 0;
    if lang == Lang::Yaml && starts(body, 0, "- ") {
        out.chars(&body[..2], Tok::Plain);
        i = 2;
    }
    let sep = if lang == Lang::Yaml { ':' } else { '=' };
    let key_end = (i..body.len()).find(|&j| {
        body[j] == sep && (lang == Lang::Toml || body.get(j + 1).is_none_or(|c| c.is_whitespace()))
    });
    // A key has no quote or space before the separator (quoted keys are rare here).
    let key_end = key_end.filter(|&e| {
        let key: String = body[i..e].iter().collect();
        !key.trim().is_empty() && !key.trim().contains(' ') && !key.contains('"')
    });
    if let Some(e) = key_end {
        out.chars(&body[i..e], Tok::Key);
        out.chars(&body[e..e + 1], Tok::Plain);
        i = e + 1;
    }
    let rest = &body[i..];
    let end = comment_start(rest).unwrap_or(rest.len());
    let value: String = rest[..end].iter().collect();
    let v = value.trim();
    let tok = if v.is_empty() {
        Tok::Plain
    } else if VALUE_KW.contains(&v) {
        Tok::Keyword
    } else if v.parse::<f64>().is_ok() {
        Tok::Number
    } else {
        Tok::Str
    };
    let lead = value.len() - value.trim_start().len();
    out.push(&value[..lead], Tok::Plain);
    out.push(value.trim_start(), tok);
    out.chars(&rest[end..], Tok::Comment);
}

/// Index of a `#` comment that is not inside quotes and follows a space or starts the text.
fn comment_start(chars: &[char]) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (i, &c) in chars.iter().enumerate() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), _) if c == q => quote = None,
            (None, '#') if i == 0 || chars[i - 1].is_whitespace() => return Some(i),
            _ => {}
        }
    }
    None
}

/// Markdown: headings, fenced code, inline `code`.
fn markdown(chars: &[char], state: &mut State, out: &mut Pieces) {
    let text: String = chars.iter().collect();
    if text.trim_start().starts_with("```") {
        *state = if *state == State::Fence {
            State::Normal
        } else {
            State::Fence
        };
        out.push(&text, Tok::Comment);
        return;
    }
    if *state == State::Fence {
        out.push(&text, Tok::Str);
        return;
    }
    if text.starts_with('#') {
        out.push(&text, Tok::Key);
        return;
    }
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            let end = (i + 1..chars.len())
                .find(|&j| chars[j] == '`')
                .map_or(chars.len(), |j| j + 1);
            out.chars(&chars[i..end], Tok::Str);
            i = end;
        } else {
            out.push(&chars[i].to_string(), Tok::Plain);
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hl(lang: Lang, lines: &[&str]) -> Vec<Vec<(String, Tok)>> {
        let mut st = State::default();
        lines.iter().map(|l| line(lang, l, &mut st)).collect()
    }

    fn toks(pieces: &[(String, Tok)]) -> Vec<(&str, Tok)> {
        pieces
            .iter()
            .filter(|(t, _)| !t.trim().is_empty())
            .map(|(t, k)| (t.trim(), *k))
            .collect()
    }

    #[test]
    fn pieces_join_back_to_the_line() {
        let src = [
            "fn main() { let s = \"a\\\"b\"; // hi",
            "  'a' 'b /* x",
            "y */ 1.5e3",
            "",
        ];
        for lang in [
            Lang::Rust,
            Lang::Python,
            Lang::Script,
            Lang::Shell,
            Lang::Yaml,
            Lang::Toml,
            Lang::Json,
            Lang::Markdown,
            Lang::Plain,
        ] {
            let mut st = State::default();
            for l in src {
                let joined: String = line(lang, l, &mut st).into_iter().map(|(t, _)| t).collect();
                assert_eq!(joined, l, "{lang:?}");
            }
        }
    }

    #[test]
    fn rust_keywords_strings_comments_types_lifetimes() {
        let out = hl(
            Lang::Rust,
            &["pub fn f<'a>(x: &'a Str) -> u8 { 'x' } // end"],
        );
        let t = toks(&out[0]);
        assert!(t.contains(&("pub", Tok::Keyword)) && t.contains(&("fn", Tok::Keyword)));
        assert!(t.contains(&("Str", Tok::Type)));
        assert!(t.contains(&("'x'", Tok::Str)));
        assert!(t.contains(&("// end", Tok::Comment)));
        assert!(!t.iter().any(|(s, k)| *k == Tok::Str && s.contains("'a")));
    }

    #[test]
    fn block_comment_and_python_triple_string_span_lines() {
        let r = hl(Lang::Rust, &["a /* one", "two", "three */ b"]);
        assert_eq!(toks(&r[1]), [("two", Tok::Comment)]);
        assert_eq!(toks(&r[2]).last(), Some(&("b", Tok::Plain)));
        let p = hl(Lang::Python, &["x = \"\"\"doc", "more", "end\"\"\" # c"]);
        assert_eq!(toks(&p[1]), [("more", Tok::Str)]);
        assert_eq!(toks(&p[2]).last(), Some(&("# c", Tok::Comment)));
    }

    #[test]
    fn yaml_and_toml_keys_values_comments() {
        let y = hl(
            Lang::Yaml,
            &[
                "  lora_alpha: 16",
                "  task: CAUSAL_LM # note",
                "- name: x",
                "fsdp:",
            ],
        );
        assert_eq!(
            toks(&y[0]),
            [
                ("lora_alpha", Tok::Key),
                (":", Tok::Plain),
                ("16", Tok::Number)
            ]
        );
        assert_eq!(
            toks(&y[1])[2..],
            [("CAUSAL_LM", Tok::Str), ("# note", Tok::Comment)]
        );
        assert_eq!(toks(&y[2])[1], ("name", Tok::Key));
        assert_eq!(toks(&y[3]), [("fsdp", Tok::Key), (":", Tok::Plain)]);
        let t = hl(Lang::Toml, &["[profile.release]", "strip = true"]);
        assert_eq!(toks(&t[0]), [("[profile.release]", Tok::Key)]);
        assert_eq!(
            toks(&t[1]),
            [
                ("strip", Tok::Key),
                ("=", Tok::Plain),
                ("true", Tok::Keyword)
            ]
        );
    }

    #[test]
    fn json_keys_and_markdown() {
        let j = hl(Lang::Json, &["  \"name\": \"x\", \"n\": 3"]);
        assert_eq!(toks(&j[0])[0], ("\"name\"", Tok::Key));
        assert!(toks(&j[0]).contains(&("\"x\"", Tok::Str)));
        let m = hl(
            Lang::Markdown,
            &["# Title", "use `cargo` now", "```", "# not a title", "```"],
        );
        assert_eq!(toks(&m[0]), [("# Title", Tok::Key)]);
        assert!(toks(&m[1]).contains(&("`cargo`", Tok::Str)));
        assert_eq!(toks(&m[3]), [("# not a title", Tok::Str)]);
    }
}
