//! `quote` mode with a copied text: Claude copies a mouse selection to the clipboard, so
//! when that text is in the agent's output, it is the quote. The overlay then shows the
//! pane's screen as it is, with only a comment box over the input area at the bottom.
//!
//! The clipboard text is never printed, logged or written to disk: it lives in memory
//! until the overlay closes or types it into the agent's input.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use crossterm::cursor::MoveTo;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::queue;
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute};
use crossterm::terminal::{BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate};
use unicode_width::UnicodeWidthChar;

use crate::editor::{EditKey, Editor};
use crate::pick::{self, ACCENT, BOX_BG, DIM, Seg, St};
use crate::quote;

/// Lines of the agent's recent output the copied text is looked for in, when it is not on
/// the screen. herdr reads each line past the screen slowly on a long session, so a few
/// hundred keep the wait short.
pub const CHECK_LINES: &str = "300";
/// Quote lines the comment box shows above the comment.
const QUOTE_PREVIEW_LINES: usize = 3;
/// Text rows of the comment before it scrolls.
const COMMENT_ROWS: usize = 4;
/// Tab comes first: a narrow box cuts the hint at its end.
const HINT: &str =
    "tab: mark other text · enter: put in agent input (not sent) · alt-enter: new line · esc: cancel";
const TITLE: &str = " moater-quote · comment on the copied text";
/// The file in the plugin state dir with the hash of the clipboard the last run saw.
pub const SEEN_FILE: &str = "quote-clipboard-seen";

/// Commands that print the clipboard, tried in order.
#[cfg(target_os = "macos")]
const CLIPBOARD_COMMANDS: &[&[&str]] = &[&["pbpaste"]];
#[cfg(not(target_os = "macos"))]
const CLIPBOARD_COMMANDS: &[&[&str]] = &[
    &["wl-paste", "--no-newline"],
    &["xclip", "-o", "-selection", "clipboard"],
];

/// The clipboard text, or nothing when no command gives one.
pub fn read_clipboard() -> String {
    CLIPBOARD_COMMANDS
        .iter()
        .find_map(|cmd| {
            let out = Command::new(cmd[0])
                .args(&cmd[1..])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())?;
            Some(String::from_utf8_lossy(&out.stdout).into_owned()).filter(|t| !t.trim().is_empty())
        })
        .unwrap_or_default()
}

/// True when `clip` is a new copy: not empty and not the clipboard an earlier run saw.
/// Each run keeps a keyed hash of what it saw (never the text), so an old copy that is
/// still in the output is taken at most once and the next run opens the select view. With
/// no state dir, or one that is not private, every copy is new and nothing is written.
pub fn fresh(clip: &str, dir: Option<&Path>) -> bool {
    let new = !clip.trim().is_empty();
    let Some(dir) = dir else { return new };
    if private_dir(dir).is_err() {
        return new;
    }
    let Some(key) = install_key(dir) else { return new };
    let mut h = DefaultHasher::new();
    h.write(&key);
    clip.hash(&mut h);
    let hash = format!("{:016x}", h.finish());
    let seen = read_file(&dir.join(SEEN_FILE)).map(|b| String::from_utf8_lossy(&b).into_owned());
    let _ = write_file(dir, SEEN_FILE, hash.as_bytes());
    new && seen.as_deref() != Some(hash.as_str())
}

/// Owner read and write only: the hash is of text that can be a secret.
const SEEN_FILE_MODE: u32 = 0o600;
/// The file in the state dir with this install's random hash key.
pub const KEY_FILE: &str = "quote-clipboard-key";
/// Bytes of the hash key.
pub const KEY_BYTES: usize = 16;
/// Owner only: the folder holds the hash key and the hash of text that can be a secret.
const PRIVATE_DIR_MODE: u32 = 0o700;
/// Where the hash key comes from.
const RANDOM_SOURCE: &str = "/dev/urandom";

/// Make `dir` a private folder (mode 0700). A link is refused: it can lead to a folder that
/// others can write.
fn private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(PRIVATE_DIR_MODE).create(dir)?;
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::other("the state dir is not a folder"));
    }
    if meta.permissions().mode() & 0o777 != PRIVATE_DIR_MODE {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))?;
    }
    Ok(())
}

