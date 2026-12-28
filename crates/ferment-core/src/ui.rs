//! Homebrew-style terminal output: `==>` headings, `Warning:` and `Error:`.

use std::io::{IsTerminal as _, Write as _};
use std::sync::OnceLock;

/// Who reads fm's output, decided once at start-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// `--agent` or `FERMENT_AGENT`: one JSON line on stdout, no colors,
    /// no progress, no prompts.
    Agent,
    /// A person at a terminal: colors and progress bars (on stderr).
    Tty,
    /// Piped or redirected: plain output, byte for byte what brew prints.
    Plain,
}

static MODE: OnceLock<Mode> = OnceLock::new();
static QUIET: OnceLock<bool> = OnceLock::new();

/// Set the mode once, from the parsed arguments; later calls do nothing.
pub fn init(agent: bool, quiet: bool) {
    if agent {
        let _ = MODE.set(Mode::Agent);
    }
    let _ = QUIET.set(quiet);
}

pub fn mode() -> Mode {
    *MODE.get_or_init(|| {
        if std::io::stderr().is_terminal() {
            Mode::Tty
        } else {
            Mode::Plain
        }
    })
}

/// Progress bars: only for a person at a terminal who did not ask for quiet.
pub fn progress_enabled() -> bool {
    mode() == Mode::Tty
        && !QUIET.get().copied().unwrap_or(false)
        && std::env::var_os("HOMEBREW_NO_PROGRESS").is_none()
}

fn color_enabled(stream_is_tty: bool) -> bool {
    if mode() == Mode::Agent {
        return false;
    }
    static FORCED: OnceLock<Option<bool>> = OnceLock::new();
    let forced = *FORCED.get_or_init(|| {
        if std::env::var_os("HOMEBREW_NO_COLOR").is_some() || std::env::var_os("NO_COLOR").is_some()
        {
            Some(false)
        } else if std::env::var_os("HOMEBREW_COLOR").is_some() {
            Some(true)
        } else {
            None
        }
    });
    forced.unwrap_or(stream_is_tty)
}

pub fn stdout_color() -> bool {
    color_enabled(std::io::stdout().is_terminal())
}

pub fn stderr_color() -> bool {
    color_enabled(std::io::stderr().is_terminal())
}

pub fn emoji() -> bool {
    mode() != Mode::Agent && std::env::var_os("HOMEBREW_NO_EMOJI").is_none()
}

/// A line on standard output that never panics: with `panic = "abort"`, a
/// `println!` to a closed pipe (`fm uninstall x | head -1`) would stop an
/// install or uninstall halfway.
pub fn say(text: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stdout().lock(), "{text}");
}

/// Whether messages about downloads belong on standard output. Piped output
/// is for a program (`fm info --json=v2 | jq`), so there they go to standard
/// error, as in brew. In agent mode they are part of the reply.
fn downloads_on_stdout() -> bool {
    mode() == Mode::Agent || std::io::stdout().is_terminal()
}

/// A line about a download.
pub fn say_download(text: std::fmt::Arguments<'_>) {
    if downloads_on_stdout() {
        say(text);
    } else {
        let _ = writeln!(std::io::stderr().lock(), "{text}");
    }
}

/// `==> title` for a batch of downloads.
pub fn ohai_download(title: &str) {
    if downloads_on_stdout() {
        ohai(title);
    } else {
        ohai_stderr(title);
    }
}

/// [`say`] without the line break.
pub fn put(text: std::fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_fmt(text);
    let _ = out.flush();
}

/// `==> title` in bold blue arrows, on standard output.
pub fn ohai(title: &str) {
    let mut out = std::io::stdout().lock();
    let _ = if stdout_color() {
        writeln!(out, "\x1b[34m==>\x1b[0m \x1b[1m{title}\x1b[0m")
    } else {
        writeln!(out, "==> {title}")
    };
}

/// `==> title` on standard error, for commands whose standard output
/// belongs to another program (`fm exec`).
pub fn ohai_stderr(title: &str) {
    let mut out = std::io::stderr().lock();
    let _ = if stderr_color() {
        writeln!(out, "\x1b[34m==>\x1b[0m \x1b[1m{title}\x1b[0m")
    } else {
        writeln!(out, "==> {title}")
    };
}

/// `==> title` in bold green arrows, used for successful completion.
pub fn oh1(title: &str) {
    let mut out = std::io::stdout().lock();
    let _ = if stdout_color() {
        writeln!(out, "\x1b[32m==>\x1b[0m \x1b[1m{title}\x1b[0m")
    } else {
        writeln!(out, "==> {title}")
    };
}

static WARNINGS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static ERRORS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn record(list: &std::sync::Mutex<Vec<String>>, message: &str) {
    if mode() == Mode::Agent
        && let Ok(mut list) = list.lock()
    {
        list.push(message.to_owned());
    }
}

/// The warnings and errors printed so far, for the agent envelope.
pub fn take_reported() -> (Vec<String>, Vec<String>) {
    let take = |list: &std::sync::Mutex<Vec<String>>| {
        list.lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default()
    };
    (take(&WARNINGS), take(&ERRORS))
}

pub fn warn(message: &str) {
    record(&WARNINGS, message);
    let mut err = std::io::stderr().lock();
    let _ = if stderr_color() {
        writeln!(err, "\x1b[4;33mWarning\x1b[0m: {message}")
    } else {
        writeln!(err, "Warning: {message}")
    };
}

pub fn error(message: &str) {
    record(&ERRORS, message);
    let mut err = std::io::stderr().lock();
    let _ = if stderr_color() {
        writeln!(err, "\x1b[4;31mError\x1b[0m: {message}")
    } else {
        writeln!(err, "Error: {message}")
    };
}

/// Format a byte count the way Homebrew's `disk_usage_readable` does.
pub fn human_size(bytes: u64) -> String {
    let (value, unit) = if bytes >= 1_073_741_824 {
        (bytes as f64 / 1_073_741_824.0, "GB")
    } else if bytes >= 1_048_576 {
        (bytes as f64 / 1_048_576.0, "MB")
    } else if bytes >= 1024 {
        (bytes as f64 / 1024.0, "KB")
    } else {
        return format!("{bytes}B");
    };
    let rounded = (value * 10.0).round() / 10.0;
    if rounded.fract() == 0.0 {
        format!("{}{unit}", rounded as u64)
    } else {
        format!("{rounded:.1}{unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::human_size;

    #[test]
    fn human_size_matches_homebrew_rounding() {
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_size(4 * 1024 * 1024 + 500 * 1024), "4.5MB");
        assert_eq!(human_size(2 * 1024), "2KB");
    }
}
