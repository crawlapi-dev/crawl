//! `slow_down` through the library, so the poll's added wait can be short; alone in its test
//! binary because it sets the environment the login reads.

mod common;

use std::time::{Duration, Instant};

use common::{KEY, Rig};
use crawlapi::api::Backoff;
use crawlapi::args::Global;
use crawlapi::codes::Exit;
use crawlapi::session::Session;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

#[tokio::test(flavor = "multi_thread")]
async fn slow_down_stretches_the_poll_interval() {
    let rig = Rig::start().await;
    Mock::given(method("POST"))
        .and(path("/api/cli/device"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "d".repeat(43),
            "user_code": "WDJB-MJHT",
            "verification_uri": "https://app.example/cli",
            "verification_uri_complete": "https://app.example/cli?code=WDJB-MJHT",
            "expires_in": 600,
            "interval": 0,
        })))
        .mount(&rig.server)
        .await;
    for (priority, body) in [
        (1, json!({"error": "slow_down"})),
        (2, json!({"error": "slow_down"})),
    ] {
        Mock::given(method("POST"))
            .and(path("/api/cli/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(body))
            .up_to_n_times(1)
            .with_priority(priority)
            .mount(&rig.server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/api/cli/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "api_key": KEY, "key_id": "k", "prefix": "ck_AbCdEfG", "name": "n", "scope": "cli", "email": "you@example.com",
        })))
        .with_priority(3)
        .mount(&rig.server)
        .await;
    // SAFETY: the only test in this binary; nothing else reads the environment meanwhile.
    unsafe {
        std::env::set_var("CRAWLAPI_APP_URL", rig.server.uri());
        std::env::set_var("CRAWLAPI_CONFIG_DIR", rig.config_dir());
        std::env::remove_var("CRAWLAPI_API_KEY");
    }
    let session = Session {
        global: Global::default(),
        agent: None,
        cwd: rig.work.path().to_owned(),
        backoff: Backoff {
            server: [Duration::from_millis(1); 2],
            rate_limited_default: Duration::from_millis(1),
            slow_down: Duration::from_millis(150),
        },
    };
    let started = Instant::now();

    let exit = crawlapi::auth::login::login(&session, false, true, false).await;

    assert_eq!(exit, Exit::Ok);
    assert!(started.elapsed() >= Duration::from_millis(150 + 300));
    assert!(rig.config_dir().join("credentials.toml").is_file());
}
