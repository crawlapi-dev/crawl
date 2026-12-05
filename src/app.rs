//! The account commands' one shape: call the app or the api, then print the answer as JSON
//! with `--json` or as a person reads it.

use reqwest::Method;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::api::{Client, Retries};
use crate::codes::{self, Exit};
use crate::problem::Problem;
use crate::session::Session;

pub async fn call(
    client: &Client,
    method: Method,
    path: &str,
    body: Option<Value>,
    retries: Retries,
) -> Result<Value, Problem> {
    client
        .app::<Value>(method, path, body.as_ref(), retries)
        .await
}

/// The answer verbatim with `--json`, else read as `T` and shown by `human`.
pub fn show<T: DeserializeOwned>(
    session: &Session,
    value: Value,
    human: impl FnOnce(T),
) -> Result<(), Problem> {
    if session.global.json {
        crate::output::json(&value);
        return Ok(());
    }
    let parsed = serde_json::from_value(value).map_err(|_| {
        Problem::local(
            codes::NETWORK_ERROR,
            "crawlapi answered in a shape this crawl does not know; update crawl.",
        )
    })?;
    human(parsed);
    Ok(())
}

pub fn finish(session: &Session, action: &str, result: Result<(), Problem>) -> Exit {
    match result {
        Ok(()) => Exit::Ok,
        Err(problem) => session.fail(None, action, &problem),
    }
}

pub fn body<T: serde::Serialize>(value: &T) -> Option<Value> {
    Some(serde_json::to_value(value).expect("a request body always serializes"))
}
