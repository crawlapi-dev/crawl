//! The client's retries against a recorded crawlapi: a service hiccup is sent again, a page
//! failure or a refusal never is, so a page is never paid for twice.

mod common;

use std::path::PathBuf;
use std::time::Duration;

use common::{failure, page};
use crawlapi::api::{self, Backoff, Client};
use crawlapi::codes;
use crawlapi::config::Settings;
use crawlapi::wire::Format;
use secrecy::SecretString;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FAST: Backoff = Backoff {
    server: [Duration::from_millis(10), Duration::from_millis(10)],
    rate_limited_default: Duration::from_millis(10),
    slow_down: Duration::from_millis(10),
};

fn client(server: &MockServer) -> Client {
    let settings = Settings {
        api_url: server.uri(),
        app_url: server.uri(),
        format: Format::Markdown,
        timeout_ms: None,
        dir: PathBuf::new(),
    };
    Client::new(&settings, Some(SecretString::from(common::KEY)), None, FAST).unwrap()
}

async fn answers(server: &MockServer, responses: Vec<ResponseTemplate>) {
    for (index, response) in responses.into_iter().enumerate() {
        Mock::given(method("POST"))
            .and(path("/v1/scrape"))
            .respond_with(response)
            .up_to_n_times(1)
            .with_priority(u8::try_from(index + 1).unwrap())
            .mount(server)
            .await;
    }
}

async fn sent(server: &MockServer) -> usize {
    server.received_requests().await.unwrap().len()
}

#[tokio::test]
async fn an_engine_failure_and_a_gateway_error_are_sent_again() {
    let server = MockServer::start().await;
    answers(
        &server,
        vec![
            ResponseTemplate::new(500).set_body_json(failure("ENGINE_FAILED", true, "m")),
            ResponseTemplate::new(502).set_body_string("<html>Bad gateway</html>"),
            ResponseTemplate::new(200).set_body_json(page("https://e.com/", "ok")),
        ],
    )
    .await;

    let scrape = client(&server)
        .scrape("https://e.com", Format::Markdown, None, api::READ)
        .await;

    assert_eq!(
        scrape.result.unwrap().scraped.data.markdown.as_deref(),
        Some("ok")
    );
    assert_eq!(sent(&server).await, 3);
}

#[tokio::test]
async fn a_service_that_stays_down_is_given_up_after_two_retries() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503).set_body_string("<html>down</html>"))
        .mount(&server)
        .await;

    let problem = client(&server)
        .scrape("https://e.com", Format::Markdown, None, api::READ)
        .await
        .result
        .unwrap_err();

    assert_eq!(problem.code, codes::NETWORK_ERROR);
    assert!(problem.message.contains("HTTP 503"));
    assert_eq!(sent(&server).await, 3);
}

#[tokio::test]
async fn a_page_failure_and_a_refusal_are_never_sent_again() {
    for (status, code, retryable) in [
        (422, "BLOCKED", true),
        (408, "TIMEOUT", true),
        (401, "UNAUTHORIZED", false),
        (402, "INSUFFICIENT_CREDITS", false),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(failure(code, retryable, "m")),
            )
            .mount(&server)
            .await;

        let problem = client(&server)
            .scrape("https://e.com", Format::Markdown, None, api::READ)
            .await
            .result
            .unwrap_err();

        assert_eq!((problem.code.as_str(), sent(&server).await), (code, 1));
    }
}

#[tokio::test]
async fn a_rate_limit_waits_its_retry_after_unless_the_caller_paces_itself() {
    let server = MockServer::start().await;
    let limited = || {
        ResponseTemplate::new(429)
            .insert_header("retry-after", "0")
            .set_body_json(failure("RATE_LIMITED", true, "m"))
    };
    answers(
        &server,
        vec![
            limited(),
            limited(),
            ResponseTemplate::new(200).set_body_json(page("https://e.com/", "ok")),
        ],
    )
    .await;
    let paced = MockServer::start().await;
    answers(&paced, vec![limited()]).await;

    let waited = client(&server)
        .scrape("https://e.com", Format::Markdown, None, api::READ)
        .await;
    let returned = client(&paced)
        .scrape("https://e.com", Format::Markdown, None, api::ONCE)
        .await;

    assert!(waited.result.is_ok());
    assert_eq!(sent(&server).await, 3);
    let problem = returned.result.unwrap_err();
    assert_eq!(
        (problem.code.as_str(), problem.retry_after_s),
        ("RATE_LIMITED", Some(0))
    );
    assert_eq!(sent(&paced).await, 1);
}

