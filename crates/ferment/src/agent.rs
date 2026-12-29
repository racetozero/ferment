//! Agent mode (`--agent` or `FERMENT_AGENT=1`): exactly one compact JSON
//! line on stdout, success or failure, so a coding agent parses one stream.
//!
//! ```json
//! {"ok":true,"command":"info","data":{...},"meta":{"exit_code":0}}
//! {"ok":false,"command":"install","error":{"code":"not_found","message":"...","fix":"..."},"meta":{"exit_code":4}}
//! ```
//!
//! Everything a command or its child processes write to stdout goes to a
//! temporary file instead; it becomes `data` (parsed when it is JSON, else
//! `{"lines": [...]}`). Standard error is left alone for logs.

use serde_json::{Value, json};
use std::io::{Read as _, Seek as _, Write as _};
use std::os::fd::{AsFd as _, OwnedFd};

/// What went wrong, for an agent to branch on. Exit codes follow scent's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    Internal,
    Permission,
    Invalid,
    ConfirmationRequired,
    NotFound,
    Network,
    Busy,
    Untrusted,
    Unsupported,
}

impl Code {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Code::Internal => "internal",
            Code::Permission => "permission",
            Code::Invalid => "invalid",
            Code::ConfirmationRequired => "confirmation_required",
            Code::NotFound => "not_found",
            Code::Network => "network",
            Code::Busy => "busy",
            Code::Untrusted => "untrusted",
            Code::Unsupported => "unsupported",
        }
    }

    pub fn exit(self) -> u8 {
        match self {
            Code::Internal => 1,
            Code::Permission => 2,
            Code::Invalid | Code::ConfirmationRequired => 3,
            Code::NotFound => 4,
            Code::Network => 5,
            Code::Unsupported => 6,
            Code::Busy => 7,
            Code::Untrusted => 8,
        }
    }
}

/// An error that needs a specific code; anything else is classified by
/// [`classify`].
#[derive(Debug)]
pub struct Failure {
    pub code: Code,
    pub message: String,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

/// The code of an error from its type, or else from brew's message shapes.
pub fn classify(error: &anyhow::Error) -> Code {
    if let Some(failure) = error.downcast_ref::<Failure>() {
        return failure.code;
    }
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::PermissionDenied)
    }) {
        return Code::Permission;
    }
    let text = format!("{error:#}");
    let has = |needle: &str| text.contains(needle);
    // "does not exist in ferment" is checked before the not-found "does not exist".
    if has("Invalid usage") || has("invalid option") || has("is not a formula or cask name") {
        Code::Invalid
    } else if has("not implemented in this version of ferment")
        || has("not supported by")
        || has("does not exist in ferment")
    {
        Code::Unsupported
    } else if has("No available formula")
        || has("No available cask")
        || has("is unavailable")
        || has("No such keg")
        || has("is not installed")
        || has("does not exist")
    {
        Code::NotFound
    } else if has("untrusted tap") {
        Code::Untrusted
    } else if has("process is installing") || has("right now. Wait for it") {
        Code::Busy
    } else if has("error sending request") || has("Check your network") || has("HTTP 5") {
        Code::Network
    } else {
        Code::Internal
    }
}

/// Split ferment's error text into what happened and how to fix it: the
/// fix is the last sentence when it tells the user what to do, or the lines
/// after the first.
pub fn split_fix(text: &str) -> (String, Option<String>) {
    const DO: &[&str] = &[
        "Run ",
        "Check ",
        "Install ",
        "Set ",
        "Use ",
        "Move ",
        "Remove ",
        "Fix ",
        "Search ",
        "Pass ",
        "Wait ",
        "Update ",
        "Reinstall ",
        "Make ",
        "Add ",
        "Choose ",
        "Report ",
        "Try ",
        "Unset ",
        "Ask ",
        "Delete ",
    ];
    if let Some((first, rest)) = text.split_once('\n') {
        let rest = rest.trim();
        if !rest.is_empty() {
            return (first.trim().to_owned(), Some(rest.to_owned()));
        }
    }
    let text = text.trim();
    for (index, _) in text
        .match_indices(". ")
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let tail = &text[index + 2..];
        if DO.iter().any(|verb| tail.starts_with(verb)) {
            return (text[..=index].to_owned(), Some(tail.to_owned()));
        }
    }
    (text.to_owned(), None)
}

/// Standard output, moved aside while a command runs in agent mode.
pub struct Capture {
    real: OwnedFd,
    file: std::fs::File,
}

