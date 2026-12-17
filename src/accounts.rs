//! Claude Code accounts on this machine and their plan usage.
//!
//! Claude Code keeps one login per config folder. With `CLAUDE_CONFIG_DIR` unset it uses
//! `~/.claude.json` and the Keychain item `Claude Code-credentials`; with it set to a folder
//! it uses `<folder>/.claude.json` and the item `Claude Code-credentials-<8 hex>`, the start
//! of the SHA-256 of the folder path. Every `~/.claude*` folder with a `.claude.json` is an
//! account, except `~/.claude` itself: that is the default account's data folder.
//!
//! Usage comes from `https://api.anthropic.com/api/oauth/usage`, the endpoint Claude Code's
//! `/usage` reads. It is not documented and can change. The account's access token is read
//! from the macOS Keychain with `security`, kept in memory only, and sent to curl on its
//! stdin, so it never shows in a process list. A token that has expired is not refreshed:
//! that would rotate the login Claude Code keeps, and Claude Code refreshes it on its next
//! start.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";
/// Hex digits of the folder hash in a Keychain service name.
const SERVICE_HASH_LEN: usize = 8;
const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OAUTH_BETA: &str = "oauth-2025-04-20";
/// Seconds one usage call may take.
const CURL_TIMEOUT_SECS: &str = "15";
const DEFAULT_NAME: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    /// The `CLAUDE_CONFIG_DIR` of the account; `None` is the default install.
    pub dir: Option<PathBuf>,
    /// Left out of the picker's start list and not asked for usage.
    pub hidden: bool,
}

/// One usage limit of a plan, such as the 5-hour session or the week.
#[derive(Debug, Clone, PartialEq)]
pub struct Limit {
    pub label: String,
    pub percent: f64,
    /// Unix seconds.
    pub resets_at: Option<i64>,
    /// `normal`, `warning` or `critical`, as the endpoint gives it.
    pub severity: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    /// The plan, such as `max` or `team`, from the stored login.
    pub plan: String,
    pub limits: Vec<Limit>,
}

impl Usage {
    /// The highest percent of its limits: the account with the lowest one has the most room.
    pub fn peak(&self) -> f64 {
        self.limits.iter().map(|l| l.percent).fold(0.0, f64::max)
    }
}

impl Account {
    /// The Keychain service that holds the account's login.
    pub fn keychain_service(&self) -> String {
        match &self.dir {
            None => KEYCHAIN_SERVICE.to_string(),
            Some(d) => {
                let hash = sha256_hex(d.to_string_lossy().as_bytes());
                format!("{KEYCHAIN_SERVICE}-{}", &hash[..SERVICE_HASH_LEN])
            }
        }
    }

    /// The folder of the account's session logs (`<folder>/projects`).
    pub fn data_dir(&self, home: &Path) -> PathBuf {
        self.dir.clone().unwrap_or_else(|| home.join(".claude"))
    }

    /// The shell command that starts Claude Code with this account. The default account
    /// must have `CLAUDE_CONFIG_DIR` unset, not set to `~/.claude`: Claude then looks for
    /// another login and asks to log in again.
    pub fn command(&self) -> String {
        match &self.dir {
            None => "env -u CLAUDE_CONFIG_DIR claude".to_string(),
            Some(d) => format!(
                "env CLAUDE_CONFIG_DIR={} claude",
                shell_quote(&d.to_string_lossy())
            ),
        }
    }

    /// The shell command that continues session `id` with this account.
    pub fn command_resume(&self, id: &str) -> String {
        format!("{} --resume {id}", self.command())
    }
}

/// The folders under an account's data folder that hold files of one session, by id.
const SESSION_DIRS: [&str; 2] = ["file-history", "session-env"];

/// A session id is a UUID: it becomes part of paths, so nothing else is accepted.
fn is_session_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

