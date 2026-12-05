//! Many pages through the real binary: pacing to the account, the exact credit cap, resuming from
//! the folder's journal without reading a page twice, the folder lock, and Ctrl-C.

mod common;

use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use common::{KEY, Rig, account_limits, asked, failure, lines, page_with, serve, stderr_of};
use crawlapi::journal::{self, Journal};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, Request, Respond, ResponseTemplate};

/// The api's own minute: a token bucket answering `RateLimit` on every page and 429 when empty.
struct Minute {
    state: Mutex<(f64, Instant)>,
    capacity: f64,
    per_second: f64,
    refused: Mutex<u32>,
}

impl Respond for Minute {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        state.0 = (state.0 + now.duration_since(state.1).as_secs_f64() * self.per_second)
            .min(self.capacity);
        state.1 = now;
        let policy = format!(r#""minute";q={};w=60"#, (self.per_second * 60.0) as u32);
        if state.0 < 1.0 {
            *self.refused.lock().unwrap() += 1;
            return ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .set_body_json(failure("RATE_LIMITED", true, "minute reached"));
        }
        state.0 -= 1.0;
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        ResponseTemplate::new(200)
            .insert_header("RateLimit-Policy", policy.as_str())
            .insert_header(
                "RateLimit",
                format!(r#""minute";r={}"#, state.0.floor() as u32).as_str(),
            )
            .set_body_json(page_with(body["url"].as_str().unwrap(), &[], 1))
    }
}

fn urls(count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("https://e.com/p{index}"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_paced_by_the_rate_headers_meets_no_429() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 1).await;
    let minute = std::sync::Arc::new(Minute {
        state: Mutex::new((4.0, Instant::now())),
        capacity: 4.0,
        per_second: 10.0,
        refused: Mutex::new(0),
    });
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .respond_with(SharedMinute(std::sync::Arc::clone(&minute)))
        .mount(&rig.server)
        .await;

    let output = rig
        .with_key()
        .args(urls(12))
        .arg("--json")
        .output()
        .unwrap();

    let results = lines(&output);
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(*minute.refused.lock().unwrap(), 0);
    assert_eq!(results.last().unwrap()["summary"]["ok"], 12);
}

struct SharedMinute(std::sync::Arc<Minute>);

impl Respond for SharedMinute {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.respond(request)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_429_is_waited_out_and_the_page_read_once() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 4).await;
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(failure("RATE_LIMITED", true, "m")),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;
    for url in urls(3) {
        serve(&rig.server, &url, 200, page_with(&url, &[], 1)).await;
    }