impl Capture {
    /// Point fd 1 at a temporary file; the real stdout is kept for the
    /// envelope.
    pub fn start() -> std::io::Result<Capture> {
        let real = std::io::stdout().as_fd().try_clone_to_owned()?;
        let file = tempfile::tempfile()?;
        rustix::stdio::dup2_stdout(&file)?;
        Ok(Capture { real, file })
    }

    /// Everything the command wrote to stdout.
    fn take(mut self) -> (std::fs::File, String) {
        let _ = std::io::stdout().flush();
        let mut text = String::new();
        let _ = self.file.rewind();
        let _ = self.file.read_to_string(&mut text);
        (std::fs::File::from(self.real), text)
    }
}

fn data_of(text: &str) -> Value {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Value::Null;
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| {
        json!({
            "lines": trimmed
                .lines()
                .map(str::trim_end)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
        })
    })
}

/// Write the one envelope for `result` and return the exit code.
pub fn finish(capture: Capture, command: &str, result: &anyhow::Result<u8>) -> u8 {
    let (mut real, text) = capture.take();
    let (warnings, errors) = ferment_core::ui::take_reported();
    // A command that reported errors and kept going (one of several
    // packages failed) failed too, with the first error as its cause.
    let result = match result {
        Ok(code) if *code != 0 && !errors.is_empty() => &Err(anyhow::anyhow!(errors[0].clone())),
        other => other,
    };
    let (envelope, code) = match result {
        Ok(code) => (
            json!({
                "ok": true,
                "command": command,
                "data": data_of(&text),
                "meta": { "exit_code": code },
            }),
            *code,
        ),
        Err(error) => {
            let kind = classify(error);
            let (message, fix) = split_fix(&format!("{error:#}"));
            let mut detail = json!({ "code": kind.name(), "message": message });
            if let Some(fix) = fix {
                detail["fix"] = Value::String(fix);
            }
            let mut envelope = json!({
                "ok": false,
                "command": command,
                "error": detail,
                "meta": { "exit_code": kind.exit() },
            });
            if !text.trim().is_empty() {
                envelope["data"] = data_of(&text);
            }
            (envelope, kind.exit())
        }
    };
    let mut envelope = envelope;
    if !warnings.is_empty() {
        envelope["meta"]["warnings"] = json!(warnings);
    }
    if !errors.is_empty() {
        envelope["meta"]["errors"] = json!(errors);
    }
    let _ = writeln!(real, "{envelope}");
    let _ = real.flush();
    code
}

/// The flag that makes a command print JSON, when it has one, so agents get
/// structured `data` instead of lines.
pub fn json_flag(command: &str, first_named: Option<&str>) -> Option<&'static str> {
    match command {
        "info" | "abv" | "outdated" => Some("--json=v2"),
        "doctor" | "dr" | "vulns" | "tap-info" => Some("--json"),
        "services" if matches!(first_named, None | Some("list")) => Some("--json"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_split_into_message_and_fix() {
        assert_eq!(
            split_fix(
                "No available formula with the name \"wgt\".\nSearch for it with `fm search wgt`"
            ),
            (
                "No available formula with the name \"wgt\".".to_owned(),
                Some("Search for it with `fm search wgt`".to_owned())
            )
        );
        assert_eq!(
            split_fix("the index is stale. Run `fm update` and try again"),
            (
                "the index is stale.".to_owned(),
                Some("Run `fm update` and try again".to_owned())
            )
        );
        assert_eq!(
            split_fix("plain failure"),
            ("plain failure".to_owned(), None)
        );
    }

    #[test]
    fn errors_get_codes() {
        let code = |text: &str| classify(&anyhow::anyhow!(text.to_owned()));
        assert_eq!(
            code("No available formula with the name \"x\"."),
            Code::NotFound
        );
        assert_eq!(code("Invalid usage: Unknown command: fm x"), Code::Invalid);
        assert_eq!(
            code("Refusing to load formula a/b/c from untrusted tap a/b."),
            Code::Untrusted
        );
        assert_eq!(
            code("The command `fm x` does not exist in ferment."),
            Code::Unsupported
        );
        assert_eq!(
            code("Cask 'x' is unavailable: No Cask with this name exists."),
            Code::NotFound
        );
        assert_eq!(code("something else"), Code::Internal);
        let typed = anyhow::Error::new(Failure {
            code: Code::ConfirmationRequired,
            message: "x".into(),
        });
        assert_eq!(classify(&typed), Code::ConfirmationRequired);
    }

    #[test]
    fn data_is_json_or_lines() {
        assert_eq!(data_of("{\"a\":1}\n"), json!({"a": 1}));
        assert_eq!(data_of("jq\nwget\n"), json!({"lines": ["jq", "wget"]}));
        assert_eq!(data_of(""), Value::Null);
    }
}