/// The account that holds session `id`, by index, and its project folder (the folder
/// under `projects`). The first account with the log wins.
pub fn find_session(home: &Path, accounts: &[Account], id: &str) -> Option<(usize, String)> {
    if !is_session_id(id) {
        return None;
    }
    accounts.iter().enumerate().find_map(|(i, a)| {
        let projects = a.data_dir(home).join("projects");
        std::fs::read_dir(projects).ok()?.flatten().find_map(|e| {
            e.path()
                .join(format!("{id}.jsonl"))
                .is_file()
                .then(|| (i, e.file_name().to_string_lossy().into_owned()))
        })
    })
}

/// Lines at the top of a session log that hold `forkedFrom` when Claude made it as a copy.
const FORK_SCAN_LINES: usize = 16;

/// A Claude Code process that runs now, from `<account>/sessions/<pid>.json`.
#[derive(Debug, Clone)]
pub struct LiveSession {
    pub id: String,
    /// The Claude process: a move checks that it has ended before it types into the pane.
    pub pid: u64,
    /// The account it runs with, by index: its data folder has the newest log.
    pub account: usize,
    pub cwd: PathBuf,
    /// The session this one is a copy of, when Claude copied it (for example to another
    /// account after a move).
    pub forked_from: Option<String>,
}

/// The session that a Claude reported as `id` (by herdr, which learns the id only when
/// Claude starts) works on now. When Claude copies its session to the account it runs
/// with, it goes on in the copy, under a new id. Two copies in one folder are refused.
pub fn pick_live(id: &str, cwd: &Path, live: &[LiveSession]) -> Result<LiveSession, String> {
    let same: Vec<&LiveSession> = live.iter().filter(|l| l.id == id).collect();
    let found: Vec<&LiveSession> = match same.as_slice() {
        [one] => vec![one],
        [] => live.iter().filter(|l| l.cwd == cwd && l.forked_from.as_deref() == Some(id)).collect(),
        _ => same.into_iter().filter(|l| l.cwd == cwd).collect(),
    };
    match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err("the running Claude is not found: restart it in the pane and try again".into()),
        _ => Err("two running copies of this session: close one first".into()),
    }
}

/// The Claude Code processes that run now, in every account.
pub fn live_sessions(home: &Path, accounts: &[Account]) -> Vec<LiveSession> {
    let mut out = Vec::new();
    for (account, a) in accounts.iter().enumerate() {
        let Ok(entries) = std::fs::read_dir(a.data_dir(home).join("sessions")) else { continue };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let Some(v) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
                continue;
            };
            let (Some(pid), Some(id), Some(cwd)) = (
                v.get("pid").and_then(Value::as_u64),
                v.get("sessionId").and_then(Value::as_str),
                v.get("cwd").and_then(Value::as_str),
            ) else {
                continue;
            };
            // A file stays behind when Claude crashes: only a running process counts.
            if pid_alive(pid) {
                out.push(LiveSession {
                    id: id.to_string(),
                    pid,
                    account,
                    cwd: PathBuf::from(cwd),
                    forked_from: forked_from(home, accounts, id),
                });
            }
        }
    }
    out
}

/// True while process `pid` runs (`kill -0` sends no signal, it only checks).
pub fn pid_alive(pid: u64) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The project folder (under `projects`) of session `id` in the data folder `data`.
pub fn session_project(data: &Path, id: &str) -> Option<String> {
    if !is_session_id(id) {
        return None;
    }
    std::fs::read_dir(data.join("projects")).ok()?.flatten().find_map(|e| {
        e.path().join(format!("{id}.jsonl")).is_file().then(|| e.file_name().to_string_lossy().into_owned())
    })
}

/// The session that session `id` is a copy of, from the top of its log.
fn forked_from(home: &Path, accounts: &[Account], id: &str) -> Option<String> {
    let (owner, project) = find_session(home, accounts, id)?;
    let log = accounts[owner].data_dir(home).join("projects").join(project).join(format!("{id}.jsonl"));
    let file = std::fs::File::open(log).ok()?;
    std::io::BufRead::lines(std::io::BufReader::new(file))
        .take(FORK_SCAN_LINES)
        .map_while(Result::ok)
        .find_map(|l| {
            let v: Value = serde_json::from_str(&l).ok()?;
            v.pointer("/forkedFrom/sessionId")?.as_str().map(str::to_string)
        })
}

