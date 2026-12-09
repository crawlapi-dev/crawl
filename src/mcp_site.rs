//! The `site` tool of `crawl mcp`: `crawl site`'s breadth-first walk with the caps a model
//! cannot talk its way past, every page fenced, 16 KB or 150 lines inline in all, the rest in one
//! file.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rmcp::RoleServer;
use rmcp::model::CallToolResult;
use rmcp::service::RequestContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::api;
use crate::args::{PageArgs, SiteArgs, SpendArgs};
use crate::codes::Exit;
use crate::engine::{Next, Source};
use crate::fence::{self, Paged};
use crate::mcp::{Connected, failure_for, invalid, structured_result};
use crate::output;
use crate::pace::Budget;
use crate::problem::{Cost, Problem};
use crate::site::Site;
use crate::wire::{Format, Usage};

const MAX_PAGES: u32 = 50;
pub const DEFAULT_PAGES: u32 = 10;
const MAX_DEPTH: u32 = 3;
pub const DEFAULT_DEPTH: u32 = 1;
const MAX_SITE_CREDITS: u64 = 500;
pub const DEFAULT_SITE_CREDITS: u64 = 25;
pub const REMOTE_SITE_DEADLINE: Duration = Duration::from_secs(75);
const AT_ONCE: usize = 4;
const MAX_FAILED_URL_BYTES: usize = 160;
const MAX_FAILED_MESSAGE_BYTES: usize = 220;
const MAX_GLOB_PATTERNS: usize = 16;
const MAX_GLOB_PATTERN_BYTES: usize = 128;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SiteInput {
    /// Start URL (same host only)
    url: String,
    /// Max pages (default 10)
    #[schemars(range(min = 1, max = 50))]
    #[serde(default, deserialize_with = "crate::mcp::opt_int")]
    max_pages: Option<u32>,
    /// Link depth (default 1)
    #[schemars(range(min = 0, max = 3))]
    #[serde(default, deserialize_with = "crate::mcp::opt_int")]
    max_depth: Option<u32>,
    /// Credit cap (default 25, max 500)
    #[schemars(range(min = 1, max = 500))]
    #[serde(default, deserialize_with = "crate::mcp::opt_int")]
    max_credits: Option<u64>,
    /// markdown (prose) or json (data only)
    pub format: Option<Format>,
    /// JSON Schema (implies json)
    pub schema: Option<serde_json::Map<String, Value>>,
    /// Include path globs, e.g. /blog/**
    include: Option<Vec<String>>,
    /// Exclude path globs
    exclude: Option<Vec<String>>,
}

pub fn start(input: &SiteInput, valid: &str) -> Result<(Site, Budget), Problem> {
    let max_pages = input.max_pages.unwrap_or(DEFAULT_PAGES);
    let max_depth = input.max_depth.unwrap_or(DEFAULT_DEPTH);
    let max_credits = input.max_credits.unwrap_or(DEFAULT_SITE_CREDITS);
    if !(1..=MAX_PAGES).contains(&max_pages) {
        return Err(invalid(&format!(
            "max_pages must be between 1 and {MAX_PAGES}. Valid: {valid}"
        )));
    }
    if max_depth > MAX_DEPTH {
        return Err(invalid(&format!(
            "max_depth must be between 0 and {MAX_DEPTH}. Valid: {valid}"
        )));
    }
    if !(1..=MAX_SITE_CREDITS).contains(&max_credits) {
        return Err(invalid(&format!(
            "max_credits must be between 1 and {MAX_SITE_CREDITS}. Valid: {valid}"
        )));
    }
    for (label, patterns) in [("include", &input.include), ("exclude", &input.exclude)] {
        if let Some(list) = patterns {
            if list.len() > MAX_GLOB_PATTERNS {
                return Err(invalid(&format!(
                    "{label} allows at most {MAX_GLOB_PATTERNS} patterns. Valid: {valid}"
                )));
            }
            if list.iter().any(|p| p.len() > MAX_GLOB_PATTERN_BYTES) {
                return Err(invalid(&format!(
                    "{label} patterns must be at most {MAX_GLOB_PATTERN_BYTES} bytes. Valid: {valid}"
                )));
            }
        }
    }
    let budget = Budget {
        max: Some(max_credits),
        spent: 0,
    };
    let args = SiteArgs {
        url: input.url.clone(),
        page: PageArgs::default(),
        output: None,
        max_pages,
        max_depth,
        include: input.include.clone().unwrap_or_default(),
        exclude: input.exclude.clone().unwrap_or_default(),
        spend: SpendArgs {
            max_credits: Some(max_credits),
            concurrency: None,
        },
    };
    let site = Site::new(&args.url, &args).ok_or_else(|| {
        invalid(&format!(
            "`{}` is not an http(s) address to start from. Valid: {valid}",
            input.url
        ))
    })?;
    Ok((site, budget))
}