#[tokio::test]
async fn a_rate_limit_is_waited_out_at_most_five_times() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(failure("RATE_LIMITED", true, "m")),
        )
        .mount(&server)
        .await;

    let problem = client(&server)
        .scrape("https://e.com", Format::Markdown, None, api::READ)
        .await
        .result
        .unwrap_err();

    assert_eq!(
        (problem.code.as_str(), sent(&server).await),
        ("RATE_LIMITED", 5)
    );
}

#[tokio::test]
async fn the_rate_limit_headers_come_back_with_the_page() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "RateLimit-Policy",
                    r#""minute";q=100;w=60, "concurrency";q=5;qu="concurrent-requests""#,
                )
                .insert_header("RateLimit", r#""minute";r=42;t=1, "concurrency";r=4"#)
                .set_body_json(page("https://e.com/", "ok")),
        )
        .mount(&server)
        .await;

    let scrape = client(&server)
        .scrape("https://e.com", Format::Markdown, None, api::READ)
        .await;

    assert_eq!(scrape.quota.per_minute, Some(100));
    assert_eq!(scrape.quota.remaining, Some(42));
    assert_eq!(scrape.quota.concurrency, Some(5));
}

#[tokio::test]
async fn an_answer_over_8_mib_is_refused_unread() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("x".repeat(api::MAX_BODY_BYTES + 1)),
        )
        .mount(&server)
        .await;

    let problem = client(&server)
        .scrape("https://e.com", Format::Markdown, None, api::READ)
        .await
        .result
        .unwrap_err();

    assert_eq!(problem.code, codes::NETWORK_ERROR);
    assert!(problem.message.contains("8 MiB"));
}

#[tokio::test]
async fn nothing_listening_is_a_network_error() {
    let settings = Settings {
        api_url: "http://127.0.0.1:1".to_owned(),
        app_url: "http://127.0.0.1:1".to_owned(),
        format: Format::Markdown,
        timeout_ms: None,
        dir: PathBuf::new(),
    };
    let gone = Client::new(&settings, Some(SecretString::from(common::KEY)), None, FAST).unwrap();

    let problem = gone
        .scrape("https://e.com", Format::Markdown, None, api::READ)
        .await
        .result
        .unwrap_err();

    assert_eq!(problem.code, codes::NETWORK_ERROR);
    assert!(problem.retryable);
}

#[tokio::test]
async fn the_account_is_read_and_its_failure_keeps_the_api_code() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/account"))
        .respond_with(ResponseTemplate::new(200).set_body_json(common::account(100, 5)))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/account"))
        .respond_with(ResponseTemplate::new(401).set_body_json(failure("UNAUTHORIZED", false, "m")))
        .mount(&server)
        .await;

    let account = client(&server).account().await.unwrap();
    let refused = client(&server).account().await.unwrap_err();

    assert_eq!(
        (
            account.limits.rate_limit_per_min,
            account.limits.max_concurrency
        ),
        (100, 5)
    );
    assert_eq!(refused.code, "UNAUTHORIZED");
}

#[tokio::test]
async fn a_gateway_timeout_or_an_unknown_500_is_never_sent_again() {
    for response in [
        ResponseTemplate::new(504).set_body_string("<html>Gateway Timeout</html>"),
        ResponseTemplate::new(500).set_body_string("<html>oops</html>"),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(response)
            .mount(&server)
            .await;

        let problem = client(&server)
            .scrape("https://e.com", Format::Markdown, None, api::READ)
            .await
            .result
            .unwrap_err();

        assert_eq!(
            (problem.code.as_str(), sent(&server).await),
            (codes::NETWORK_ERROR, 1)
        );
    }
}

#[tokio::test]
async fn a_429_without_our_envelope_is_a_rate_limit_with_its_wait() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .set_body_string("<html>slow down</html>"),
        )
        .mount(&server)
        .await;

    let problem = client(&server)
        .scrape("https://e.com", Format::Markdown, None, api::ONCE)
        .await
        .result
        .unwrap_err();

    assert_eq!(
        (
            problem.code.as_str(),
            problem.retryable,
            problem.retry_after_s
        ),
        ("RATE_LIMITED", true, Some(7))
    );
}
