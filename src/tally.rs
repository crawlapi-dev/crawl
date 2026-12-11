//! How a run of many pages ended: its counts, the summary line, and its one exit code.

use std::time::{Duration, Instant};

use crate::codes::Exit;
use crate::engine::Run;
use crate::output;
use crate::report;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Auth,
    Credits,
    Budget,
    Interrupted,
}

#[derive(Default)]
pub struct Tally {
    pub ok: u64,
    pub walls: u64,
    pub failed: u64,
    /// Read by an earlier run into the folder.
    pub skipped_ok: u64,
    /// Failed for good in an earlier run into the folder.
    pub skipped_failed: u64,
    pub classes: Vec<Exit>,
    /// Files given a hash of their URL because another URL held their path.
    pub renamed: u64,
}

impl Tally {
    pub fn skipped(&self) -> u64 {
        self.skipped_ok + self.skipped_failed
    }
}

pub fn summary(run: &Run, tally: &Tally, started: Instant, stop: Option<Stop>, note: Option<&str>) {
    let ms = started.elapsed().as_millis() as u64;
    if run.json {
        let mut obj = serde_json::json!({
            "ok": tally.ok,
            "failed": tally.failed,
            "skipped": tally.skipped(),
            "credits": run.budget.spent,
            "remaining": run.remaining,
            "ms": ms,
        });
        if tally.walls > 0 {
            obj["walls"] = serde_json::json!(tally.walls);
        }
        if tally.skipped_failed > 0 {
            obj["skipped_failed"] = serde_json::json!(tally.skipped_failed);
        }
        if tally.renamed > 0 {
            obj["renamed"] = serde_json::json!(tally.renamed);
        }
        if let Some(reason) = note {
            obj["stopped"] = serde_json::json!(reason);
        }
        output::json_line(&serde_json::json!({"summary": obj}));
        return;
    }
    if run.quiet {
        return;
    }
    let (style, mark) = verdict(tally, stop);
    output::note(style, mark, &summary_line(run, tally, ms, note));
}

/// A tick only for a run that read what it was given: none failed, nothing stopped it.
fn verdict(tally: &Tally, stop: Option<Stop>) -> (anstyle::Style, &'static str) {
    if tally.failed == 0 && stop.is_none() {
        (output::OK, "✓")
    } else {
        (output::WARN, "!")
    }
}

fn summary_line(run: &Run, tally: &Tally, ms: u64, note: Option<&str>) -> String {
    let walls = match tally.walls {
        0 => String::new(),
        1 => " (1 wall)".to_owned(),
        n => format!(" ({} walls)", report::grouped(n)),
    };
    let skipped = match tally.skipped_failed {
        0 => String::new(),
        failed => format!(
            " ({} done, {} failed for good)",
            report::grouped(tally.skipped_ok),
            report::grouped(failed)
        ),
    };
    let left = run
        .remaining
        .map(|left| format!(" · {} left", report::grouped(left)))
        .unwrap_or_default();
    let tail = note
        .map(|reason| format!(" · {reason}"))
        .unwrap_or_default();
    let saved = match (&run.dir, tally.renamed) {
        (None, _) => String::new(),
        (Some(dir), 0) => format!(" · saved under {}", dir.display()),
        (Some(dir), renamed) => format!(
            " · saved under {} ({} renamed: their paths collided)",
            dir.display(),
            report::grouped(renamed)
        ),
    };
    format!(
        "{} read{walls} · {} failed · {} skipped{skipped} · {}{left} · {}{tail}{saved}",
        report::grouped(tally.ok),
        report::grouped(tally.failed),
        report::grouped(tally.skipped()),
        report::credits(run.budget.spent),
        report::seconds(Duration::from_millis(ms)),
    )
}

pub fn exit_of(stop: Option<Stop>, tally: &Tally) -> Exit {
    match stop {
        Some(Stop::Interrupted) => return Exit::Interrupted,
        Some(Stop::Auth) => return Exit::Auth,
        Some(Stop::Credits | Stop::Budget) => return Exit::Credits,
        None => {}
    }
    let Some(first) = tally.classes.first() else {
        return Exit::Ok;
    };
    if tally.ok == 0 && tally.classes.iter().all(|class| class == first) {
        *first
    } else {
        Exit::Partial
    }
}

pub fn progress_line(tally: &Tally) -> String {
    format!(
        "{} read · {} failed · {} skipped",
        report::grouped(tally.ok),
        report::grouped(tally.failed),
        report::grouped(tally.skipped())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tally(ok: u64, classes: &[Exit]) -> Tally {
        Tally {
            ok,
            failed: classes.len() as u64,
            classes: classes.to_vec(),
            ..Tally::default()
        }
    }

    #[test]
    fn a_run_exits_by_what_stopped_it_or_by_how_its_pages_ended() {
        assert_eq!(exit_of(None, &tally(3, &[])), Exit::Ok);
        assert_eq!(exit_of(None, &tally(2, &[Exit::Final])), Exit::Partial);
        assert_eq!(
            exit_of(None, &tally(0, &[Exit::Later, Exit::Later])),
            Exit::Later
        );
        assert_eq!(
            exit_of(None, &tally(0, &[Exit::Later, Exit::Final])),
            Exit::Partial
        );
        assert_eq!(exit_of(Some(Stop::Budget), &tally(5, &[])), Exit::Credits);
        assert_eq!(exit_of(Some(Stop::Auth), &tally(5, &[])), Exit::Auth);
        assert_eq!(
            exit_of(Some(Stop::Interrupted), &tally(0, &[])),
            Exit::Interrupted
        );
    }

    #[test]
    fn only_a_run_nothing_stopped_or_failed_gets_a_tick() {
        assert_eq!(verdict(&tally(3, &[]), None).1, "✓");
        assert_eq!(verdict(&tally(3, &[Exit::Final]), None).1, "!");
        for stop in [Stop::Interrupted, Stop::Auth, Stop::Credits, Stop::Budget] {
            assert_eq!(verdict(&tally(3, &[]), Some(stop)), (output::WARN, "!"));
        }
    }

    #[test]
    fn a_summary_tells_what_was_skipped_billed_and_saved_where() {
        let mut run = crate::engine::tests::run(None);
        run.dir = Some("out".into());
        run.budget.spent = 150;
        let counted = Tally {
            ok: 150,
            skipped_ok: 176,
            skipped_failed: 4,
            renamed: 2,
            ..Tally::default()
        };

        let line = summary_line(
            &run,
            &counted,
            1_000,
            Some("hit --max-pages 150 (16 more links queued)"),
        );

        assert_eq!(
            line,
            "150 read · 0 failed · 180 skipped (176 done, 4 failed for good) · 150 credits · 1.0s · hit --max-pages 150 (16 more links queued) · saved under out (2 renamed: their paths collided)"
        );
    }
}