/// Copy session `id` (its log, its sub-agent logs and its file history) from the data
/// folder `src` to `dst`. The source keeps its copy: Claude Code still owns it there.
pub fn copy_session(src: &Path, dst: &Path, project: &str, id: &str) -> Result<(), String> {
    if !is_session_id(id) || project.contains('/') || project.starts_with('.') {
        return Err(format!("not a session: {project}/{id}"));
    }
    let mut parts = vec![
        PathBuf::from("projects").join(project).join(format!("{id}.jsonl")),
        PathBuf::from("projects").join(project).join(id),
    ];
    parts.extend(SESSION_DIRS.iter().map(|d| PathBuf::from(d).join(id)));
    for part in parts {
        let from = src.join(&part);
        if from.exists() {
            copy_tree(&from, &dst.join(&part)).map_err(|e| format!("copy {}: {e}", part.display()))?;
        }
    }
    Ok(())
}

/// Copy a file or a folder with all its files. Links and other special files are skipped.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(from)?;
    if meta.is_dir() {
        std::fs::create_dir_all(to)?;
        for e in std::fs::read_dir(from)? {
            let e = e?;
            copy_tree(&e.path(), &to.join(e.file_name()))?;
        }
    } else if meta.is_file() {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(from, to)?;
    }
    Ok(())
}

/// Quote `s` for a POSIX shell and fish: one single-quoted word.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:@".contains(c))
    {
        return s.to_string();
    }
    // fish and sh both end the quote at `'`; `\'` outside the quotes is a literal quote.
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

/// The name a discovered account folder gets: `~/.claude_work` and `~/.claude-work` are `work`.
fn name_for(dir: &Path) -> String {
    let file = dir
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = file
        .trim_start_matches(".claude")
        .trim_start_matches(['-', '_', '.']);
    if name.is_empty() {
        file
    } else {
        name.to_string()
    }
}

/// The accounts logged in on this machine, the default first, then by folder.
pub fn discover(home: &Path) -> Vec<Account> {
    let mut out = Vec::new();
    if home.join(".claude.json").is_file() {
        out.push(Account {
            name: DEFAULT_NAME.into(),
            dir: None,
            hidden: false,
        });
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(home)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            let name = p
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            name.starts_with(".claude") && name != ".claude" && p.join(".claude.json").is_file()
        })
        .collect();
    dirs.sort();
    out.extend(dirs.into_iter().map(|d| Account {
        name: name_for(&d),
        dir: Some(d),
        hidden: false,
    }));
    out
}

/// The saved account list: names, order and hidden flags you set in the picker.
pub fn config_path(home: &Path) -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    base.join("moater").join("accounts.json")
}

/// Parse the saved list. `dir` is null for the default account.
pub fn parse_config(text: &str) -> Vec<Account> {
    let Ok(v) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(list) = v.get("accounts").and_then(Value::as_array) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|a| {
            let name = a.get("name")?.as_str()?.to_string();
            let dir = a.get("dir").and_then(Value::as_str).map(PathBuf::from);
            let hidden = a.get("hidden").and_then(Value::as_bool).unwrap_or(false);
            Some(Account { name, dir, hidden })
        })
        .collect()
}

pub fn config_text(accounts: &[Account]) -> String {
    let list: Vec<Value> = accounts
        .iter()
        .map(|a| json!({"name": a.name, "dir": a.dir.as_ref().map(|d| d.to_string_lossy()), "hidden": a.hidden}))
        .collect();
    serde_json::to_string_pretty(&json!({ "accounts": list })).unwrap_or_default() + "\n"
}

/// The saved accounts that are still logged in, in their saved order, then the new ones.
pub fn merge(saved: Vec<Account>, found: Vec<Account>) -> Vec<Account> {
    let mut out: Vec<Account> = saved
        .into_iter()
        .filter(|s| found.iter().any(|f| f.dir == s.dir))
        .collect();
    for f in found {
        if !out.iter().any(|s| s.dir == f.dir) {
            out.push(f);
        }
    }
    out
}

