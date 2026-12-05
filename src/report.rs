//! What a person reads on stderr: the receipt of a page and the account of a failure.

use std::time::Duration;

use crate::codes::{Exit, Surface};
use crate::output::{self, BAD, DIM, OK, WARN};
use crate::problem::Problem;
use crate::wire::Usage;

pub fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn credits(count: u64) -> String {
    format!(
        "{} credit{}",
        grouped(count),
        if count == 1 { "" } else { "s" }
    )
}

pub fn seconds(elapsed: Duration) -> String {
    format!("{:.1}s", elapsed.as_secs_f64())
}

const MAX_SHOWN_URL_CHARS: usize = 120;

/// The URL as people write it, on one line of a header: without its scheme (unless that is all
/// there is), each line break a space, cut at 120 characters. Other controls are `for_stderr`'s.
pub fn shown_url(url: &str) -> String {
    let bare = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .filter(|bare| !bare.is_empty())
        .unwrap_or(url);
    let mut shown: String = bare
        .chars()
        .take(MAX_SHOWN_URL_CHARS)
        .map(|ch| if matches!(ch, '\r' | '\n') { ' ' } else { ch })
        .collect();
    if bare.chars().nth(MAX_SHOWN_URL_CHARS).is_some() {
        shown.pop();
        shown.push('…');
    }
    shown
}

/// What a page cost and how long it took; with `--links`, how many it holds.
pub fn receipt(url: &str, usage: &Usage, elapsed: Duration, links: Option<usize>) {
    let counted = links
        .map(|count| format!(" · {count} link{}", if count == 1 { "" } else { "s" }))
        .unwrap_or_default();
    let text = format!(
        "{}{counted} · {} · {} left · {}",
        shown_url(url),
        credits(usage.credits),
        grouped(usage.remaining),
        seconds(elapsed)
    );
    output::note(OK, "✓", &text);
}

pub fn login_wall(url: &str) {
    let text = format!(
        "{} shows a sign-in wall — returned the wall's own text · 0 credits",
        shown_url(url)
    );
    output::note(WARN, "!", &text);
}

pub fn truncated() {
    output::note(WARN, "!", "page was larger than the limit — output is cut");
}

/// `✗ Couldn't read <url> — BLOCKED (cloudflare)`, what it cost when a page was asked for, and
/// what to do about it. "Can't" when the tool or the account stopped it before an attempt,
/// "Couldn't" when an attempt failed.
pub fn failure(action: &str, problem: &Problem) {
    let blocked = matches!(problem.exit(), Exit::Usage | Exit::Auth | Exit::Credits);
    let verb = if blocked { "Can't" } else { "Couldn't" };
    let vendor = problem
        .vendor
        .as_deref()
        .map(|vendor| format!(" ({vendor})"))
        .unwrap_or_default();
    output::note(
        BAD,
        "✗",
        &format!("{verb} {action} — {}{vendor}", problem.code),
    );
    if !problem.message.is_empty() {
        output::say(&format!("  {}", problem.message));
    }
    let next = problem.next_step(Surface::Cli);
    let told = match problem.cost_text() {
        Some(cost) => format!("Cost: {cost}. {next}"),
        None => next,
    };
    if !told.trim().is_empty() {
        output::say(&format!("  {}", told.trim_end()));
    }
    let trail: Vec<String> = [
        problem
            .request_id
            .as_ref()
            .map(|id| format!("request {id}")),
        problem.doc_url.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !trail.is_empty() {
        let trail = output::for_stderr(&trail.join("  ·  "), output::stderr_is_tty());
        anstream::eprintln!("  {DIM}{trail}{DIM:#}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_grouped_by_thousands() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(9_431), "9,431");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(credits(1), "1 credit");
        assert_eq!(credits(25), "25 credits");
    }

    #[test]
    fn a_url_is_shown_without_its_scheme() {
        assert_eq!(shown_url("https://example.com/a"), "example.com/a");
        assert_eq!(shown_url("http://example.com"), "example.com");
        assert_eq!(shown_url("example.com"), "example.com");
        assert_eq!(shown_url("https://"), "https://");
    }

    #[test]
    fn a_shown_url_is_one_line_of_at_most_120_characters() {
        let long = format!("https://e.com/{}", "é".repeat(500));

        let shown = shown_url(&long);

        assert_eq!(shown.chars().count(), 120);
        assert!(
            shown.starts_with("e.com/é") && shown.ends_with('…'),
            "{shown}"
        );
        assert_eq!(shown_url("e.com/a\r\nb"), "e.com/a  b");
        assert_eq!(shown_url(&"x".repeat(120)), "x".repeat(120));
    }
}
