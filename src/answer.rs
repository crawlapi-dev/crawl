//! What an answer means: the api's envelope, the app's refusal, or no result at all, and what a
//! failure cost: only a page bills, and a 504 or a success without a page may have billed one.

use reqwest::StatusCode;
use serde::de::DeserializeOwned;

use crate::api::{Page, Reply};
use crate::codes;
use crate::problem::Problem;
use crate::wire::{AppFailure, Head, PageEnvelope, Scraped};

/// An answer without our envelope, from a gateway on the way. Its 429 is still a rate limit, so a
/// run of many pages waits it out and slows down.
pub fn no_envelope(reply: &Reply, billable: bool) -> Problem {
    if reply.status == StatusCode::TOO_MANY_REQUESTS {
        let mut problem = Problem::local("RATE_LIMITED", "Too many requests right now.");
        problem.retryable = true;
        problem.retry_after_s = reply.retry_after_s;
        return problem.priced(billable, false);
    }
    let lost = reply.status == StatusCode::GATEWAY_TIMEOUT || reply.status.is_success();
    Problem::local(
        codes::NETWORK_ERROR,
        format!(
            "crawlapi answered HTTP {} without a result.",
            reply.status.as_u16()
        ),
    )
    .priced(billable, lost)
}

fn api_failure(reply: &Reply, billable: bool) -> Option<Problem> {
    let head: Head = serde_json::from_slice(&reply.body).ok()?;
    if head.success {
        return None;
    }
    let envelope = serde_json::from_slice(&reply.body).ok();
    let mut problem = match head.error {
        Some(error) => Problem::from_api(error, head.request_id, envelope)
            .priced(billable, reply.status == StatusCode::GATEWAY_TIMEOUT),
        None => no_envelope(reply, billable),
    };
    problem.retry_after_s = reply.retry_after_s;
    Some(problem)
}

pub fn page(reply: Reply) -> Result<Page, Problem> {
    let Ok(wire) = serde_json::from_slice::<PageEnvelope>(&reply.body) else {
        return Err(no_envelope(&reply, true));
    };
    if !wire.success {
        let envelope = serde_json::from_slice(&reply.body).ok();
        let mut problem = match wire.error {
            Some(error) => Problem::from_api(error, wire.request_id, envelope)
                .priced(true, reply.status == StatusCode::GATEWAY_TIMEOUT),
            None => no_envelope(&reply, true),
        };
        problem.retry_after_s = reply.retry_after_s;
        return Err(problem);
    }
    let (Some(data), Some(usage)) = (wire.data, wire.usage) else {
        return Err(no_envelope(&reply, true));
    };
    Ok(Page {
        raw_body: reply.body,
        scraped: Scraped { data, usage },
        request_id: wire.request_id,
    })
}

pub fn api_body<T: DeserializeOwned>(reply: Reply) -> Result<T, Problem> {
    if let Some(problem) = api_failure(&reply, false) {
        return Err(problem);
    }
    serde_json::from_slice(&reply.body).map_err(|_| no_envelope(&reply, false))
}

pub fn app_body<T: DeserializeOwned>(reply: Reply) -> Result<T, Problem> {
    if reply.status.is_success() {
        return serde_json::from_slice(&reply.body).map_err(|_| no_envelope(&reply, false));
    }
    Err(app_problem(&reply))
}

/// A page from a route whose refusals may carry no api envelope: the route reads those itself.
#[cfg(feature = "remote")]
pub fn page_or(reply: Reply, refused: impl FnOnce(&Reply) -> Problem) -> Result<Page, Problem> {
    if !reply.status.is_success() && serde_json::from_slice::<PageEnvelope>(&reply.body).is_err() {
        return Err(refused(&reply));
    }
    page(reply)
}

#[cfg(feature = "remote")]
pub fn api_body_or<T: DeserializeOwned>(
    reply: Reply,
    refused: impl FnOnce(&Reply) -> Problem,
) -> Result<T, Problem> {
    if !reply.status.is_success() && api_failure(&reply, false).is_none() {
        return Err(refused(&reply));
    }
    api_body(reply)
}

/// The app's refusal as a reason code the exit table knows.
pub fn app_problem(reply: &Reply) -> Problem {
    let Ok(failure) = serde_json::from_slice::<AppFailure>(&reply.body) else {
        return no_envelope(reply, false);
    };
    let (code, message) = match failure.error.as_str() {
        "unauthorized" => ("UNAUTHORIZED", "The API key is unknown or revoked."),
        "forbidden" => (
            codes::FORBIDDEN,
            "This command requires a CLI-scoped key. Run `crawl login` to authorize this machine.",
        ),
        "account_suspended" => (codes::ACCOUNT_SUSPENDED, "This account is suspended."),
        "key_limit" => (
            codes::KEY_LIMIT,
            "This account already holds 25 active keys.",
        ),
        "too_many_requests" => ("RATE_LIMITED", "Too many requests right now."),
        "not_found" => ("NOT_FOUND", "Nothing by that name on this account."),
        "unknown_pack" => (
            "INVALID_REQUEST",
            "Unknown pack; run `crawl billing packs` to see available packs.",
        ),
        "invalid_request" | "payload_too_large" => {
            ("INVALID_REQUEST", "The request was refused as invalid.")
        }
        _ => ("INTERNAL", "crawlapi could not answer right now."),
    };
    let mut problem = Problem::local(code, message);
    problem.retryable = matches!(code, "RATE_LIMITED" | "INTERNAL");
    problem.request_id = failure.request_id;
    problem.retry_after_s = reply.retry_after_s;
    problem
}