/// The accounts to show: discovered, with the saved names, order and hidden flags.
pub fn load(home: &Path) -> Vec<Account> {
    let saved = std::fs::read_to_string(config_path(home))
        .map(|t| parse_config(&t))
        .unwrap_or_default();
    merge(saved, discover(home))
}

pub fn save(home: &Path, accounts: &[Account]) -> Result<(), String> {
    let path = config_path(home);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, config_text(accounts)).map_err(|e| format!("{}: {e}", path.display()))
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The account's usage now, from the Anthropic API. Runs `security` and `curl`.
pub fn fetch(account: &Account) -> Result<Usage, String> {
    let out = Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            &account.keychain_service(),
            "-w",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run security: {e}"))?;
    if !out.status.success() {
        return Err("not logged in (no Keychain item)".into());
    }
    let cred: Value = serde_json::from_slice(&out.stdout)
        .map_err(|_| "the Keychain item is not a Claude login")?;
    let oauth = cred
        .get("claudeAiOauth")
        .ok_or("the login has no claude.ai token")?;
    let token = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .ok_or("the login has no access token")?;
    let plan = oauth
        .get("subscriptionType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let expires_ms = oauth
        .get("expiresAt")
        .and_then(Value::as_i64)
        .unwrap_or(i64::MAX);
    if expires_ms / 1000 <= now_secs() {
        return Err("login expired: start claude with this account once to renew it".into());
    }
    let body = curl_usage(token)?;
    let v: Value = serde_json::from_slice(&body).map_err(|_| "the usage answer is not JSON")?;
    if let Some(err) = v.get("error") {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("error");
        return Err(format!("usage: {msg}"));
    }
    Ok(Usage {
        plan,
        limits: parse_limits(&v),
    })
}

/// GET the usage endpoint. The headers, with the token, go to curl on stdin (`-H @-`).
fn curl_usage(token: &str) -> Result<Vec<u8>, String> {
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--max-time",
            CURL_TIMEOUT_SECS,
            "-H",
            "@-",
            USAGE_URL,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    let headers = format!(
        "Authorization: Bearer {token}\nanthropic-beta: {OAUTH_BETA}\nContent-Type: application/json\nUser-Agent: moater\n"
    );
    child
        .stdin
        .take()
        .ok_or("curl has no stdin")?
        .write_all(headers.as_bytes())
        .map_err(|e| format!("curl: {e}"))?;
    let out = child.wait_with_output().map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}

/// The limits of a usage answer. It uses the `limits` list when the answer has one (it
/// names the model of a scoped weekly limit), else `five_hour` and `seven_day`.
pub fn parse_limits(v: &Value) -> Vec<Limit> {
    let time = |l: &Value| {
        l.get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_time)
    };
    if let Some(list) = v
        .get("limits")
        .and_then(Value::as_array)
        .filter(|l| !l.is_empty())
    {
        return list
            .iter()
            .filter_map(|l| {
                let kind = l.get("kind")?.as_str()?;
                let scope = l
                    .pointer("/scope/model/display_name")
                    .and_then(Value::as_str);
                let label = match (kind, scope) {
                    ("session", _) => "5h".to_string(),
                    ("weekly_all", _) => "week".to_string(),
                    (_, Some(model)) => format!("week {model}"),
                    (k, None) => k.replace('_', " "),
                };
                let percent = l
                    .get("percent_precise")
                    .or_else(|| l.get("percent"))?
                    .as_f64()?;
                let severity = l
                    .get("severity")
                    .and_then(Value::as_str)
                    .unwrap_or("normal")
                    .to_string();
                Some(Limit {
                    label,
                    percent,
                    resets_at: time(l),
                    severity,
                })
            })
            .collect();
    }
    [("five_hour", "5h"), ("seven_day", "week")]
        .iter()
        .filter_map(|(key, label)| {
            let l = v.get(*key)?;
            let percent = l.get("utilization")?.as_f64()?;
            Some(Limit {
                label: (*label).into(),
                percent,
                resets_at: time(l),
                severity: String::new(),
            })
        })
        .collect()
}

