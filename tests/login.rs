//! `crawl login` against a recorded control: the device grant from code to saved key, every way
//! it ends, the piped key, and `crawl logout`.

mod common;

use common::{KEY, Rig, account, stderr_of, stdout_of};
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, ResponseTemplate};

const DEVICE_CODE: &str = "dDdDdDdDdDdDdDdDdDdDdDdDdDdDdDdDdDdDdDdDdDd";

async fn device(rig: &Rig) {
    Mock::given(method("POST"))
        .and(path("/api/cli/device"))
        .and(body_partial_json(
            json!({"client": format!("crawl/{}", env!("CARGO_PKG_VERSION"))}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": DEVICE_CODE,
            "user_code": "WDJB-MJHT",
            "verification_uri": format!("{}/cli", rig.server.uri()),
            "verification_uri_complete": format!("{}/cli?code=WDJB-MJHT", rig.server.uri()),
            "expires_in": 600,
            "interval": 0,
        })))
        .expect(1)
        .mount(&rig.server)
        .await;
}

/// The token route answering each of `answers` once, in order.
async fn token(rig: &Rig, answers: Vec<(u16, Value)>) {
    for (index, (status, body)) in answers.into_iter().enumerate() {
        Mock::given(method("POST"))
            .and(path("/api/cli/token"))
            .and(body_partial_json(json!({"device_code": DEVICE_CODE})))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .up_to_n_times(1)
            .with_priority(u8::try_from(index + 1).unwrap())
            .mount(&rig.server)
            .await;
    }
}

fn refused(error: &str) -> (u16, Value) {
    (400, json!({"error": error, "request_id": "r"}))
}

fn granted() -> (u16, Value) {
    (
        200,
        json!({"api_key": KEY, "key_id": "11111111-1111-1111-1111-111111111111", "prefix": "ck_AbCdEfG", "name": "crawl on laptop", "scope": "cli", "email": "you@example.com"}),
    )
}