/// The bytes of a regular file; a link or anything else gives nothing.
fn read_file(path: &Path) -> Option<Vec<u8>> {
    std::fs::symlink_metadata(path).ok().filter(|m| m.is_file())?;
    std::fs::read(path).ok()
}

/// Write `name` in `dir` as a new 0600 file, then move it into place. `create_new` never
/// opens an existing path, a link included, and the rename replaces a link without
/// following it.
fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(SEEN_FILE_MODE)
        .open(&tmp)?;
    f.write_all(bytes)?;
    std::fs::rename(&tmp, dir.join(name))
}

/// This install's hash key, made from random bytes on first use. Without it the kept hash
/// of a short copy (a password) could be matched by hashing guesses.
fn install_key(dir: &Path) -> Option<[u8; KEY_BYTES]> {
    if let Some(key) = read_file(&dir.join(KEY_FILE)).and_then(|b| b.try_into().ok()) {
        return Some(key);
    }
    let mut key = [0u8; KEY_BYTES];
    std::io::Read::read_exact(&mut std::fs::File::open(RANDOM_SOURCE).ok()?, &mut key).ok()?;
    write_file(dir, KEY_FILE, &key).ok()?;
    Some(key)
}

/// `s` without its whitespace. Claude wraps long lines with an indent, inside words too,
/// and the copy joins them again, so only the other characters can be compared.
fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// True when the copied text, whitespace aside, is in `output`.
pub fn found_in(clip: &str, output: &str) -> bool {
    let clip = squash(clip);
    !clip.is_empty() && squash(output).contains(&clip)
}

