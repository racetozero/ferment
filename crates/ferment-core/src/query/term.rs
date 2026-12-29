//! Terminal formatting that matches brew's `Formatter` and `Tty` helpers:
//! column layout, install-status marks and the terminal width.

use std::io::IsTerminal as _;
use std::sync::{LazyLock, OnceLock};

pub fn stdout_is_tty() -> bool {
    static TTY: OnceLock<bool> = OnceLock::new();
    *TTY.get_or_init(|| std::io::stdout().is_terminal())
}

/// Terminal width as brew finds it: `COLUMNS`, then the window size of
/// standard input (brew's `stty size`), then of standard output or error
/// (brew's `tput cols`), then 80.
pub fn width() -> usize {
    static WIDTH: OnceLock<usize> = OnceLock::new();
    *WIDTH.get_or_init(|| {
        if let Some(columns) = std::env::var("COLUMNS")
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            return columns;
        }
        [
            rustix::stdio::stdin(),
            rustix::stdio::stdout(),
            rustix::stdio::stderr(),
        ]
        .into_iter()
        .find_map(|fd| rustix::termios::tcgetwinsize(fd).ok())
        .map(|size| usize::from(size.ws_col))
        .filter(|cols: &usize| *cols > 0)
        .unwrap_or(80)
    })
}

/// Visible length of a string: characters outside ANSI escape sequences.
pub fn visible_len(text: &str) -> usize {
    let mut length = 0;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            length += 1;
        }
    }
    length
}

/// brew's `Formatter.columns`: one item per line when stdout is not a
/// terminal, else columns filled top to bottom. The result ends with `\n`.
pub fn columns(items: &[String]) -> String {
    let one_per_line = || {
        let mut out = items.join("\n");
        out.push('\n');
        out
    };
    if items.is_empty() || !stdout_is_tty() {
        return one_per_line();
    }
    let gap = 2;
    let console = width();
    let lengths: Vec<usize> = items.iter().map(|item| visible_len(item)).collect();
    let longest = lengths.iter().copied().max().unwrap_or(0);
    let mut cols = (console + gap) / (longest + gap);
    if cols < 2 {
        return one_per_line();
    }
    let rows = items.len().div_ceil(cols);
    cols = items.len().div_ceil(rows);
    let col_width = (console + gap) / cols - gap;
    let mut out = String::new();
    for row in 0..rows {
        let indices: Vec<usize> = (row..items.len()).step_by(rows).collect();
        for (position, index) in indices.iter().enumerate() {
            out.push_str(&items[*index]);
            if position + 1 < indices.len() {
                out.push_str(&" ".repeat(col_width.saturating_sub(lengths[*index]) + gap));
            }
        }
        out.push('\n');
    }
    out
}

fn color() -> bool {
    crate::ui::stdout_color()
}

fn paint(code: &str, text: &str) -> String {
    if color() {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

fn bold() -> &'static str {
    if color() { "\x1b[1m" } else { "" }
}

fn reset() -> &'static str {
    if color() { "\x1b[0m" } else { "" }
}

/// `name ✔` in bold on a terminal (`name (installed)` with
/// `HOMEBREW_NO_EMOJI`); the plain name otherwise.
pub fn pretty_installed(name: &str) -> String {
    if !stdout_is_tty() {
        name.to_owned()
    } else if !crate::ui::emoji() {
        paint("32", &format!("{}{name} (installed){}", bold(), reset()))
    } else {
        format!("{}{name} {}{}", bold(), paint("32", "✔"), reset())
    }
}

/// The bold name brew prints for a package that is not installed.
pub fn pretty_unmarked(name: &str) -> String {
    if stdout_is_tty() && color() {
        format!("\x1b[1m{name}\x1b[0m")
    } else {
        name.to_owned()
    }
}

/// `name ✘` for a dependency that is needed but not installed.
pub fn pretty_uninstalled(name: &str) -> String {
    if !stdout_is_tty() {
        name.to_owned()
    } else if !crate::ui::emoji() {
        paint("31", &format!("{}{name} (uninstalled){}", bold(), reset()))
    } else {
        format!("{}{name} {}{}", bold(), paint("31", "✘"), reset())
    }
}