fn saved(rig: &Rig) -> Option<String> {
    std::fs::read_to_string(rig.config_dir().join("credentials.toml")).ok()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_approved_grant_saves_the_key_privately() {
    let rig = Rig::start().await;
    device(&rig).await;
    token(
        &rig,
        vec![
            refused("authorization_pending"),
            refused("authorization_pending"),
            granted(),
        ],
    )
    .await;

    let output = rig.crawl().arg("login").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let told = stderr_of(&output);
    assert!(told.contains("cli?code=WDJB-MJHT"), "{told}");
    assert!(
        told.contains("Signed in as you@example.com · key ck_AbCdEfG… (cli) saved to"),
        "{told}"
    );
    assert!(!told.contains(KEY));
    assert_eq!(stdout_of(&output), "");
    assert_eq!(saved(&rig).unwrap(), format!("api_key = \"{KEY}\"\n"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(rig.config_dir().join("credentials.toml"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let polls = rig
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path() == "/api/cli/token")
        .count();
    assert_eq!(polls, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn json_tells_an_agent_what_to_ask_then_that_it_is_done() {
    let rig = Rig::start().await;
    device(&rig).await;
    token(&rig, vec![granted()]).await;

    let output = rig
        .crawl()
        .args(["login", "--json"])
        .env("CLAUDECODE", "1")
        .output()
        .unwrap();

    let documents: Vec<Value> = stdout_of(&output)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(documents.len(), 2);
    assert_eq!(documents[0]["status"], "action_required");
    assert_eq!(documents[0]["user_code"], "WDJB-MJHT");
    assert_eq!(documents[1]["status"], "authenticated");
    assert_eq!(documents[1]["email"], "you@example.com");
    assert!(!stdout_of(&output).contains(KEY));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mint_the_server_could_not_answer_is_polled_again() {
    let rig = Rig::start().await;
    device(&rig).await;
    token(
        &rig,
        vec![
            (503, json!({"error": "unavailable", "request_id": "r"})),
            granted(),
        ],
    )
    .await;

    let output = rig.crawl().arg("login").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(saved(&rig).is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_expired_or_refused_grant_saves_nothing_and_exits_3() {
    for (answer, said) in [
        (refused("access_denied"), "denied"),
        (refused("expired_token"), "expired"),
        (
            (409, json!({"error": "key_limit", "request_id": "r"})),
            "25 active keys",
        ),
        (
            (
                403,
                json!({"error": "account_suspended", "request_id": "r"}),
            ),
            "suspended",
        ),
    ] {
        let rig = Rig::start().await;
        device(&rig).await;
        token(&rig, vec![answer]).await;

        let output = rig.crawl().arg("login").output().unwrap();

        assert_eq!(output.status.code(), Some(3), "{said}");
        let told = stderr_of(&output);
        assert!(told.contains(said), "{told}");
        if matches!(said, "denied" | "expired") {
            assert!(!told.contains("CRAWLAPI_API_KEY"), "{told}");
            assert!(told.matches("crawl login").count() <= 1, "{told}");
        }
        assert!(saved(&rig).is_none());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_piped_key_is_checked_then_saved() {
    let rig = Rig::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/account"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(account(100, 5)))
        .expect(1)
        .mount(&rig.server)
        .await;

    let output = rig
        .crawl()
        .args(["login", "--key-stdin"])
        .write_stdin(format!("{KEY}\n"))
        .output()
        .unwrap();
    let bad = rig
        .crawl()
        .args(["login", "--key-stdin"])
        .write_stdin("sk_live_nope\n")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(stderr_of(&output).contains("Signed in as you@example.com"));
    assert_eq!(saved(&rig).unwrap(), format!("api_key = \"{KEY}\"\n"));
    assert_eq!(bad.status.code(), Some(2));
    assert!(!stderr_of(&bad).contains("sk_live_nope"));
}

#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_never_typed_at_a_terminal() {
    let rig = Rig::start().await;
    let binary = assert_cmd::cargo::cargo_bin("crawl");

    let output = std::process::Command::new("script")
        .args(["-q", "/dev/null"])
        .arg(&binary)
        .args(["login", "--key-stdin"])
        .env_clear()
        .env("CRAWLAPI_CONFIG_DIR", rig.config_dir())
        .env("CRAWLAPI_API_URL", rig.server.uri())
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();

    let told = String::from_utf8_lossy(&output.stdout);
    assert!(
        told.contains("typing it would put it in your shell history"),
        "{told}"
    );
    assert!(saved(&rig).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_revokes_the_key_then_forgets_it() {
    let rig = Rig::start().await;
    crawlapi::auth::store::save(rig.config_dir(), &secrecy::SecretString::from(KEY)).unwrap();
    Mock::given(method("DELETE"))
        .and(path("/v1/account/key"))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"success": true, "request_id": "r", "revoked": true})),
        )
        .expect(1)
        .mount(&rig.server)
        .await;

    let output = rig.crawl().arg("logout").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(stderr_of(&output).contains("revoked and removed"));
    assert!(saved(&rig).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_leaves_an_environment_key_alone() {
    let rig = Rig::start().await;

    let output = rig.with_key().arg("logout").output().unwrap();

    assert_eq!(output.status.code(), Some(0));
    assert!(stderr_of(&output).contains("comes from CRAWLAPI_API_KEY"));
    assert!(rig.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn logout_the_service_cannot_answer_forgets_the_key_and_says_it_is_still_active() {
    let rig = Rig::start().await;
    crawlapi::auth::store::save(rig.config_dir(), &secrecy::SecretString::from(KEY)).unwrap();
    Mock::given(method("DELETE"))
        .and(path("/v1/account/key"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>Bad gateway</html>"))
        .mount(&rig.server)
        .await;

    let output = rig.crawl().arg("logout").output().unwrap();

    assert_eq!(output.status.code(), Some(7));
    assert!(stderr_of(&output).contains("stays active until you revoke it at"));
    assert!(saved(&rig).is_none());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_c_while_waiting_for_the_approval_is_free_and_says_nothing_of_charges() {
    let rig = Rig::start().await;
    Mock::given(method("POST"))
        .and(path("/api/cli/device"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": DEVICE_CODE,
            "user_code": "WDJB-MJHT",
            "verification_uri": format!("{}/cli", rig.server.uri()),
            "verification_uri_complete": format!("{}/cli?code=WDJB-MJHT", rig.server.uri()),
            "expires_in": 600,
            "interval": 30,
        })))
        .mount(&rig.server)
        .await;
    let child = std::process::Command::new(assert_cmd::cargo::cargo_bin("crawl"))
        .env_clear()
        .env("CRAWLAPI_API_URL", rig.server.uri())
        .env("CRAWLAPI_APP_URL", rig.server.uri())
        .env("CRAWLAPI_CONFIG_DIR", rig.home.path())
        .env("CI", "1")
        .arg("login")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    while rig.server.received_requests().await.unwrap().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(130));
    let told = stderr_of(&output);
    assert!(told.contains("INTERRUPTED"), "{told}");
    assert!(
        !told.contains("charged") && !told.contains("Cost"),
        "{told}"
    );
    assert!(saved(&rig).is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn no_wait_starts_repeats_pending_and_completes_non_blockingly() {
    let rig = Rig::start().await;
    device(&rig).await;
    token(&rig, vec![refused("authorization_pending"), granted()]).await;

    let first = rig
        .crawl()
        .args(["login", "--no-wait", "--json"])
        .output()
        .unwrap();
    assert_eq!(first.status.code(), Some(3), "{}", stderr_of(&first));
    let doc1: Value = serde_json::from_str(&stdout_of(&first)).unwrap();
    assert_eq!(doc1["status"], "action_required");
    assert_eq!(doc1["user_code"], "WDJB-MJHT");
    assert!(!stdout_of(&first).contains(DEVICE_CODE));
    assert!(rig.config_dir().join("pending-login.toml").is_file());

    let second = rig
        .crawl()
        .args(["login", "--no-wait", "--json"])
        .output()
        .unwrap();
    assert_eq!(second.status.code(), Some(3), "{}", stderr_of(&second));
    let doc2: Value = serde_json::from_str(&stdout_of(&second)).unwrap();
    assert_eq!(doc2["status"], "pending");
    assert_eq!(doc2["user_code"], "WDJB-MJHT");

    let doctor = rig.crawl().args(["doctor", "--json"]).output().unwrap();
    assert_eq!(doctor.status.code(), Some(3));
    assert!(stdout_of(&doctor).contains("WDJB-MJHT"));

    let third = rig
        .crawl()
        .args(["login", "--no-wait", "--json"])
        .output()
        .unwrap();
    assert_eq!(third.status.code(), Some(0), "{}", stderr_of(&third));
    let doc3: Value = serde_json::from_str(&stdout_of(&third)).unwrap();
    assert_eq!(doc3["status"], "authenticated");
    assert_eq!(doc3["email"], "you@example.com");
    assert!(!stdout_of(&third).contains(KEY));
    assert_eq!(saved(&rig).unwrap(), format!("api_key = \"{KEY}\"\n"));
    assert!(!rig.config_dir().join("pending-login.toml").exists());
}