    let output = rig.with_key().args(urls(3)).arg("--json").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let summary = lines(&output).last().unwrap()["summary"].clone();
    assert_eq!(
        (summary["ok"].as_u64(), summary["failed"].as_u64()),
        (Some(3), Some(0))
    );
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_credit_cap_starts_no_page_once_spent() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 5).await;
    for url in urls(5) {
        serve(&rig.server, &url, 200, page_with(&url, &[], 1)).await;
    }

    let output = rig
        .with_key()
        .args(urls(5))
        .args(["--json", "--max-credits", "3"])
        .output()
        .unwrap();

    let results = lines(&output);
    assert_eq!(output.status.code(), Some(4));
    let summary = &results.last().unwrap()["summary"];
    assert_eq!(summary["credits"], 3);
    assert_eq!(summary["ok"], 3);
    let refused: Vec<&Value> = results
        .iter()
        .filter(|line| line["error"]["code"] == "BUDGET_REACHED")
        .collect();
    assert_eq!(refused.len(), 2);
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cap_below_the_dearest_price_is_spent_whole_one_page_at_a_time() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 5).await;
    for url in urls(20) {
        serve(&rig.server, &url, 200, page_with(&url, &[], 1)).await;
    }

    let output = rig
        .with_key()
        .args(urls(20))
        .args(["--json", "--max-credits", "15"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(4), "{}", stderr_of(&output));
    let summary = lines(&output).last().unwrap()["summary"].clone();
    assert_eq!(
        (summary["ok"].as_u64(), summary["credits"].as_u64()),
        (Some(15), Some(15))
    );
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 15);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_summary_balance_is_the_accounts_once_every_page_settled() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 3).await;
    for url in urls(3) {
        let mut answer = page_with(&url, &[], 1);
        answer["usage"]["remaining"] = json!(9_000);
        serve(&rig.server, &url, 200, answer).await;
    }

    let output = rig.with_key().args(urls(3)).arg("--json").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(lines(&output).last().unwrap()["summary"]["remaining"], 9431);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limited_balance_at_the_end_never_holds_the_run() {
    let rig = Rig::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(common::account(600, 3)))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/account"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "60")
                .set_body_json(failure("RATE_LIMITED", true, "m")),
        )
        .mount(&rig.server)
        .await;
    for url in urls(3) {
        let mut answer = page_with(&url, &[], 1);
        answer["usage"]["remaining"] = json!(9_000);
        serve(&rig.server, &url, 200, answer).await;
    }
    let started = Instant::now();

    let output = rig.with_key().args(urls(3)).arg("--json").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(lines(&output).last().unwrap()["summary"]["remaining"], 9000);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_file_fails_its_bad_lines_alone_reads_past_a_bom_and_a_folder_is_refused() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    serve(
        &rig.server,
        "http://e.com/a",
        200,
        page_with("http://e.com/a", &[], 1),
    )
    .await;
    std::fs::write(
        rig.work.path().join("urls.txt"),
        "\u{feff}http://e.com/a\nnot-a-url\n",
    )
    .unwrap();
    std::fs::create_dir_all(rig.work.path().join("folder")).unwrap();

    let output = rig
        .with_key()
        .args(["-i", "urls.txt", "--json"])
        .output()
        .unwrap();
    let folder = rig
        .with_key()
        .args(["-i", "folder", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(8), "{}", stderr_of(&output));
    let results = lines(&output);
    let of = |url: &str| results.iter().find(|line| line["url"] == url).cloned();
    assert_eq!(of("http://e.com/a").unwrap()["success"], true);
    assert_eq!(of("not-a-url").unwrap()["error"]["code"], "USAGE");
    assert_eq!(
        asked(&rig.server).await.into_keys().collect::<Vec<_>>(),
        ["http://e.com/a"]
    );
    assert_eq!(folder.status.code(), Some(2));
    let refused: Value = serde_json::from_slice(&folder.stdout).unwrap();
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("is a directory"),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_reads_only_what_is_left_and_never_a_page_twice() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    serve(
        &rig.server,
        "https://e.com/ok",
        200,
        page_with("https://e.com/ok", &[], 1),
    )
    .await;
    serve(
        &rig.server,
        "https://e.com/gone",
        404,
        failure("NOT_FOUND", false, "m"),
    )
    .await;
    serve(
        &rig.server,
        "https://e.com/later",
        422,
        failure("BLOCKED", true, "m"),
    )
    .await;
    let list = rig.work.path().join("urls.txt");
    std::fs::write(
        &list,
        "# pages\ne.com/ok\n\ne.com/gone\ne.com/later\ne.com/ok\n",
    )
    .unwrap();
    let run = || {
        rig.with_key()
            .args(["-i", "urls.txt", "-o", "out", "-q"])
            .output()
            .unwrap()
    };

    let first = run();
    let second = run();

    assert_eq!(first.status.code(), Some(8));
    assert_eq!(second.status.code(), Some(6));
    let counts = asked(&rig.server).await;
    assert_eq!(counts["https://e.com/ok"], 1);
    assert_eq!(counts["https://e.com/gone"], 1);
    assert_eq!(counts["https://e.com/later"], 2);
    let out = rig.work.path().join("out");
    assert_eq!(
        std::fs::read_to_string(out.join("e.com/ok.md")).unwrap(),
        "# https://e.com/ok\n"
    );
    let journal = std::fs::read_to_string(out.join(journal::FILE_NAME)).unwrap();
    assert_eq!(journal.lines().count(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_journal_cut_off_mid_line_resumes_cleanly() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    for url in urls(3) {
        serve(&rig.server, &url, 200, page_with(&url, &[], 1)).await;
    }
    let out = rig.work.path().join("out");
    std::fs::create_dir_all(out.join("e.com")).unwrap();
    std::fs::write(out.join("e.com/p0.md"), "kept").unwrap();
    let done = json!({"v": 1, "url": "https://e.com/p0", "format": "markdown", "status": "ok", "file": "e.com/p0.md", "credits": 1, "ms": 5, "at": "2026-11-21T00:00:00Z"});
    std::fs::write(
        out.join(journal::FILE_NAME),
        format!("{done}\n{{\"v\":1,\"url\":\"https://e.com/p1"),
    )
    .unwrap();

    let output = rig
        .with_key()
        .args(urls(3))
        .args(["-o", "out", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let counts = asked(&rig.server).await;
    assert_eq!(counts.get("https://e.com/p0"), None);
    assert_eq!(
        (counts["https://e.com/p1"], counts["https://e.com/p2"]),
        (1, 1)
    );
    assert_eq!(lines(&output).last().unwrap()["summary"]["skipped"], 1);
    assert_eq!(
        std::fs::read_to_string(out.join("e.com/p0.md")).unwrap(),
        "kept"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_another_run_holds_is_refused() {
    let rig = Rig::start().await;
    let out = rig.work.path().join("out");
    let held = Journal::open(&out).unwrap();

    let output = rig
        .with_key()
        .args(["a.com", "b.com", "-o", "out"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr_of(&output).contains("Another crawl is writing into"));
    held.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn several_pages_need_a_folder_or_json() {
    let rig = Rig::start().await;

    let output = rig.with_key().args(["a.com", "b.com"]).output().unwrap();
    let dash = rig
        .with_key()
        .args(["a.com", "b.com", "-o", "-"])
        .output()
        .unwrap();
    let site = rig
        .with_key()
        .args(["site", "a.com", "-o", "-"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert!(stderr_of(&output).contains("-o <folder>"));
    for refused in [&dash, &site] {
        assert_eq!(refused.status.code(), Some(2));
        let told = stderr_of(refused);
        assert!(
            told.contains(
                "`-o -` prints one page; several pages stream to stdout only with --json."
            ),
            "{told}"
        );
    }
    assert!(rig.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_key_stops_the_run_with_exit_3() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 1).await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401).set_body_json(failure("UNAUTHORIZED", false, "m")))
        .mount(&rig.server)
        .await;

    let output = rig.with_key().args(urls(5)).arg("--json").output().unwrap();

    assert_eq!(output.status.code(), Some(3));
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_keeps_what_finished_and_the_rerun_reads_only_the_rest() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 1).await;
    serve(
        &rig.server,
        "https://e.com/a",
        200,
        page_with("https://e.com/a", &[], 1),
    )
    .await;
    serve(
        &rig.server,
        "https://e.com/b",
        200,
        page_with("https://e.com/b", &[], 1),
    )
    .await;
    Mock::given(method("POST"))
        .and(wiremock::matchers::body_partial_json(
            json!({"url": "https://e.com/c"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;
    serve(
        &rig.server,
        "https://e.com/c",
        200,
        page_with("https://e.com/c", &[], 1),
    )
    .await;
    let args = ["e.com/a", "e.com/b", "e.com/c", "-o", "out", "--json"];
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("crawl"))
        .env_clear()
        .current_dir(rig.work.path())
        .env("CRAWLAPI_API_URL", rig.server.uri())
        .env("CRAWLAPI_CONFIG_DIR", rig.config_dir())
        .env("CRAWLAPI_API_KEY", KEY)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while !asked(&rig.server).await.contains_key("https://e.com/c") {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let stopped = child.wait_with_output().unwrap();
    let rerun = rig.with_key().args(args).output().unwrap();

    assert_eq!(stopped.status.code(), Some(130));
    let summary = lines(&stopped).last().unwrap()["summary"].clone();
    assert_eq!(summary["ok"], 2);
    assert_eq!(rerun.status.code(), Some(0), "{}", stderr_of(&rerun));
    let counts = asked(&rig.server).await;
    assert_eq!(
        (
            counts["https://e.com/a"],
            counts["https://e.com/b"],
            counts["https://e.com/c"]
        ),
        (1, 1, 2)
    );
    assert_eq!(lines(&rerun).last().unwrap()["summary"]["skipped"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn non_retryable_no_content_is_final_and_skipped_on_resume() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    serve(
        &rig.server,
        "https://e.com/ok",
        200,
        page_with("https://e.com/ok", &[], 1),
    )
    .await;
    serve(
        &rig.server,
        "https://e.com/thin.pdf",
        422,
        failure("NO_CONTENT", false, "Only 13 words."),
    )
    .await;
    let args = ["e.com/ok", "e.com/thin.pdf", "-o", "out", "--json"];

    let first = rig.with_key().args(args).output().unwrap();
    let second = rig.with_key().args(args).output().unwrap();

    assert_eq!(first.status.code(), Some(8), "{}", stderr_of(&first));
    assert_eq!(second.status.code(), Some(0), "{}", stderr_of(&second));
    let counts = asked(&rig.server).await;
    assert_eq!(
        (counts["https://e.com/ok"], counts["https://e.com/thin.pdf"]),
        (1, 1)
    );
    assert_eq!(
        lines(&second).last().unwrap()["summary"]["skipped_failed"],
        1
    );
}
