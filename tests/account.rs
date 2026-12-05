//! The account commands against a recorded api and control: `account`, `keys`, `usage`,
//! `requests` and `billing`, as tables and as JSON.

mod common;

use common::{KEY, Rig, account, stderr_of, stdout_of};
use serde_json::{Value, json};
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, ResponseTemplate};

async fn answer(rig: &Rig, verb: &str, route: &str, status: u16, body: Value) {
    Mock::given(method(verb))
        .and(path(route))
        .and(header("authorization", format!("Bearer {KEY}").as_str()))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&rig.server)
        .await;
}

fn keys() -> Value {
    json!({"keys": [
        {"id": "11111111-1111-1111-1111-111111111111", "prefix": "ck_AbCdEfG", "name": "crawl on laptop", "description": "", "scope": "cli", "active": true, "created_at": "2026-11-01T10:00:00.000Z", "last_used_at": "2026-11-20T08:30:00.000Z"},
        {"id": "33333333-3333-3333-3333-333333333333", "prefix": "ck_Old0000", "name": "old", "description": "", "scope": "scrape", "active": false, "created_at": "2026-10-01T10:00:00.000Z", "last_used_at": null},
        {"id": "22222222-2222-2222-2222-222222222222", "prefix": "ck_AbXyZ12", "name": "ci", "description": "", "scope": "scrape", "active": true, "created_at": "2026-11-02T10:00:00.000Z", "last_used_at": null},
    ]})
}