struct Read {
    order: usize,
    credits: u64,
    remaining: u64,
    upstream_truncated: bool,
    paged: Paged,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SiteStop {
    SiteExhausted,
    MaxPages,
    MaxCredits,
    OutOfCredits,
    AuthError,
    TimeLimit,
}

impl SiteStop {
    fn as_str(self) -> &'static str {
        match self {
            SiteStop::SiteExhausted => "site_exhausted",
            SiteStop::MaxPages => "max_pages",
            SiteStop::MaxCredits => "max_credits",
            SiteStop::OutOfCredits => "out_of_credits",
            SiteStop::AuthError => "auth_error",
            SiteStop::TimeLimit => "time_limit",
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub struct SiteOutput {
    pages_read: usize,
    pages_failed: usize,
    credits: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    remaining: Option<u64>,
    stopped: SiteStop,
    #[serde(skip_serializing_if = "Option::is_none")]
    queued_remaining: Option<usize>,
    truncated: bool,
    upstream_truncated_pages: usize,
    cost_of_failures_unknown: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_output_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    full_bytes: Option<usize>,
    content: String,
}

/// Why a crawl stopped before its site or its page cap ran out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stopped {
    MaxCredits,
    OutOfCredits,
    AuthError,
    TimeLimit,
}

impl Stopped {
    fn of(problem: &Problem) -> Option<Stopped> {
        match problem.exit() {
            Exit::Auth => Some(Stopped::AuthError),
            Exit::Credits => Some(Stopped::OutOfCredits),
            _ => None,
        }
    }

    fn site_stop(self) -> SiteStop {
        match self {
            Stopped::MaxCredits => SiteStop::MaxCredits,
            Stopped::OutOfCredits => SiteStop::OutOfCredits,
            Stopped::AuthError => SiteStop::AuthError,
            Stopped::TimeLimit => SiteStop::TimeLimit,
        }
    }
}

fn cum_bytes_before(read: &[Read], order: usize) -> usize {
    read.iter()
        .take_while(|each| each.order < order)
        .map(|each| each.paged.fenced_len())
        .sum()
}

fn trim_remote_bodies(read: &mut [Read], max_bytes: usize) {
    let mut cum = 0usize;
    for each in read.iter_mut() {
        if cum > max_bytes {
            each.paged.discard_body();
        } else {
            cum = cum.saturating_add(each.paged.fenced_len());
        }
    }
}

async fn wait_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(until) => tokio::time::sleep_until(until).await,
        None => std::future::pending::<()>().await,
    }
}