/// Unix seconds of an RFC 3339 time such as `2026-12-17T01:00:00.000581+00:00`.
pub fn parse_time(s: &str) -> Option<i64> {
    let num = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let rest = s.get(19..)?;
    let rest = rest
        .strip_prefix('.')
        .map_or(rest, |r| r.trim_start_matches(|c: char| c.is_ascii_digit()));
    let offset = match rest {
        "Z" | "" => 0,
        o => {
            let sign = if o.starts_with('-') { -1 } else { 1 };
            let oh = o.get(1..3)?.parse::<i64>().ok()?;
            let om = o.get(4..6)?.parse::<i64>().ok()?;
            sign * (oh * 3600 + om * 60)
        }
    };
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + sec - offset)
}

/// Days since 1970-01-01 of a date in the proleptic Gregorian calendar (Howard Hinnant's
/// algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "in 3h 05m", "in 2d 4h" or "now" for a reset time.
pub fn until(resets_at: i64) -> String {
    let left = resets_at - now_secs();
    if left <= 0 {
        return "now".into();
    }
    let (d, h, m) = (left / 86_400, left % 86_400 / 3600, left % 3600 / 60);
    if d > 0 {
        format!("in {d}d {h}h")
    } else if h > 0 {
        format!("in {h}h {m:02}m")
    } else {
        format!("in {m}m")
    }
}