/// One line of `herdr pane read --format ansi`, safe to print: colour and style codes
/// (SGR) kept when `keep_sgr`, every other escape sequence and control character removed,
/// and cut at `width` columns. A kept SGR ends with a reset, so no colour runs on.
pub fn screen_line(raw: &str, width: usize, keep_sgr: bool) -> String {
    let mut out = String::new();
    let mut used = 0;
    let mut styled = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    let mut params = String::new();
                    let mut end = None;
                    for p in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&p) {
                            end = Some(p);
                            break;
                        }
                        params.push(p);
                    }
                    let sgr = end == Some('m')
                        && params
                            .chars()
                            .all(|p| p.is_ascii_digit() || p == ';' || p == ':');
                    if sgr && keep_sgr {
                        out.push_str(&format!("\x1b[{params}m"));
                        styled = true;
                    }
                }
                // OSC (titles, links): up to BEL or ESC \.
                Some(']') => {
                    while let Some(p) = chars.next() {
                        if p == '\x07' || (p == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if c.is_control() {
            continue;
        }
        let w = c.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        out.push(c);
        used += w;
    }
    if styled {
        out.push_str("\x1b[0m");
    }
    out
}

/// The screen text without any escape codes, for the copied-text check and the picker.
pub fn plain(screen: &[String]) -> String {
    screen
        .iter()
        .map(|l| screen_line(l, usize::MAX, false))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The raw lines of a `--format ansi` read.
pub fn screen_lines(raw: &str) -> Vec<String> {
    raw.split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect()
}

/// What a key in the comment box does.
pub enum BoxStep {
    Stay,
    Cancel,
    Send,
    /// Drop the copied quote and select other text on the same screen.
    Pick,
}

/// The comment box over the pane's frozen screen.
pub struct ClipBox {
    pub target: String,
    screen: Vec<String>,
    pub quote: Vec<String>,
    pub comment: Editor,
    /// The last send error, shown in the title until the next key.
    error: Option<String>,
}

impl ClipBox {
    pub fn new(target: String, screen: Vec<String>, clip: &str) -> Self {
        Self {
            target,
            screen,
            quote: quote::dedent(&quote::lines(clip)),
            comment: Editor::default(),
            error: None,
        }
    }

    /// The send failed: the box stays with the comment, and the error shows.
    pub fn failed(&mut self, error: String) {
        self.error = Some(error);
    }

    pub fn on_key(&mut self, k: KeyEvent) -> BoxStep {
        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            return BoxStep::Cancel;
        }
        self.error = None;
        if k.code == KeyCode::Tab {
            return BoxStep::Pick;
        }
        match self.comment.on_key(k) {
            EditKey::Edited => BoxStep::Stay,
            EditKey::Submit => BoxStep::Send,
            EditKey::Cancel => BoxStep::Cancel,
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        self.comment.insert(&quote::sanitize(text));
    }

    /// The box rows for a `w` x `h` screen and the row the box starts at: a title, the
    /// first quote lines and how many more there are, a blank row, then the comment with
    /// its hint, its bottom border on the last row, where the agent's input is. A short
    /// screen shows fewer quote lines; the comment box always shows whole. No row fills
    /// the last column, so the terminal never wraps or scrolls at the bottom corner.
    pub fn box_rows(&self, w: usize, h: usize) -> (usize, Vec<Vec<Seg>>) {
        let inner = w.saturating_sub(2);
        let editor = pick::box_segs(self.comment.box_rows(inner, COMMENT_ROWS, HINT));
        let n = self.quote.len();
        let need = |shown: usize| 1 + shown + usize::from(n > shown) + 1 + editor.len();
        let mut shown = n.min(QUOTE_PREVIEW_LINES);
        while shown > 0 && need(shown) > h {
            shown -= 1;
        }
        let panel = |text: &str, st: St| {
            let text = screen_line(text, inner, false);
            let pad = inner.saturating_sub(text.chars().map(|c| c.width().unwrap_or(0)).sum());
            vec![(" ".to_string(), St::default()), (text + &" ".repeat(pad), St { bg: Some(BOX_BG), ..st })]
        };
        let mut rows = vec![match &self.error {
            Some(e) => panel(&format!(" moater-quote: {e}"), St { bold: true, ..pick::fg(Color::Red) }),
            None => panel(TITLE, St { bold: true, ..pick::fg(ACCENT) }),
        }];
        for l in &self.quote[..shown] {
            rows.push(panel(&format!(" │ {l}"), pick::fg(DIM)));
        }
        let more = n - shown;
        if more > 0 {
            let s = if more == 1 { "" } else { "s" };
            rows.push(panel(&format!(" +{more} more line{s}"), pick::fg(DIM)));
        }
        rows.push(panel("", St::default()));
        rows.extend(editor);
        // A screen too short even for that keeps the bottom rows: the comment and its hint.
        let cut = rows.len().saturating_sub(h);
        rows.drain(..cut);
        (h - rows.len(), rows)
    }
}

/// The pane's screen as it was, row by row, down to row `to`.
fn draw_screen(out: &mut impl Write, screen: &[String], w: usize, to: usize) -> io::Result<()> {
    for y in 0..to {
        let text = screen
            .get(y)
            .map_or(String::new(), |l| screen_line(l, w, true));
        queue!(
            out,
            MoveTo(0, y as u16),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Print(text),
            SetAttribute(Attribute::Reset),
            ResetColor,
            Clear(ClearType::UntilNewLine)
        )?;
    }
    Ok(())
}

/// The frozen screen alone, shown while the output is read.
pub fn draw_frozen(out: &mut impl Write, screen: &[String], w: usize, h: usize) -> io::Result<()> {
    queue!(out, BeginSynchronizedUpdate)?;
    draw_screen(out, screen, w, h)?;
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

pub fn draw(out: &mut impl Write, app: &ClipBox, w: usize, h: usize) -> io::Result<()> {
    queue!(out, BeginSynchronizedUpdate)?;
    let (top, rows) = app.box_rows(w, h);
    draw_screen(out, &app.screen, w, top)?;
    for (k, segs) in rows.iter().enumerate() {
        pick::line(out, top + k, w, segs, None)?;
    }
    queue!(out, EndSynchronizedUpdate)?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    fn text(segs: &[Seg]) -> String {
        segs.iter().map(|(t, _)| t.as_str()).collect()
    }

    #[test]
    fn copied_text_is_found_across_wraps_and_spaces() {
        let output = "⏺ The fix moves the check into\n  the loop, so /very/long/pa\n  th/to/file.rs is read once.\n";
        assert!(found_in("the check into the loop", output));
        assert!(found_in("the  check\tinto\nthe loop, so", output));
        // Claude wrapped the path inside a word; the copy has it whole.
        assert!(found_in("/very/long/path/to/file.rs is read once.", output));
        assert!(!found_in("the check outside the loop", output));
        assert!(!found_in(" \n\t", output), "blank text is never found");
    }

    #[test]
    fn colours_are_kept_and_other_escapes_removed() {
        let raw = "\x1b[0m\x1b[1;38;5;1mred\x1b[0m \x1b]0;title\x07\x1b[2Jplain\x1b[?25l\x07\r";
        assert_eq!(
            screen_line(raw, 80, true),
            "\x1b[0m\x1b[1;38;5;1mred\x1b[0m plain\x1b[0m"
        );
        assert_eq!(screen_line(raw, 80, false), "red plain");
        // An OSC that ends with ESC \ and a cut at the width, wide chars counted as two.
        assert_eq!(
            screen_line("\x1b]8;;http://x\x1b\\日本語x", 5, false),
            "日本"
        );
        assert_eq!(
            screen_line("abc", 80, true),
            "abc",
            "no reset without a colour"
        );
        let lines = screen_lines("one\r\n\x1b[31mtwo\x1b[0m\r\n");
        assert_eq!(plain(&lines), "one\ntwo\n");
    }

    fn rows_text(app: &ClipBox, w: usize, h: usize) -> (usize, Vec<String>) {
        let (top, rows) = app.box_rows(w, h);
        (top, rows.iter().map(|r| text(r)).collect())
    }

    /// The whole box is on screen: title, comment, hint and bottom border, the border on
    /// the last row.
    fn assert_whole(app: &ClipBox, w: usize, h: usize) {
        let (top, shown) = rows_text(app, w, h);
        assert_eq!(top + shown.len(), h, "{h} rows: the box ends on the last row");
        assert!(shown[0].contains("moater-quote"), "{h} rows: title {shown:?}");
        assert!(shown.iter().any(|r| r.contains('╭')), "{h} rows: top border");
        assert!(shown.iter().any(|r| r.contains("tab: mark other text")), "{h} rows: hint");
        assert!(shown.last().unwrap().contains('╰'), "{h} rows: bottom border last");
        assert!(shown.iter().all(|r| r.chars().count() < w), "{h} rows: no row fills the width");
    }

    #[test]
    fn the_whole_box_fits_small_and_real_overlays() {
        let quote: String = (1..=10).map(|i| format!("quoted line {i}\n")).collect();
        let app = ClipBox::new("w:p1".into(), screen_lines("a\nb"), &quote);
        assert_whole(&app, 80, 12);
        assert_whole(&app, 160, 50);
        // Too small for the preview: the quote lines go first, the comment box stays.
        assert_whole(&app, 40, 8);
        let (_, shown) = rows_text(&app, 40, 8);
        assert!(shown.iter().any(|r| r.contains("more line")));
    }

    /// The screen is read from the target pane, which is taller and wider than the overlay
    /// (herdr frames the overlay): the box still ends on the overlay's last row, whatever the
    /// screen's own size.
    #[test]
    fn a_screen_taller_than_the_overlay_keeps_the_box_whole() {
        const PANE: (usize, usize) = (190, 48);
        const FRAME: usize = 2;
        let screen: Vec<String> = (0..PANE.1).map(|i| format!("{i:>3} {}", "x".repeat(PANE.0 - 4))).collect();
        let app = ClipBox::new("w:p1".into(), screen, "DAgger");
        assert_whole(&app, PANE.0 - FRAME, PANE.1 - FRAME);
        assert_whole(&app, PANE.0, PANE.1);
    }

    #[test]
    fn a_failed_send_keeps_the_box_and_its_comment_with_the_error() {
        let mut app = ClipBox::new("w:p1".into(), Vec::new(), "copied");
        app.on_key(key(KeyCode::Char('x')));
        app.failed("Claude waits for an answer; quote not sent".into());
        assert_eq!(app.comment.text(), "x");
        let (_, shown) = rows_text(&app, 80, 20);
        assert!(shown[0].contains("Claude waits for an answer"), "{shown:?}");
        assert_whole(&app, 80, 20);
    }

    #[test]
    fn tab_drops_the_copied_quote_for_the_select_view() {
        let mut app = ClipBox::new("w:p1".into(), Vec::new(), "copied");
        assert!(matches!(app.on_key(key(KeyCode::Tab)), BoxStep::Pick));
    }

    #[test]
    fn a_copy_is_used_once_and_only_its_hash_is_kept() {
        let dir = std::env::temp_dir().join(format!("moater-quote-fresh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join(SEEN_FILE);
        assert!(fresh("copied secret", Some(&dir)));
        assert!(!fresh("copied secret", Some(&dir)), "the same copy again is old");
        let kept = std::fs::read_to_string(&file).unwrap();
        assert!(!kept.contains("secret"), "only a hash is on disk");
        assert!(fresh("a new copy", Some(&dir)));
        // An empty clipboard is never fresh, and it is seen too.
        assert!(!fresh("", Some(&dir)));
        assert!(fresh("a new copy", Some(&dir)));
        assert!(fresh("anything", None), "with no state dir every copy is new");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_link_planted_as_the_hash_file_is_replaced_not_followed() {
        let base = std::env::temp_dir().join(format!("moater-quote-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("state");
        std::fs::create_dir_all(&dir).unwrap();
        let victim = base.join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join(SEEN_FILE)).unwrap();
        assert!(fresh("copied", Some(&dir)));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(std::fs::symlink_metadata(dir.join(SEEN_FILE)).unwrap().is_file());
        assert!(!fresh("copied", Some(&dir)), "the new file is read back");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_folder_is_private_and_the_hash_is_keyed_per_install() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("moater-quote-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("state");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(fresh("copied", Some(&dir)));
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(SEEN_FILE)), 0o600);
        assert_eq!(mode(&dir.join(KEY_FILE)), 0o600);
        assert_eq!(std::fs::read(dir.join(KEY_FILE)).unwrap().len(), KEY_BYTES);
        // Without the key, the kept hash cannot be matched to a guessed text.
        let mut h = DefaultHasher::new();
        "copied".hash(&mut h);
        let kept = std::fs::read_to_string(dir.join(SEEN_FILE)).unwrap();
        assert_ne!(kept, format!("{:016x}", h.finish()));
        // Another install has another key, so another hash for the same copy.
        let other = base.join("other");
        assert!(fresh("copied", Some(&other)));
        assert_ne!(std::fs::read_to_string(other.join(SEEN_FILE)).unwrap(), kept);
        // A state folder that is a link is refused: nothing is written through it.
        let link = base.join("link");
        std::os::unix::fs::symlink(base.join("target"), &link).unwrap();
        std::fs::create_dir_all(base.join("target")).unwrap();
        assert!(fresh("copied", Some(&link)));
        assert!(std::fs::read_dir(base.join("target")).unwrap().next().is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_box_sits_on_the_bottom_rows_with_a_short_quote_preview() {
        let quote = "  line 1\n  line 2\n  line 3\n  line 4\n  line 5\n";
        let screen = screen_lines("a\nb\nc");
        let mut app = ClipBox::new("w:p1".into(), screen, quote);
        assert_eq!(
            app.quote,
            ["line 1", "line 2", "line 3", "line 4", "line 5"]
        );
        let (top, rows) = app.box_rows(40, 30);
        assert_eq!(top + rows.len(), 30, "the box ends on the last row");
        let shown: Vec<String> = rows.iter().map(|r| text(r)).collect();
        assert!(shown[1].contains("│ line 1"));
        assert!(shown[3].contains("│ line 3"));
        assert!(shown[4].contains("+2 more lines"));
        assert!(shown[6].contains('╭'), "a blank row, then the comment box");
        assert!(shown.iter().all(|r| r.chars().count() <= 40));
        // Enter sends, Esc cancels.
        for c in "ok".chars() {
            assert!(matches!(app.on_key(key(KeyCode::Char(c))), BoxStep::Stay));
        }
        assert!(matches!(app.on_key(key(KeyCode::Enter)), BoxStep::Send));
        assert_eq!(app.comment.text(), "ok");
        assert!(matches!(app.on_key(key(KeyCode::Esc)), BoxStep::Cancel));
        // A screen shorter than the comment box keeps its bottom rows.
        let (top, rows) = app.box_rows(40, 3);
        assert_eq!((top, rows.len()), (0, 3));
        assert!(text(&rows[2]).contains('╰'));
    }
}