/// `name ↑` for an installed but outdated package.
pub fn pretty_upgradable(name: &str) -> String {
    if !stdout_is_tty() {
        name.to_owned()
    } else if !crate::ui::emoji() {
        format!("{}{name} (upgradable){}", bold(), reset())
    } else {
        format!("{}{name} {}{}", bold(), paint("32", "↑"), reset())
    }
}

/// A green `✔` (colour only on a terminal).
pub fn success_mark() -> String {
    paint("32", "✔")
}

/// A red `✘` (colour only on a terminal).
pub fn error_mark() -> String {
    paint("31", "✘")
}

/// Deprecated or disabled suffixes that brew adds on a terminal.
pub fn lifecycle_suffix(deprecated: bool, disabled: bool) -> String {
    if !stdout_is_tty() {
        String::new()
    } else if disabled {
        format!(" {}", paint("31", "(disabled)"))
    } else if deprecated {
        format!(" {}", paint("33", "(deprecated)"))
    } else {
        String::new()
    }
}

/// `==> title` as a string (blue arrow and bold title on a terminal), as
/// brew's `ohai_title`, truncated to the terminal width on a terminal.
pub fn ohai_title(title: &str) -> String {
    headline(title, "34")
}

/// `==> title` with a green arrow, as brew's `oh1_title`.
pub fn oh1_title(title: &str) -> String {
    headline(title, "32")
}

fn headline(title: &str, arrow_color: &str) -> String {
    let title = if stdout_is_tty() && std::env::var_os("HOMEBREW_VERBOSE").is_none() {
        let limit = width().saturating_sub(4);
        let mut visible = 0;
        let mut cut = title.len();
        let mut in_escape = false;
        for (at, ch) in title.char_indices() {
            if ch == '\x1b' {
                in_escape = true;
            } else if in_escape {
                in_escape = !ch.is_ascii_alphabetic();
            } else {
                if visible == limit {
                    cut = at;
                    break;
                }
                visible += 1;
            }
        }
        &title[..cut]
    } else {
        title
    };
    if color() {
        format!("\x1b[{arrow_color}m==>\x1b[0m \x1b[1m{title}\x1b[0m")
    } else {
        format!("==> {title}")
    }
}

/// Underlined URL on a terminal, as brew's `Formatter.url`.
pub fn url(text: &str) -> String {
    if color() {
        format!("\x1b[4m{text}\x1b[24m")
    } else {
        text.to_owned()
    }
}

/// Format Unix seconds in UTC with a `strftime` pattern.
pub fn utc_time(seconds: u64, format: &str) -> Option<String> {
    let time = jiff::Timestamp::from_second(i64::try_from(seconds).ok()?).ok()?;
    Some(time.strftime(format).to_string())
}

/// The local time zone, read from `/etc/localtime`.
pub(crate) static LOCAL_ZONE: LazyLock<jiff::tz::TimeZone> = LazyLock::new(|| {
    std::fs::read("/etc/localtime")
        .ok()
        .and_then(|data| jiff::tz::TimeZone::tzif("localtime", &data).ok())
        .unwrap_or(jiff::tz::TimeZone::UTC)
});

/// Today's date in the local time zone, `YYYY-MM-DD`.
pub fn local_date() -> String {
    LOCAL_ZONE
        .to_datetime(jiff::Timestamp::now())
        .date()
        .to_string()
}

/// `YYYY-MM-DD` plus `months`, clamped to the month's last day (Ruby's `Date#>>`).
pub fn add_months(date: &str, months: i32) -> Option<String> {
    let date: jiff::civil::Date = date.parse().ok()?;
    Some(
        date.checked_add(jiff::Span::new().months(months))
            .ok()?
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_length_skips_escapes() {
        assert_eq!(visible_len("\x1b[1mwget \x1b[32m✔\x1b[0m\x1b[0m"), 6);
    }
}
