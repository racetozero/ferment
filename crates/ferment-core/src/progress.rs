//! Download progress bars on standard error, for a person at a terminal
//! (see [`crate::ui::progress_enabled`]). Without one, every call does
//! nothing, so piped and agent output stay exactly as before.

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};

/// The bars of one batch of downloads.
pub struct Bars(Option<MultiProgress>);

/// The bar of one download. It leaves the screen when dropped, so a
/// download that stops on an error never leaves a bar behind.
pub struct Bar(Option<ProgressBar>);

impl Bar {
    pub fn inc(&self, bytes: usize) {
        if let Some(bar) = &self.0 {
            bar.inc(bytes as u64);
        }
    }
}

impl Drop for Bar {
    fn drop(&mut self) {
        if let Some(bar) = &self.0 {
            bar.finish_and_clear();
        }
    }
}

impl Bars {
    pub fn start() -> Bars {
        Bars(
            crate::ui::progress_enabled()
                .then(|| MultiProgress::with_draw_target(ProgressDrawTarget::stderr_with_hz(10))),
        )
    }

    /// A bar for one download that already has `have` bytes; `rest` is the
    /// size of what is still to come, when known.
    pub fn add(&self, name: &str, have: u64, rest: Option<u64>) -> Bar {
        let Some(bars) = &self.0 else {
            return Bar(None);
        };
        let bar = match rest {
            Some(rest) => ProgressBar::new(have + rest).with_style(
                ProgressStyle::with_template(
                    "{prefix:>24.bold} {bar:28.cyan/blue} {bytes:>9}/{total_bytes:<9} {bytes_per_sec:>11}",
                )
                .unwrap_or_else(|_| ProgressStyle::default_bar())
                .progress_chars("━╸ "),
            ),
            None => ProgressBar::new_spinner().with_style(
                ProgressStyle::with_template("{prefix:>24.bold} {spinner} {bytes:>9} {bytes_per_sec:>11}")
                    .unwrap_or_else(|_| ProgressStyle::default_spinner()),
            ),
        };
        let name: String = name.chars().take(24).collect();
        let bar = bars.add(bar.with_prefix(name).with_position(have));
        // The bytes from an earlier run do not count for the speed.
        bar.reset_eta();
        Bar(Some(bar))
    }

    /// Run `f` with the bars hidden, so lines it prints are not torn.
    pub fn suspend<R>(&self, f: impl FnOnce() -> R) -> R {
        match &self.0 {
            Some(bars) => bars.suspend(f),
            None => f(),
        }
    }
}

impl Drop for Bars {
    fn drop(&mut self) {
        if let Some(bars) = &self.0 {
            let _ = bars.clear();
        }
    }
}
