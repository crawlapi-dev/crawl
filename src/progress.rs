//! The spinner of one page and the bar of many, on stderr, only for a person at a terminal.

use std::time::Duration;

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

const TICK: Duration = Duration::from_millis(100);

pub struct Progress {
    bar: Option<ProgressBar>,
}

/// Shown only when stderr is a terminal, `-q` is off and no agent is reading.
pub fn wanted(quiet: bool, agent: bool) -> bool {
    !quiet && !agent && crate::output::stderr_is_tty()
}

impl Progress {
    pub fn hidden() -> Progress {
        Progress { bar: None }
    }

    pub fn spinner(shown: bool, what: &str) -> Progress {
        if !shown {
            return Progress::hidden();
        }
        let bar = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr());
        bar.set_style(
            ProgressStyle::with_template("{spinner} reading {msg}… {elapsed_precise}")
                .expect("a fixed template parses"),
        );
        bar.set_message(what.to_owned());
        bar.enable_steady_tick(TICK);
        Progress { bar: Some(bar) }
    }

    pub fn bar(shown: bool, total: Option<u64>) -> Progress {
        if !shown {
            return Progress::hidden();
        }
        let bar = ProgressBar::with_draw_target(total, ProgressDrawTarget::stderr());
        let template = if total.is_some() {
            "{bar:30} {pos}/{len} · {msg} · {elapsed}"
        } else {
            "{spinner} {pos} pages · {msg} · {elapsed}"
        };
        bar.set_style(ProgressStyle::with_template(template).expect("a fixed template parses"));
        bar.enable_steady_tick(TICK);
        Progress { bar: Some(bar) }
    }

    pub fn advance(&self, message: String) {
        if let Some(bar) = &self.bar {
            bar.inc(1);
            bar.set_message(message);
        }
    }

    /// Runs `print` with the bar out of the way, so a line is not drawn over.
    pub fn suspend<R>(&self, print: impl FnOnce() -> R) -> R {
        match &self.bar {
            Some(bar) => bar.suspend(print),
            None => print(),
        }
    }

    pub fn finish(&self) {
        if let Some(bar) = &self.bar {
            bar.finish_and_clear();
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.finish();
    }
}
