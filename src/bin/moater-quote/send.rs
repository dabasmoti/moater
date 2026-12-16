//! Putting a quote and a comment into an agent pane's input, without pressing Enter.
//! moater-quote and moater share this file: it is the only code that types into a pane.

use std::process::{Command, Stdio};

use serde_json::Value;

use crate::quote;

/// A failed send. `partial`: some of the text is already in the agent input, so sending
/// again would type it twice.
#[derive(Debug)]
pub struct SendError {
    pub message: String,
    // moater-quote exits after any send, so only moater reads it.
    #[allow(dead_code)]
    pub partial: bool,
}

impl From<String> for SendError {
    fn from(message: String) -> Self {
        Self { message, partial: false }
    }
}

fn herdr(bin: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run herdr: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "herdr {} failed: {}",
            args[..2].join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Type `header`, the quote and the comment into pane `target`, without Enter. A Claude
/// pane gets one small paste per line so the text stays where the cursor is (see
/// `quote::line_inputs`); any other pane gets one paste, which no shell or agent runs as
/// keys.
pub fn send(bin: &str, target: &str, header: Option<&str>, quote: &[String], comment: &str) -> Result<(), SendError> {
    let info: Value = serde_json::from_str(&herdr(bin, &["pane", "get", target])?)
        .map_err(|e| format!("herdr pane get: bad JSON: {e}"))?;
    let field = |k: &str| {
        info.pointer(&format!("/result/pane/{k}"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    if field("agent") != "claude" {
        return Ok(herdr(bin, &["pane", "send-text", target, &quote::paste(header, quote, comment)]).map(drop)?);
    }
    // A raw newline can answer a permission prompt, so send nothing while Claude waits.
    if field("agent_status") == "blocked" {
        return Err(String::from("Claude waits for an answer; quote not sent").into());
    }
    for (i, part) in quote::line_inputs(header, quote, comment).iter().enumerate() {
        herdr(bin, &["pane", "send-text", target, part]).map_err(|message| SendError {
            message: if i > 0 { format!("{message}; part of the text is already in the input") } else { message },
            partial: i > 0,
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake herdr: `pane get` answers an idle Claude pane, `send-text` appends its text to
    /// a log and fails on call `fail_at`.
    fn fake_herdr(dir: &std::path::Path, fail_at: usize) -> String {
        let bin = dir.join("herdr");
        let log = dir.join("log");
        let script = format!(
            "#!/bin/sh\nif [ \"$2\" = get ]; then echo '{{\"result\":{{\"pane\":{{\"agent\":\"claude\",\"agent_status\":\"idle\"}}}}}}'; exit 0; fi\n\
             n=$(($(cat {log}.n 2>/dev/null || echo 0) + 1)); echo $n > {log}.n\n\
             [ $n -eq {fail_at} ] && exit 1\nprintf '%s' \"$4\" >> {log}\n",
            log = log.display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        bin.display().to_string()
    }

    #[test]
    fn a_failure_after_some_lines_says_text_is_already_in_the_input() {
        let dir = std::env::temp_dir().join(format!("moater-send-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = fake_herdr(&dir, 3);
        let err = send(&bin, "w:p", None, &["one".into(), "two".into()], "c").unwrap_err();
        assert!(err.partial, "{}", err.message);
        let bin = fake_herdr(&dir, 1);
        std::fs::remove_file(dir.join("log.n")).unwrap();
        let err = send(&bin, "w:p", None, &["one".into()], "c").unwrap_err();
        assert!(!err.partial, "{}", err.message);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