#[tokio::test(flavor = "multi_thread")]
async fn the_account_shows_balance_limits_key_and_where_it_came_from() {
    let rig = Rig::start().await;
    let mut held = account(100, 5);
    held["data"]["credits"]["held"] = json!(25);
    answer(&rig, "GET", "/v1/account", 200, held).await;

    let human = rig.with_key().arg("account").output().unwrap();
    let machine = rig.with_key().args(["account", "--json"]).output().unwrap();
    let flags_first = rig
        .with_key()
        .args(["--json", "-q", "account", "--json", "-q"])
        .output()
        .unwrap();

    let text = stdout_of(&human);
    assert_eq!(human.status.code(), Some(0), "{}", stderr_of(&human));
    assert!(text.starts_with("you@example.com\n"), "{text}");
    assert!(text.contains("Credits  9,431 (25 held"), "{text}");
    assert!(text.contains("100 requests a minute · 5 at once"), "{text}");
    assert!(
        text.contains("ck_AbCdEfG… \"crawl on laptop\" (cli)"),
        "{text}"
    );
    assert!(text.contains("CRAWLAPI_API_KEY"), "{text}");
    let document: Value = serde_json::from_str(&stdout_of(&machine)).unwrap();
    assert_eq!(document["key_source"], "env");
    assert_eq!(document["limits"]["max_concurrency"], 5);
    assert_eq!(
        flags_first.status.code(),
        Some(0),
        "{}",
        stderr_of(&flags_first)
    );
    assert_eq!(stdout_of(&flags_first), stdout_of(&machine));
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_are_listed_in_a_table_without_colour() {
    let rig = Rig::start().await;
    answer(&rig, "GET", "/api/cli/keys", 200, keys()).await;

    let output = rig
        .with_key()
        .args(["keys", "list"])
        .env("FORCE_COLOR", "1")
        .output()
        .unwrap();

    let machine = rig
        .with_key()
        .args(["keys", "list", "--json"])
        .output()
        .unwrap();

    let text = stdout_of(&output);
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows.len(), 4);
    assert!(rows[0].starts_with("PREFIX       NAME"), "{text}");
    assert!(
        rows[1].contains("active") && rows[1].contains("2026-11-20 08:30"),
        "{text}"
    );
    assert!(
        rows[2].starts_with("ck_AbXyZ12…") && rows[2].contains("active"),
        "{text}"
    );
    assert!(rows[3].contains("revoked"), "{text}");
    assert!(!text.contains('\u{1b}'));
    let listed: Value = serde_json::from_str(&stdout_of(&machine)).unwrap();
    assert_eq!(listed["keys"][1]["active"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_key_is_printed_once_on_stdout() {
    let rig = Rig::start().await;
    let made = "ck_NewNewNewNewNewNewNewNewNewNewNewNewNewNew1";
    Mock::given(method("POST"))
        .and(path("/api/cli/keys"))
        .and(body_json(json!({"name": "ci", "description": "nightly"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "44444444-4444-4444-4444-444444444444", "key": made, "prefix": "ck_NewNewN", "name": "ci", "description": "nightly", "scope": "scrape",
        })))
        .expect(1)
        .mount(&rig.server)
        .await;

    let output = rig
        .with_key()
        .args(["keys", "create", "--name", "ci", "-d", "nightly"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(stdout_of(&output), format!("{made}\n"));
    assert!(stderr_of(&output).contains("shown only this once"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_is_revoked_by_id_or_unique_prefix_and_only_with_yes_unattended() {
    let rig = Rig::start().await;
    answer(&rig, "GET", "/api/cli/keys", 200, keys()).await;
    answer(
        &rig,
        "DELETE",
        "/api/cli/keys/22222222-2222-2222-2222-222222222222",
        200,
        json!({"revoked": true}),
    )
    .await;

    let by_prefix = rig
        .with_key()
        .args(["keys", "revoke", "ck_AbX", "--yes"])
        .output()
        .unwrap();
    let by_id = rig
        .with_key()
        .args([
            "keys",
            "revoke",
            "22222222-2222-2222-2222-222222222222",
            "--yes",
        ])
        .output()
        .unwrap();
    let ambiguous = rig
        .with_key()
        .args(["keys", "revoke", "ck_Ab", "--yes"])
        .output()
        .unwrap();
    let unconfirmed = rig
        .with_key()
        .args(["keys", "revoke", "ck_AbX"])
        .output()
        .unwrap();
    let revoked_by_id = rig
        .with_key()
        .args([
            "keys",
            "revoke",
            "33333333-3333-3333-3333-333333333333",
            "--yes",
        ])
        .output()
        .unwrap();
    let revoked_by_prefix = rig
        .with_key()
        .args(["keys", "revoke", "ck_Old", "--yes"])
        .output()
        .unwrap();

    assert_eq!(
        by_prefix.status.code(),
        Some(0),
        "{}",
        stderr_of(&by_prefix)
    );
    assert!(stderr_of(&by_prefix).contains("Revoked ck_AbXyZ12… \"ci\" (scrape)"));
    assert_eq!(by_id.status.code(), Some(0));
    assert_eq!(ambiguous.status.code(), Some(2));
    assert!(stderr_of(&ambiguous).contains("matches 2 keys"));
    assert_eq!(unconfirmed.status.code(), Some(2));
    assert!(stderr_of(&unconfirmed).contains("needs --yes"));
    for refused in [&revoked_by_id, &revoked_by_prefix] {
        assert_eq!(refused.status.code(), Some(5));
        assert!(
            stderr_of(refused).contains("Key ck_Old0000… \"old\" (scrape) is already revoked."),
            "{}",
            stderr_of(refused)
        );
    }
    assert!(!stderr_of(&by_prefix).contains("this machine's key"));
    let deletes = rig
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.method.as_str() == "DELETE")
        .count();
    assert_eq!(deletes, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn revoking_the_key_this_machine_uses_says_so() {
    let rig = Rig::start().await;
    answer(&rig, "GET", "/api/cli/keys", 200, keys()).await;
    answer(
        &rig,
        "DELETE",
        "/api/cli/keys/11111111-1111-1111-1111-111111111111",
        200,
        json!({"revoked": true}),
    )
    .await;

    let output = rig
        .with_key()
        .args(["keys", "revoke", "ck_AbC", "--yes"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(
        stderr_of(&output)
            .contains("That was this machine's key; run `crawl login` to sign in with a new one.")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_scrape_key_is_told_to_sign_in_for_key_commands() {
    let rig = Rig::start().await;
    answer(
        &rig,
        "GET",
        "/api/cli/keys",
        403,
        json!({"error": "forbidden", "request_id": "r"}),
    )
    .await;

    let output = rig.with_key().args(["keys", "list"]).output().unwrap();

    assert_eq!(output.status.code(), Some(3));
    assert!(stderr_of(&output).contains(
        "This command requires a CLI-scoped key. Run `crawl login` to authorize this machine."
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn usage_and_requests_ask_for_the_range_and_add_up() {
    let rig = Rig::start().await;
    Mock::given(method("GET"))
        .and(path("/api/cli/usage/daily"))
        .and(query_param("from", "2026-01-01"))
        .and(query_param("to", "2026-01-02"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"days": [
            {"day": "2026-01-01", "requests": 10, "successes": 9, "failures": 1, "credits": 9},
            {"day": "2026-01-02", "requests": 1500, "successes": 1500, "failures": 0, "credits": 1520},
        ]})))
        .mount(&rig.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/cli/usage/domains"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"domains": [
            {"domain": "news.example.org", "requests": 3, "successes": 3, "failures": 0, "credits": 3},
            {"domain": "", "requests": 2, "successes": 0, "failures": 2, "credits": 0},
        ]})))
        .mount(&rig.server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/cli/usage/requests"))
        .and(query_param("limit", "5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"requests": [
            {"request_id": "req_1", "created_at": "2026-01-02T09:15:00.000Z", "domain": "e.com", "code": "OK", "credits": 1, "ms": 1234},
            {"request_id": "req_2", "created_at": "2026-01-02T09:16:00.000Z", "domain": "", "code": "INVALID_REQUEST", "credits": 0, "ms": 3},
        ]})))
        .mount(&rig.server)
        .await;

    let daily = rig
        .with_key()
        .args(["usage", "--from", "2026-01-01", "--to", "2026-01-02"])
        .output()
        .unwrap();
    let domains = rig
        .with_key()
        .args(["usage", "--by-domain", "--days", "30"])
        .output()
        .unwrap();
    let requests = rig
        .with_key()
        .args(["requests", "--limit", "5"])
        .output()
        .unwrap();

    let text = stdout_of(&daily);
    assert!(text.contains("TOTAL"), "{}{}", text, stderr_of(&daily));
    assert_eq!(
        text.lines().last(),
        Some("TOTAL          1,510  1,509       1    1,529"),
        "{text}"
    );
    assert!(stdout_of(&domains).contains("news.example.org"));
    assert!(
        stdout_of(&domains).contains("\n(invalid)                2   0       2        0\n"),
        "{}",
        stdout_of(&domains)
    );
    assert!(stdout_of(&requests).contains("2026-01-02 09:15  e.com"));
    assert!(stdout_of(&requests).contains("1,234"));
    assert!(stdout_of(&requests).contains("2026-01-02 09:16  (invalid)  INVALID_REQUEST"));
}

#[tokio::test(flavor = "multi_thread")]
async fn billing_shows_packs_purchases_and_the_top_up_and_buys_through_stripe() {
    let rig = Rig::start().await;
    answer(&rig, "GET", "/api/cli/billing/packs", 200, json!({"packs": [
        {"id": "starter", "name": "Starter", "price_cents": 1000, "currency": "usd", "credits": 10000, "rate_limit_per_min": 100, "max_concurrency": 5, "featured": false},
        {"id": "builder", "name": "Builder", "price_cents": 4900, "currency": "usd", "credits": 70000, "rate_limit_per_min": 300, "max_concurrency": 15, "featured": true},
    ]})).await;
    answer(&rig, "GET", "/api/cli/billing/purchases", 200, json!({"purchases": [
        {"id": "55555555-5555-5555-5555-555555555555", "pack_id": "starter", "status": "partially_refunded", "price_cents": 1000, "currency": "usd", "credits": 10000, "refunded_credits": 500, "disputed_credits": 0, "created_at": "2026-11-01T10:00:00.000Z", "paid_at": "2026-11-01T10:01:00.000Z"},
    ]})).await;
    answer(&rig, "GET", "/api/cli/billing/auto-top-up", 200, json!({
        "enabled": false, "pack_id": null, "threshold_credits": null, "monthly_cap_cents": null, "stopped": null, "card": null, "purchased": false, "spent_cents": 0,
    })).await;
    let checkout = "https://checkout.stripe.com/c/pay/cs_test_cli";
    Mock::given(method("POST"))
        .and(path("/api/cli/billing/checkout"))
        .and(body_json(json!({"pack_id": "builder"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"url": checkout})))
        .expect(1)
        .mount(&rig.server)
        .await;

    let packs = rig.with_key().args(["billing", "packs"]).output().unwrap();
    let purchases = rig
        .with_key()
        .args(["billing", "purchases"])
        .output()
        .unwrap();
    let top_up = rig
        .with_key()
        .args(["billing", "auto-top-up"])
        .output()
        .unwrap();
    let buy = rig
        .with_key()
        .args(["billing", "buy", "builder", "--no-browser"])
        .output()
        .unwrap();

    let table = stdout_of(&packs);
    assert!(
        table.contains("builder ★") && table.contains("$49.00") && table.contains("70,000"),
        "{table}"
    );
    assert!(stdout_of(&purchases).contains("partially refunded"));
    assert!(stdout_of(&top_up).starts_with("Auto top-up  off\n"));
    assert!(stdout_of(&top_up).contains("Card         none saved"));
    assert_eq!(buy.status.code(), Some(0), "{}", stderr_of(&buy));
    assert_eq!(stdout_of(&buy), format!("{checkout}\n"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_free_command_never_speaks_of_cost_and_a_refused_key_names_its_source() {
    let rig = Rig::start().await;
    Mock::given(method("GET"))
        .and(path("/api/cli/keys"))
        .respond_with(ResponseTemplate::new(504).set_body_string("<html>Gateway Timeout</html>"))
        .mount(&rig.server)
        .await;
    answer(
        &rig,
        "GET",
        "/v1/account",
        401,
        json!({"success": false, "request_id": "req_a", "error": {"code": "UNAUTHORIZED", "message": "The API key is unknown or revoked.", "retryable": false, "doc_url": "https://docs.crawlapi.dev/errors#unauthorized"}}),
    )
    .await;

    let timed_out = rig.with_key().args(["keys", "list"]).output().unwrap();
    let refused = rig.with_key().arg("account").output().unwrap();
    let machine = rig
        .with_key()
        .args(["keys", "list", "--json"])
        .output()
        .unwrap();

    assert_eq!(timed_out.status.code(), Some(7));
    assert_eq!(refused.status.code(), Some(3));
    for output in [&timed_out, &refused] {
        let told = stderr_of(output);
        assert!(
            !told.contains("Cost") && !told.contains("charged"),
            "{told}"
        );
    }
    assert!(stderr_of(&refused).contains("(key from CRAWLAPI_API_KEY)"));
    let document: Value = serde_json::from_slice(&machine.stdout).unwrap();
    assert!(document.get("cost").is_none(), "{document}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_free_command_with_nothing_listening_fails_at_once() {
    let rig = Rig::start().await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let gone = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let started = std::time::Instant::now();

    let output = rig
        .with_key()
        .env("CRAWLAPI_API_URL", &gone)
        .arg("account")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(7), "{}", stderr_of(&output));
    assert!(
        stderr_of(&output).contains("Could not connect"),
        "{}",
        stderr_of(&output)
    );
    assert!(
        !stderr_of(&output).contains("Cost"),
        "{}",
        stderr_of(&output)
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_range_or_a_key_name_control_would_refuse_is_refused_before_asking() {
    let rig = Rig::start().await;

    let range = rig
        .with_key()
        .args(["usage", "--from", "2024-01-01", "--to", "2025-01-01"])
        .output()
        .unwrap();
    let blank = rig
        .with_key()
        .args(["keys", "create", "--name", "  "])
        .output()
        .unwrap();
    let long = rig
        .with_key()
        .args(["keys", "create", "--name", &"x".repeat(65)])
        .output()
        .unwrap();

    for output in [&range, &blank, &long] {
        assert_eq!(output.status.code(), Some(2), "{}", stderr_of(output));
    }
    assert!(
        stderr_of(&range).contains("367 days"),
        "{}",
        stderr_of(&range)
    );
    assert!(
        stderr_of(&blank).contains("--name"),
        "{}",
        stderr_of(&blank)
    );
    assert!(rig.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_account_is_told_to_write_to_support_on_the_api_and_control_alike() {
    let rig = Rig::start().await;
    answer(
        &rig,
        "GET",
        "/v1/account",
        403,
        json!({"success": false, "request_id": "req_s", "error": {"code": "ACCOUNT_SUSPENDED", "message": "This account is suspended.", "retryable": false, "doc_url": "https://docs.crawlapi.dev/errors#ACCOUNT_SUSPENDED"}}),
    )
    .await;
    answer(
        &rig,
        "GET",
        "/api/cli/keys",
        403,
        json!({"error": "account_suspended", "request_id": "r"}),
    )
    .await;

    let api = rig.with_key().arg("account").output().unwrap();
    let control = rig.with_key().args(["keys", "list"]).output().unwrap();

    for output in [&api, &control] {
        assert_eq!(output.status.code(), Some(3));
        let told = stderr_of(output);
        assert!(told.contains("ACCOUNT_SUSPENDED"), "{told}");
        assert!(told.contains("This account is suspended."), "{told}");
        assert!(
            told.contains("Contact support@crawlapi.dev to resolve the account suspension."),
            "{told}"
        );
        assert!(!told.contains("crawl login"), "{told}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn buying_a_pack_that_is_not_on_sale_points_to_the_packs() {
    let rig = Rig::start().await;
    answer(
        &rig,
        "POST",
        "/api/cli/billing/checkout",
        400,
        json!({"error": "unknown_pack", "request_id": "r"}),
    )
    .await;

    let output = rig
        .with_key()
        .args(["billing", "buy", "platinum", "--no-browser"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let told = stderr_of(&output);
    assert!(
        told.contains("Unknown pack; run `crawl billing packs` to see available packs."),
        "{told}"
    );
}