pub async fn crawl(
    connected: &Connected,
    mut site: Site,
    mut budget: Budget,
    schema: Option<Arc<Value>>,
    context: &RequestContext<RoleServer>,
) -> Result<CallToolResult, Problem> {
    let settings = &connected.settings;
    let nonce = fence::nonce()?;
    let secret = connected.scrub_token();
    let remote_inline_cap =
        (!connected.inline_policy.spill).then_some(connected.inline_policy.max_bytes);
    let deadline = connected.site_deadline.map(|limit| Instant::now() + limit);
    let mut tasks = JoinSet::new();
    let mut in_flight: HashMap<usize, String> = HashMap::new();
    let mut read: Vec<Read> = Vec::new();
    let mut failed: Vec<(String, Problem)> = Vec::new();
    let mut started = 0;
    let mut stopped = None;
    let mut pending = None;
    let mut at_once = AT_ONCE;
    loop {
        while stopped.is_none() && tasks.len() < at_once {
            if deadline.is_some_and(|until| Instant::now() >= until) {
                stopped = Some(Stopped::TimeLimit);
                break;
            }
            let job = match pending.take() {
                Some(job) => job,
                None => match site.next().await {
                    Next::Job(job) => job,
                    Next::Failed(job, problem) => {
                        failed.push((job.url, problem));
                        continue;
                    }
                    Next::Wait | Next::Done => break,
                },
            };
            if !budget.allows(tasks.len()) {
                pending = Some(job);
                if tasks.is_empty() {
                    stopped = Some(Stopped::MaxCredits);
                }
                break;
            }
            let client = Arc::clone(&connected.client);
            let schema_arg = schema.clone();
            let (format, timeout) = (settings.format, settings.timeout_ms);
            let order = started;
            started += 1;
            in_flight.insert(order, job.url.clone());
            tasks.spawn(async move {
                let scrape = client
                    .scrape_with_schema(&job.url, format, timeout, schema_arg.as_deref(), api::READ)
                    .await;
                (order, job, scrape.quota.concurrency, scrape.result)
            });
        }
        if tasks.is_empty() {
            break;
        }
        let joined = tokio::select! {
            joined = tasks.join_next() => joined,
            () = wait_deadline(deadline) => {
                stopped = stopped.or(Some(Stopped::TimeLimit));
                tasks.abort_all();
                for (_, url) in in_flight.drain() {
                    failed.push((
                        url,
                        Problem::local(
                            "TIMEOUT",
                            "Crawl reached the remote time limit before this page finished.",
                        )
                        .priced(true, true),
                    ));
                }
                break;
            }
            () = context.ct.cancelled() => return Err(Problem::interrupted(true)),
        };
        let Some(Ok((order, job, concurrency, outcome))) = joined else {
            if tasks.is_empty() {
                break;
            }
            continue;
        };
        in_flight.remove(&order);
        if let Some(limit) = concurrency.filter(|value| *value > 0) {
            at_once = at_once.min(limit as usize).max(1);
        }
        match outcome {
            Ok(mut page) => {
                page.drop_raw();
                let credits = page.scraped.usage.credits;
                let remaining = page.scraped.usage.remaining;
                let upstream_truncated = page.scraped.data.metadata.truncated;
                budget.spent += credits;
                site.reached(
                    &job,
                    page.scraped.data.metadata.final_url.as_deref(),
                    &page.scraped.data.links,
                );
                let paged = match remote_inline_cap {
                    Some(max_bytes) if cum_bytes_before(&read, order) > max_bytes => {
                        Paged::omitted(fence::source(&page, &job.url))
                    }
                    Some(max_bytes) => {
                        let mut paged = Paged::from_page_for(
                            settings.format,
                            &job.url,
                            &page,
                            &nonce,
                            secret,
                            schema.is_some(),
                        );
                        paged.cap_for_remote(max_bytes);
                        paged
                    }
                    None => Paged::from_page_for(
                        settings.format,
                        &job.url,
                        &page,
                        &nonce,
                        secret,
                        schema.is_some(),
                    ),
                };
                drop(page);
                let pos = read.partition_point(|each| each.order < order);
                read.insert(
                    pos,
                    Read {
                        order,
                        credits,
                        remaining,
                        upstream_truncated,
                        paged,
                    },
                );
                if let Some(max_bytes) = remote_inline_cap {
                    trim_remote_bodies(&mut read, max_bytes);
                }
            }
            Err(problem) => {
                stopped = stopped.or(Stopped::of(&problem));
                failed.push((job.url, problem));
            }
        }
    }
    if read.is_empty() {
        let (_, problem) = failed
            .into_iter()
            .min_by_key(|(_, problem)| !matches!(problem.cost, Cost::Unknown))
            .expect("a crawl reads its start page or fails it");
        return Ok(failure_for(
            &problem,
            connected.surface,
            connected.scrub_token(),
        ));
    }
    failed.sort_by(|(one, _), (other, _)| one.cmp(other));
    let unstarted = site.queued_len() + usize::from(pending.is_some());
    let (stop, queued_remaining) = match (stopped, site.queued_past_cap()) {
        (Some(Stopped::TimeLimit), _) => {
            (SiteStop::TimeLimit, (unstarted > 0).then_some(unstarted))
        }
        (Some(stopped), _) => (stopped.site_stop(), None),
        (None, Some(queued)) => (SiteStop::MaxPages, Some(queued)),
        (None, None) => (SiteStop::SiteExhausted, None),
    };
    let settled = if read.len() > 1 && stopped != Some(Stopped::AuthError) {
        tokio::select! {
            balance = connected.client.balance() => balance,
            () = context.ct.cancelled() => None,
        }
    } else {
        None
    };
    let remaining = settled.or_else(|| read.iter().map(|each| each.remaining).min());
    answer(
        connected,
        &nonce,
        read,
        &failed,
        stop,
        queued_remaining,
        remaining,
    )
}

