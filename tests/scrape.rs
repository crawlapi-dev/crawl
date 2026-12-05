//! One page through the real binary: every output mode, every failure path, and the key kept
//! out of everything printed.

mod common;

use std::io::Read;
use std::process::Stdio;
use std::time::Duration;

use common::{KEY, Rig, failure, page, stderr_of, stdout_of};
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, header_regex, method, path};
use wiremock::{Mock, ResponseTemplate};

async fn answering(rig: &Rig, status: u16, body: Value) {
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&rig.server)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn markdown_goes_to_stdout_byte_for_byte_in_a_pipe() {
    let rig = Rig::start().await;
    let markdown = "# Title\n\nbody \u{1b}]52;c;eA==\u{7} kept\n";
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .and(header_regex(
            "user-agent",
            r"^crawl/\d+\.\d+\.\d+ \([a-z]+-[a-z0-9_]+; mode=page\)$",
        ))
        .and(body_json(
            json!({"url": "https://example.com", "format": "markdown"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(page("https://example.com/", markdown)),
        )
        .expect(1)
        .mount(&rig.server)
        .await;

    let output = rig.with_key().arg("example.com").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), markdown);
    assert_eq!(stderr_of(&output), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn json_prints_the_envelope_verbatim_with_the_typed_url_first() {
    let rig = Rig::start().await;
    answering(&rig, 200, page("https://example.com/", "# T\n")).await;

    let output = rig
        .with_key()
        .args(["example.com", "--json"])
        .output()
        .unwrap();

    let text = stdout_of(&output);
    assert_eq!(output.status.code(), Some(0));
    assert!(
        text.starts_with(r#"{"url":"example.com","success":true,"request_id":"req_page""#),
        "{text}"
    );
    assert_eq!(text.lines().count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn format_json_prints_the_page_data_and_sends_the_timeout_in_ms() {
    let rig = Rig::start().await;
    let mut answer = page("https://shop.example/", "");
    answer["data"]["json"] =
        json!({"tables": [], "jsonld": [{"@type": "Product"}], "embedded": []});
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .and(body_json(
            json!({"url": "https://shop.example/p", "format": "json", "timeout": 45000}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(answer))
        .expect(1)
        .mount(&rig.server)
        .await;

    let output = rig
        .with_key()
        .args([
            "scrape",
            "https://shop.example/p",
            "-f",
            "json",
            "-t",
            "45s",
        ])
        .output()
        .unwrap();

    let data: Value = serde_json::from_str(&stdout_of(&output)).unwrap();
    assert_eq!(data["jsonld"][0]["@type"], "Product");
}

#[tokio::test(flavor = "multi_thread")]
async fn output_writes_the_file_and_links_lists_the_links() {
    let rig = Rig::start().await;
    answering(&rig, 200, page("https://example.com/", "# Saved\n")).await;

    let written = rig
        .with_key()
        .args(["example.com", "-o", "page.md"])
        .output()
        .unwrap();
    let links = rig
        .with_key()
        .args(["example.com", "--links"])
        .output()
        .unwrap();

    assert_eq!(written.status.code(), Some(0));
    assert_eq!(stdout_of(&written), "");
    assert_eq!(
        std::fs::read_to_string(rig.work.path().join("page.md")).unwrap(),
        "# Saved\n"
    );
    assert_eq!(
        stdout_of(&links),
        "https://example.com/a\nhttps://example.com/b\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_failure_is_explained_on_stderr_and_exits_by_its_class() {
    let rig = Rig::start().await;
    let mut blocked = failure(
        "BLOCKED",
        true,
        "The site's protection refused every attempt.",
    );
    blocked["error"]["vendor"] = json!("cloudflare");
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .respond_with(ResponseTemplate::new(422).set_body_json(blocked))
        .expect(2)
        .mount(&rig.server)
        .await;

    let human = rig
        .with_key()
        .arg("shop.example.com/item")
        .output()
        .unwrap();
    let machine = rig
        .with_key()
        .args(["shop.example.com/item", "--json"])
        .output()
        .unwrap();

    let told = stderr_of(&human);
    assert_eq!(human.status.code(), Some(6));
    assert_eq!(stdout_of(&human), "");
    assert!(
        told.contains("Couldn't read shop.example.com/item — BLOCKED (cloudflare)"),
        "{told}"
    );
    assert!(
        told.contains("Cost: 0 credits. This can work later"),
        "{told}"
    );
    assert!(told.contains("request req_fail"), "{told}");
    assert_eq!(machine.status.code(), Some(6));
    let document: Value = serde_json::from_str(&stdout_of(&machine)).unwrap();
    assert_eq!(document["url"], "shop.example.com/item");
    assert_eq!(document["error"]["vendor"], "cloudflare");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_final_failure_exits_5_and_credits_exit_4() {
    let rig = Rig::start().await;
    for (code, status, retryable, exit) in [
        ("NOT_FOUND", 404, false, 5),
        ("BLOCKED", 422, false, 5),
        ("INSUFFICIENT_CREDITS", 402, false, 4),
        ("INVALID_REQUEST", 400, false, 2),
        ("TIMEOUT", 408, true, 6),
    ] {
        rig.server.reset().await;
        answering(&rig, status, failure(code, retryable, "m")).await;

        let output = rig.with_key().arg("example.com").output().unwrap();

        assert_eq!(output.status.code(), Some(exit), "{code}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cap_below_the_dearest_price_still_reads_the_page_and_zero_is_refused() {
    let rig = Rig::start().await;
    answering(&rig, 200, page("https://example.com/", "# T\n")).await;

    let capped = rig
        .with_key()
        .args(["example.com", "--max-credits", "10"])
        .output()
        .unwrap();
    let zero = rig
        .with_key()
        .args(["example.com", "--max-credits", "0"])
        .output()
        .unwrap();

    assert_eq!(capped.status.code(), Some(0), "{}", stderr_of(&capped));
    assert_eq!(stdout_of(&capped), "# T\n");
    assert_eq!(zero.status.code(), Some(2));
    assert_eq!(rig.server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn links_as_json_dash_as_stdout_and_text_ending_in_a_newline() {
    let rig = Rig::start().await;
    answering(&rig, 200, page("https://example.com/", "no newline")).await;

    let links = rig
        .with_key()
        .args(["example.com", "--links", "--json"])
        .output()
        .unwrap();
    let dash = rig
        .with_key()
        .args(["example.com", "-o", "-"])
        .output()
        .unwrap();
    let saved = rig
        .with_key()
        .args(["example.com", "-o", "page.md", "--links"])
        .output()
        .unwrap();

    let document: Value = serde_json::from_str(&stdout_of(&links)).unwrap();
    assert_eq!(
        document,
        json!({
            "url": "example.com",
            "success": true,
            "request_id": "req_page",
            "links": ["https://example.com/a", "https://example.com/b"],
            "usage": {"credits": 1, "remaining": 9431},
        })
    );
    assert_eq!(dash.status.code(), Some(0), "{}", stderr_of(&dash));
    assert_eq!(stdout_of(&dash), "no newline\n");
    assert!(!rig.work.path().join("-").exists());
    assert_eq!(
        std::fs::read_to_string(rig.work.path().join("page.md")).unwrap(),
        "https://example.com/a\nhttps://example.com/b\n"
    );
    assert!(
        stderr_of(&saved).contains("example.com · 2 links · 1 credit · 9,431 left"),
        "{}",
        stderr_of(&saved)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_key_nothing_is_sent_and_it_exits_3() {
    let rig = Rig::start().await;

    let human = rig.crawl().arg("example.com").output().unwrap();
    let machine = rig
        .crawl()
        .args(["example.com", "--json"])
        .output()
        .unwrap();

    assert_eq!(human.status.code(), Some(3));
    assert!(stderr_of(&human).contains("Can't read example.com — NO_API_KEY"));
    let document: Value = serde_json::from_str(&stdout_of(&machine)).unwrap();
    assert_eq!(
        document,
        json!({"url": "example.com", "success": false, "error": {"code": "NO_API_KEY", "message": "No API key: run `crawl login`, or set CRAWLAPI_API_KEY.", "retryable": false}})
    );
    assert!(rig.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_key_never_reaches_stdout_or_stderr() {
    let rig = Rig::start().await;
    answering(
        &rig,
        401,
        failure("UNAUTHORIZED", false, &format!("The key {KEY} is unknown.")),
    )
    .await;

    let output = rig.with_key().arg("example.com").output().unwrap();

    assert_eq!(output.status.code(), Some(3));
    let printed = format!("{}{}", stdout_of(&output), stderr_of(&output));
    assert!(!printed.contains(KEY), "{printed}");
    assert!(printed.contains("ck_••••"), "{printed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sign_in_wall_is_returned_and_flagged() {
    let rig = Rig::start().await;
    let mut wall = page("https://x.com/", "Sign in to X\n");
    wall["data"]["metadata"]["login_required"] = json!(true);
    wall["data"]["metadata"]["truncated"] = json!(true);
    wall["usage"]["credits"] = json!(0);
    answering(&rig, 200, wall).await;

    let output = rig.with_key().arg("x.com").output().unwrap();
    let machine = rig.with_key().args(["x.com", "--json"]).output().unwrap();
    let links = rig
        .with_key()
        .args(["x.com", "--links", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stdout_of(&output), "Sign in to X\n");
    let told = stderr_of(&output);
    assert!(told.contains("x.com shows a sign-in wall — returned the wall's own text · 0 credits"));
    assert!(told.contains("output is cut"));
    let document: Value = serde_json::from_str(&stdout_of(&machine)).unwrap();
    assert_eq!(document["data"]["metadata"]["login_required"], true);
    let listed: Value = serde_json::from_str(&stdout_of(&links)).unwrap();
    assert_eq!(listed["metadata"], json!({"login_required": true}));
    for quiet in [&machine, &links] {
        assert!(
            !stderr_of(quiet).contains("sign-in wall"),
            "{}",
            stderr_of(quiet)
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_agent_is_named_in_the_user_agent() {
    let rig = Rig::start().await;
    Mock::given(method("POST"))
        .and(header_regex(
            "user-agent",
            r"^crawl/\S+ \(\S+; mode=page; agent=claude-code\)$",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(page("https://e.com/", "x")))
        .expect(1)
        .mount(&rig.server)
        .await;

    let output = rig
        .with_key()
        .env("CLAUDECODE", "1")
        .arg("e.com")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_pipe_ends_the_run_quietly() {
    let rig = Rig::start().await;
    answering(&rig, 200, page("https://e.com/", &"word ".repeat(400_000))).await;
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("crawl"))
        .env_clear()
        .env("CRAWLAPI_API_URL", rig.server.uri())
        .env("CRAWLAPI_CONFIG_DIR", rig.config_dir())
        .env("CRAWLAPI_API_KEY", KEY)
        .arg("e.com")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 16];
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut first).unwrap();
    drop(stdout);

    let status = child.wait().unwrap();

    assert_eq!(status.code(), Some(0));
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_cancels_the_request_and_exits_130() {
    let rig = Rig::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(page("https://e.com/", "x"))
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&rig.server)
        .await;
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("crawl"))
        .env_clear()
        .env("CRAWLAPI_API_URL", rig.server.uri())
        .env("CRAWLAPI_CONFIG_DIR", rig.config_dir())
        .env("CRAWLAPI_API_KEY", KEY)
        .args(["e.com", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while rig.server.received_requests().await.unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(130));
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(document["error"]["code"], "INTERRUPTED");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_word_that_is_no_url_is_refused_with_a_suggestion_and_no_request() {
    let rig = Rig::start().await;

    let typo = rig.with_key().arg("scrap").output().unwrap();
    let double_crawl = rig
        .with_key()
        .args(["crawl", "example.com"])
        .output()
        .unwrap();
    let typo_with_url = rig
        .with_key()
        .args(["scrap", "example.com", "--json"])
        .output()
        .unwrap();
    let bare = rig.with_key().output().unwrap();

    assert_eq!(typo.status.code(), Some(2));
    assert!(stderr_of(&typo).contains("Did you mean: `crawl scrape`"));
    assert!(!stderr_of(&typo).contains("Cost: 0 credits"));
    assert_eq!(double_crawl.status.code(), Some(2));
    assert!(stderr_of(&double_crawl).contains("Run: `crawl example.com`"));
    assert_eq!(typo_with_url.status.code(), Some(2));
    assert!(stdout_of(&typo_with_url).contains("Did you mean: `crawl scrape example.com`"));
    assert_eq!(bare.status.code(), Some(0));
    assert!(stdout_of(&bare).contains("Examples:"));
    assert!(rig.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_504_with_or_without_our_envelope_has_an_unknown_cost() {
    for answer in [
        ResponseTemplate::new(504).set_body_string("<html>504</html>"),
        ResponseTemplate::new(504).set_body_json(failure("INTERNAL", true, "Upstream timed out.")),
    ] {
        let rig = Rig::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/scrape"))
            .respond_with(answer)
            .expect(2)
            .mount(&rig.server)
            .await;

        let output = rig.with_key().arg("timeout.com").output().unwrap();
        let machine = rig
            .with_key()
            .args(["timeout.com", "--json"])
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(7));
        let stderr = stderr_of(&output);
        assert!(stderr.contains("Cost: unknown"), "{stderr}");
        assert!(!stderr.contains("Cost: 0 credits"), "{stderr}");
        assert!(!stderr.contains("Retry with backoff"), "{stderr}");
        assert_eq!(
            stderr.matches("may still have been charged").count(),
            1,
            "{stderr}"
        );
        let document: Value = serde_json::from_str(&stdout_of(&machine)).unwrap();
        assert_eq!(document.get("cost"), Some(&Value::Null), "{document}");
        assert_eq!(document["error"]["retryable"], false, "{document}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_failure_gives_its_next_step_once_and_names_a_refused_keys_source() {
    let rig = Rig::start().await;
    let mut told = Vec::new();
    for (code, status, message) in [
        (
            "BLOCKED",
            402,
            "Pay first (HTTP 402); retrying will not help.",
        ),
        (
            "INSUFFICIENT_CREDITS",
            402,
            "Too low. Buy credits at https://app.crawlapi.dev/billing.",
        ),
        ("UNAUTHORIZED", 401, "The API key is unknown or revoked."),
    ] {
        rig.server.reset().await;
        answering(&rig, status, failure(code, false, message)).await;
        told.push(stderr_of(&rig.with_key().arg("e.com").output().unwrap()).to_lowercase());
    }
    told.push(stderr_of(&rig.crawl().arg("e.com").output().unwrap()).to_lowercase());

    let [paywall, broke, refused, no_key] = told.as_slice() else {
        unreachable!()
    };
    assert_eq!(
        paywall.matches("retrying will not help").count(),
        1,
        "{paywall}"
    );
    assert!(
        broke.contains("crawl billing packs") && !broke.contains("--max-credits"),
        "{broke}"
    );
    assert!(refused.contains("(key from crawlapi_api_key)"), "{refused}");
    assert_eq!(no_key.matches("crawl login").count(), 1, "{no_key}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_with_a_wrong_command_gets_the_whole_help() {
    let rig = Rig::start().await;

    let person = rig
        .with_key()
        .args(["example.com", "--frmat", "json"])
        .output()
        .unwrap();
    let agent = rig
        .with_key()
        .env("AI_AGENT", "codex")
        .args(["example.com", "--frmat", "json"])
        .output()
        .unwrap();
    let sub_agent = rig
        .with_key()
        .env("AI_AGENT", "codex")
        .args(["keys", "revoke", "--prefix", "ck_abc"])
        .output()
        .unwrap();

    assert_eq!(
        (
            person.status.code(),
            agent.status.code(),
            sub_agent.status.code()
        ),
        (Some(2), Some(2), Some(2))
    );
    assert!(!stderr_of(&person).contains("Examples:"));
    assert!(stderr_of(&agent).contains("Examples:"));
    for output in [&person, &agent, &sub_agent] {
        assert_eq!(stdout_of(output), "");
    }
    let sub_help = stderr_of(&sub_agent);
    assert!(sub_help.contains("<ID_OR_PREFIX>"), "{sub_help}");
    assert!(!sub_help.contains("Examples:"), "{sub_help}");
    assert_eq!(
        sub_help
            .matches("Usage: crawl keys revoke [OPTIONS] <ID_OR_PREFIX>")
            .count(),
        1,
        "{sub_help}"
    );
    assert!(
        sub_help.contains("unexpected argument '--prefix'"),
        "{sub_help}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_url_with_a_scheme_in_its_query_still_gets_https() {
    let rig = Rig::start().await;
    Mock::given(method("POST"))
        .and(body_json(
            json!({"url": "https://example.com/go?u=https://x.com", "format": "markdown"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(page("https://example.com/", "ok")))
        .expect(1)
        .mount(&rig.server)
        .await;

    let output = rig
        .with_key()
        .arg("example.com/go?u=https://x.com")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_file_for_one_page_is_made_ready_before_the_page_is_paid_for() {
    let rig = Rig::start().await;
    answering(&rig, 200, page("https://e.com/", "x")).await;
    std::fs::create_dir_all(rig.work.path().join("folder")).unwrap();
    std::fs::write(rig.work.path().join("file"), "x").unwrap();
    let read = |path: &str| rig.with_key().args(["e.com", "-o", path]).output().unwrap();

    let into_folder = read("folder");
    let under_file = read("file/page.md");
    let sent_before = rig.server.received_requests().await.unwrap().len();
    let nested = read("no/such/folder/page.md");

    for refused in [&into_folder, &under_file] {
        assert_eq!(refused.status.code(), Some(2), "{}", stderr_of(refused));
        assert!(!stderr_of(refused).contains("bug in crawl"));
        assert!(!stderr_of(refused).contains("Cost"));
    }
    assert!(stderr_of(&into_folder).contains("is a folder"));
    assert_eq!(sent_before, 0);
    assert_eq!(nested.status.code(), Some(0), "{}", stderr_of(&nested));
    let saved = rig.work.path().join("no/such/folder/page.md");
    assert_eq!(std::fs::read_to_string(saved).unwrap(), "x\n");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_scrape_leaves_no_newly_created_empty_folders_behind() {
    let rig = Rig::start().await;
    answering(&rig, 422, failure("NO_CONTENT", false, "Too few words.")).await;

    let failed = rig
        .with_key()
        .args(["e.com", "-o", "fresh/deep/page.md"])
        .output()
        .unwrap();

    assert_eq!(failed.status.code(), Some(5), "{}", stderr_of(&failed));
    assert!(!rig.work.path().join("fresh").exists());
}
