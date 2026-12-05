//! The rig: the real `crawl` binary against a recorded crawlapi on a local port.

#![allow(dead_code)]

pub mod mcp;

use std::path::Path;

use assert_cmd::Command;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

pub const KEY: &str = "ck_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcde";

pub struct Rig {
    pub server: MockServer,
    pub home: TempDir,
    pub work: TempDir,
}

impl Rig {
    pub async fn start() -> Rig {
        Rig {
            server: MockServer::start().await,
            home: tempfile::tempdir().unwrap(),
            work: tempfile::tempdir().unwrap(),
        }
    }

    /// The binary with nothing from this machine's environment but what the test names.
    pub fn crawl(&self) -> Command {
        let mut command = Command::cargo_bin("crawl").unwrap();
        command
            .env_clear()
            .current_dir(self.work.path())
            .env("CRAWLAPI_API_URL", self.server.uri())
            .env("CRAWLAPI_APP_URL", self.server.uri())
            .env("CRAWLAPI_CONFIG_DIR", self.home.path())
            .env("CI", "1");
        command
    }

    pub fn with_key(&self) -> Command {
        let mut command = self.crawl();
        command.env("CRAWLAPI_API_KEY", KEY);
        command
    }

    pub fn config_dir(&self) -> &Path {
        self.home.path()
    }
}

pub fn page(url: &str, markdown: &str) -> Value {
    json!({
        "success": true,
        "request_id": "req_page",
        "data": {
            "metadata": {"title": "T", "description": "", "language": null, "status": 200, "final_url": url},
            "links": [format!("{url}a"), format!("{url}b")],
            "markdown": markdown,
        },
        "usage": {"credits": 1, "remaining": 9431},
    })
}

pub fn failure(code: &str, retryable: bool, message: &str) -> Value {
    json!({
        "success": false,
        "request_id": "req_fail",
        "error": {
            "code": code,
            "message": message,
            "retryable": retryable,
            "doc_url": format!("https://docs.crawlapi.dev/errors#{}", code.to_lowercase()),
        },
    })
}

pub fn account(rate: u32, concurrency: u32) -> Value {
    json!({
        "success": true,
        "request_id": "req_account",
        "data": {
            "email": "you@example.com",
            "credits": {"balance": 9431, "held": 0},
            "limits": {"rate_limit_per_min": rate, "max_concurrency": concurrency},
            "key": {"id": "11111111-1111-1111-1111-111111111111", "prefix": "ck_AbCdEfG", "name": "crawl on laptop", "scope": "cli"},
        },
    })
}

pub fn stdout_of(output: &std::process::Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

pub fn stderr_of(output: &std::process::Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

/// One page the recorded api answers for exactly this URL.
pub async fn serve(server: &MockServer, url: &str, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .and(body_partial_json(json!({"url": url})))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

pub fn page_with(url: &str, links: &[&str], credits: u64) -> Value {
    let mut answer = page(url, &format!("# {url}\n"));
    answer["data"]["links"] = json!(links);
    answer["usage"]["credits"] = json!(credits);
    answer
}

pub async fn account_limits(server: &MockServer, rate: u32, concurrency: u32) {
    Mock::given(method("GET"))
        .and(path("/v1/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(account(rate, concurrency)))
        .mount(server)
        .await;
}

/// How many times the api was asked for each URL.
pub async fn asked(server: &MockServer) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for request in server.received_requests().await.unwrap() {
        if request.url.path() == "/v1/scrape" {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            *counts
                .entry(body["url"].as_str().unwrap().to_owned())
                .or_insert(0) += 1;
        }
    }
    counts
}

pub fn lines(output: &std::process::Output) -> Vec<Value> {
    stdout_of(output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