fn credits(read: &[Read]) -> u64 {
    read.iter().map(|each| each.credits).sum()
}

fn answer(
    connected: &Connected,
    nonce: &str,
    read: Vec<Read>,
    failed: &[(String, Problem)],
    stop: SiteStop,
    queued_remaining: Option<usize>,
    remaining: Option<u64>,
) -> Result<CallToolResult, Problem> {
    let format = connected.settings.format;
    let pages_read = read.len();
    let credits = credits(&read);
    let upstream_truncated_pages = read.iter().filter(|each| each.upstream_truncated).count();
    let billed_usage = Usage {
        credits,
        remaining: remaining.unwrap_or(0),
    };
    let billed = |error: Problem| error.billed(&billed_usage, None);
    let secret = connected.scrub_token();
    let pages: Vec<Paged> = read.into_iter().map(|each| each.paged).collect();
    let failures = (!failed.is_empty()).then(|| {
        let mut listed = format!("Failed pages ({}):", failed.len());
        for each in failed {
            listed.push('\n');
            listed.push_str(&failed_line(each, secret));
        }
        fence::fence_with_secret(&listed, nonce, "failed-pages", secret)
    });
    let shown = fence::inline_with(
        &pages,
        failures.as_deref(),
        nonce,
        connected.inline_policy,
        secret,
    );
    let mut head = format!(
        "pages_read={} pages_failed={} credits={} remaining={} stopped={}",
        pages_read,
        failed.len(),
        credits,
        remaining.map_or_else(|| "unknown".to_owned(), |r| r.to_string()),
        stop.as_str(),
    );
    if let Some(queued) = queued_remaining {
        head.push_str(&format!(" queued_remaining={queued}"));
    }
    head.push_str(&format!(" truncated={}", shown.truncated));
    if upstream_truncated_pages > 0 {
        head.push_str(&format!(
            " upstream_truncated_pages={upstream_truncated_pages}"
        ));
    }
    let cost_of_failures_unknown = failed
        .iter()
        .any(|(_, problem)| matches!(problem.cost, Cost::Unknown));
    if cost_of_failures_unknown {
        head.push_str(" cost_of_failures=unknown");
    }
    let (full_output_path, full_bytes) = if shown.truncated && connected.inline_policy.spill {
        let (path, whole_bytes) =
            fence::spill_pages(&pages, nonce, fence::spill_extension(format)).map_err(billed)?;
        head.push('\n');
        head.push_str(&fence::spill_line(&path, whole_bytes));
        (Some(path.to_string_lossy().into_owned()), Some(whole_bytes))
    } else {
        (None, None)
    };
    let text = format!("{head}\n{}", shown.text);
    let structured = SiteOutput {
        pages_read,
        pages_failed: failed.len(),
        credits,
        remaining,
        stopped: stop,
        queued_remaining,
        truncated: shown.truncated,
        upstream_truncated_pages,
        cost_of_failures_unknown,
        full_output_path,
        full_bytes,
        content: shown.text,
    };
    Ok(structured_result(text, structured))
}

