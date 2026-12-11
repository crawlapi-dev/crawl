//! The spinner of one page and the bar of many, on stderr, for a person at a terminal; and a
//! quiet periodic heartbeat on stderr for long non-TTY/agent batches so idle watchdogs see life.

use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

use crate::output;

const TICK: Duration = Duration::from_millis(100);
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

struct Heartbeat {
    started: Instant,
    last: Instant,
    interval: Duration,
    done: u64,
    last_reported: u64,
    total: Option<u64>,
}

pub struct Progress {
    bar: Option<ProgressBar>,
    heartbeat: Option<Heartbeat>,
}

/// Shown only when stderr is a terminal, `-q` is off and no agent is reading.
pub fn wanted(quiet: bool, agent: bool) -> bool {
    !quiet && !agent && output::stderr_is_tty()
}

impl Progress {
    pub fn hidden() -> Progress {
        Progress {
            bar: None,
            heartbeat: None,
        }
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
        Progress {
            bar: Some(bar),
            heartbeat: None,
        }
    }

    pub fn bar(shown: bool, quiet: bool, total: Option<u64>) -> Progress {
        if shown {
            let bar = ProgressBar::with_draw_target(total, ProgressDrawTarget::stderr());
            let template = if total.is_some() {
                "{bar:30} {pos}/{len} · {msg} · {elapsed}"
            } else {
                "{spinner} {pos} pages · {msg} · {elapsed}"
            };
            bar.set_style(ProgressStyle::with_template(template).expect("a fixed template parses"));
            bar.enable_steady_tick(TICK);
            return Progress {
                bar: Some(bar),
                heartbeat: None,
            };
        }
        if quiet {
            return Progress::hidden();
        }
        Self::heartbeat_every(total, HEARTBEAT_INTERVAL)
    }

    pub(crate) fn heartbeat_every(total: Option<u64>, interval: Duration) -> Progress {
        let now = Instant::now();
        Progress {
            bar: None,
            heartbeat: Some(Heartbeat {
                started: now,
                last: now,
                interval,
                done: 0,
                last_reported: 0,
                total,
            }),
        }
    }

    pub fn advance(&mut self, message: String) {
        if let Some(bar) = &self.bar {
            bar.inc(1);
            bar.set_message(message);
            return;
        }
        if let Some(line) = self.heartbeat_line(&message, Instant::now()) {
            output::note(output::DIM, "·", &line);
        }
    }

    fn heartbeat_line(&mut self, message: &str, now: Instant) -> Option<String> {
        let hb = self.heartbeat.as_mut()?;
        hb.done += 1;
        if hb.done == hb.last_reported || now.duration_since(hb.last) < hb.interval {
            return None;
        }
        hb.last = now;
        hb.last_reported = hb.done;
        let count = match hb.total {
            Some(total) => format!(
                "{}/{}",
                crate::report::grouped(hb.done),
                crate::report::grouped(total)
            ),
            None => format!("{} pages", crate::report::grouped(hb.done)),
        };
        Some(format!(
            "{count} · {message} · {}",
            crate::report::seconds(now.duration_since(hb.started))
        ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_tty_heartbeat_emits_only_once_per_interval() {
        let mut progress = Progress::heartbeat_every(Some(2_000), Duration::from_secs(15));
        let start = progress.heartbeat.as_ref().unwrap().started;

        assert!(
            progress
                .heartbeat_line("1 read · 0 failed", start)
                .is_none()
        );
        assert!(
            progress
                .heartbeat_line("2 read · 0 failed", start + Duration::from_secs(14))
                .is_none()
        );
        let line = progress
            .heartbeat_line("3 read · 0 failed", start + Duration::from_secs(15))
            .expect("heartbeat fires at interval");
        assert!(
            line.starts_with("3/2,000 · 3 read · 0 failed · 15.0s"),
            "{line}"
        );
        assert!(
            progress
                .heartbeat_line("4 read · 0 failed", start + Duration::from_secs(20))
                .is_none()
        );
    }
}