/// SHA-256 as lowercase hex. Only for the Keychain service name, so no crate for it.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_the_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Longer than one 64-byte block.
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(
            sha256_hex(long),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn keychain_services_and_commands() {
        let default = Account {
            name: "w".into(),
            dir: None,
            hidden: false,
        };
        assert_eq!(default.keychain_service(), "Claude Code-credentials");
        assert_eq!(default.command(), "env -u CLAUDE_CONFIG_DIR claude");
        let other = Account {
            name: "p".into(),
            dir: Some("abc".into()),
            hidden: false,
        };
        assert_eq!(other.keychain_service(), "Claude Code-credentials-ba7816bf");
        assert_eq!(other.command(), "env CLAUDE_CONFIG_DIR=abc claude");
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
    }

    #[test]
    fn accounts_are_found_and_the_saved_list_wins() {
        let home = std::env::temp_dir().join(format!("moater-accounts-{}", std::process::id()));
        for d in [".claude", ".claude_work", ".claude-p", ".claude-nologin"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }
        for f in [
            ".claude.json",
            ".claude_work/.claude.json",
            ".claude-p/.claude.json",
        ] {
            std::fs::write(home.join(f), "{}").unwrap();
        }
        let found = discover(&home);
        let names: Vec<_> = found.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["default", "p", "work"]);
        assert_eq!(found[0].dir, None);

        // The saved order, names and hidden flags stay; a folder that is gone drops out.
        let saved = vec![
            Account {
                name: "mine".into(),
                dir: Some(home.join(".claude_work")),
                hidden: true,
            },
            Account {
                name: "gone".into(),
                dir: Some(home.join(".claude-x")),
                hidden: false,
            },
        ];
        let merged = merge(parse_config(&config_text(&saved)), found);
        let got: Vec<_> = merged.iter().map(|a| (a.name.as_str(), a.hidden)).collect();
        assert_eq!(got, [("mine", true), ("default", false), ("p", false)]);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn usage_answers_parse() {
        let v = json!({
            "five_hour": {"utilization": 0.0, "resets_at": null},
            "seven_day": {"utilization": 100.0, "resets_at": "2026-12-17T01:00:00.000581+00:00"},
            "limits": [
                {"kind": "session", "percent": 0, "percent_precise": 0.0, "severity": "normal", "resets_at": null},
                {"kind": "weekly_all", "percent": 100, "severity": "critical", "resets_at": "2026-12-17T01:00:00Z"},
                {"kind": "weekly_scoped", "percent": 51, "percent_precise": 50.9, "severity": "normal",
                 "resets_at": null, "scope": {"model": {"display_name": "Fable"}}}
            ]
        });
        let limits = parse_limits(&v);
        let short: Vec<_> = limits
            .iter()
            .map(|l| (l.label.as_str(), l.percent))
            .collect();
        assert_eq!(short, [("5h", 0.0), ("week", 100.0), ("week Fable", 50.9)]);
        assert_eq!(limits[1].resets_at, Some(1_797_469_200));
        assert_eq!(limits[1].severity, "critical");

        // An answer with no `limits` list.
        let old = parse_limits(&json!({"five_hour": {"utilization": 12.5, "resets_at": null}}));
        assert_eq!(old[0].label, "5h");
        assert_eq!(
            Usage {
                plan: String::new(),
                limits
            }
            .peak(),
            100.0
        );
    }

    #[test]
    fn a_session_is_found_in_its_account_and_copied_to_another() {
        let home = std::env::temp_dir().join(format!("moater-move-{}", std::process::id()));
        let (src, dst) = (home.join(".claude-a"), home.join(".claude-b"));
        let id = "0f1e2d3c-aaaa-bbbb-cccc-000000000001";
        let project = src.join("projects").join("-r");
        std::fs::create_dir_all(project.join(id).join("subagents")).unwrap();
        std::fs::write(project.join(format!("{id}.jsonl")), "{}\n").unwrap();
        std::fs::write(project.join(id).join("subagents").join("s.jsonl"), "{}\n").unwrap();
        std::fs::create_dir_all(src.join("file-history").join(id)).unwrap();
        std::fs::write(src.join("file-history").join(id).join("f@v1"), "x").unwrap();
        let accounts = vec![
            Account { name: "b".into(), dir: Some(dst.clone()), hidden: false },
            Account { name: "a".into(), dir: Some(src.clone()), hidden: false },
        ];
        let (owner, folder) = find_session(&home, &accounts, id).unwrap();
        assert_eq!((owner, folder.as_str()), (1, "-r"));
        assert!(find_session(&home, &accounts, "../x").is_none());
        assert_eq!(session_project(&src, id).as_deref(), Some("-r"));
        assert_eq!(session_project(&dst, id), None);

        copy_session(&src, &dst, &folder, id).unwrap();
        let moved = dst.join("projects").join("-r");
        assert!(moved.join(format!("{id}.jsonl")).is_file());
        assert!(moved.join(id).join("subagents").join("s.jsonl").is_file());
        assert!(dst.join("file-history").join(id).join("f@v1").is_file());
        // The source keeps its copy.
        assert!(project.join(format!("{id}.jsonl")).is_file());
        assert_eq!(accounts[0].command_resume(id), format!("env CLAUDE_CONFIG_DIR={} claude --resume {id}", dst.display()));
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn the_live_session_is_the_copy_claude_made_from_the_reported_one() {
        let live = |id: &str, account: usize, cwd: &str, from: Option<&str>| LiveSession {
            id: id.into(),
            pid: 0,
            account,
            cwd: PathBuf::from(cwd),
            forked_from: from.map(str::to_string),
        };
        let old = "aa-1";
        let pick = |live: &[LiveSession]| pick_live(old, Path::new("/r"), live).map(|l| (l.id, l.account));
        // The running process has the id herdr reports: its account owns the newest log.
        assert_eq!(pick(&[live(old, 2, "/r", None)]), Ok((old.to_string(), 2)));
        // Claude copied it to the account it runs with: the copy is the session now.
        let copied = [live("bb-2", 3, "/r", Some(old)), live("cc-3", 0, "/x", Some(old))];
        assert_eq!(pick(&copied), Ok(("bb-2".to_string(), 3)));
        // No running Claude knows the id: refuse, never move a log the pane does not use.
        assert!(pick(&[]).is_err());
        // Two copies in the same folder: refuse, do not guess.
        assert!(pick(&[live("bb-2", 1, "/r", Some(old)), live("dd-4", 3, "/r", Some(old))]).is_err());
    }

    #[test]
    fn times_parse_with_offsets() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_time("2000-03-01T00:00:00+00:00"), Some(951_868_800));
        assert_eq!(parse_time("2000-03-01T02:30:00.5+02:30"), Some(951_868_800));
        assert_eq!(parse_time("bad"), None);
    }
}