/// `CODE (cost: …): url — message` on one line, the code and the cost first and whole, the url
/// and the message each cut to its own bound, so no long address can push the reason out.
fn failed_line((url, problem): &(String, Problem), secret: Option<&str>) -> String {
    let mut line = problem.code.clone();
    if matches!(problem.cost, Cost::Unknown | Cost::Charged(_))
        && let Some(cost) = problem.cost_text()
    {
        line.push_str(&format!(" (cost: {cost})"));
    }
    let url = fence::clip(
        &output::redact_with_secret(url, secret),
        MAX_FAILED_URL_BYTES,
    );
    let message = fence::clip(
        &output::redact_with_secret(&problem.message, secret),
        MAX_FAILED_MESSAGE_BYTES,
    );
    let mut out = format!("{line}: {url} — {message}");
    if let Some(request_id) = problem
        .request_id
        .as_deref()
        .map(crate::mcp::clean_id)
        .filter(|id| !id.is_empty())
    {
        out.push_str(&format!(" [request_id={request_id}]"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_failed_url_keeps_the_code_the_cost_and_the_message() {
        let url = format!("https://e.com/{}", "a".repeat(400));
        let mut problem = Problem::local("BLOCKED", "The site refused the request.");
        problem.cost = Cost::Unknown;

        let line = failed_line(&(url.clone(), problem), None);

        assert!(
            line.starts_with("BLOCKED (cost: unknown (a page already read may still have been charged)): https://e.com/aaa"),
            "{line}"
        );
        assert!(line.ends_with(" — The site refused the request."), "{line}");
        assert!(!line.contains(&url), "{line}");
    }

    #[test]
    fn failed_line_includes_sanitized_single_line_request_id() {
        let mut problem = Problem::local("BLOCKED", "Blocked.");
        problem.request_id = Some("req_abc\n\r\t123".to_owned());

        let line = failed_line(&("https://e.com/".to_owned(), problem), None);

        assert!(line.ends_with("[request_id=req_abc123]"), "{line}");
        assert!(!line.contains('\n'), "{line}");
    }

    #[test]
    fn trim_remote_bodies_bounds_ram_across_50_large_pages_even_out_of_order() {
        let nonce = fence::nonce().unwrap();
        let cap = fence::MAX_REMOTE_INLINE_BYTES;
        let big = "word ".repeat(50_000); // ~250 KB per page
        let mut read: Vec<Read> = Vec::new();
        // Simulate out-of-order arrival: 2, 1, 0, then 3..50
        let orders: Vec<usize> = [2, 1, 0].into_iter().chain(3..50).collect();
        for order in orders {
            let url = format!("https://e.com/p{order}");
            let paged = if cum_bytes_before(&read, order) > cap {
                Paged::omitted(&url)
            } else {
                let mut p = Paged::new(big.clone(), &url, &nonce);
                p.cap_for_remote(cap);
                p
            };
            let pos = read.partition_point(|each| each.order < order);
            read.insert(
                pos,
                Read {
                    order,
                    credits: 1,
                    remaining: 99,
                    upstream_truncated: false,
                    paged,
                },
            );
            trim_remote_bodies(&mut read, cap);
        }

        let retained_bytes: usize = read.iter().map(|each| each.paged.fenced_len()).sum();
        assert!(
            retained_bytes <= cap + 512,
            "retained {retained_bytes} bytes across 50 pages"
        );
        assert_eq!(read.len(), 50);
        assert!(read[0].paged.fenced_len() > cap);
        assert!(read[1..].iter().all(|each| each.paged.fenced_len() == 0));

        let pages: Vec<Paged> = read.into_iter().map(|each| each.paged).collect();
        let shown = fence::inline_with(&pages, None, &nonce, fence::InlinePolicy::REMOTE, None);
        assert!(shown.truncated);
        assert!(shown.text.len() <= cap);
        assert!(
            shown
                .text
                .contains("Pages omitted due to 48 KB inline limit (49):")
        );
        assert!(shown.text.contains("https://e.com/p49"));
    }
}
