//! What many pages leave in their folder: a page charged but not written still counts, a rerun in
//! another format keeps the old files, two paths apart only in case get two files, and a journal
//! cut mid-character resumes without reading a page twice.

mod common;

use common::{Rig, account_limits, asked, failure, lines, page_with, serve, stderr_of};
use crawlapi::journal;
use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, ResponseTemplate};

#[tokio::test(flavor = "multi_thread")]
async fn a_charged_page_that_cannot_be_written_counts_toward_the_cap() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 5).await;
    let urls: Vec<String> = (0..30)
        .map(|index| format!("https://e.com/p{index}"))
        .collect();
    for url in &urls {
        serve(&rig.server, url, 200, page_with(url, &[], 1)).await;
    }
    let out = rig.work.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(out.join("e.com"), "a file where the folder would go").unwrap();

    let output = rig
        .with_key()
        .args(&urls)
        .args(["-o", "out", "--json", "--max-credits", "9"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(4), "{}", stderr_of(&output));
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 9);
    let results = lines(&output);
    let unwritten: Vec<&Value> = results
        .iter()
        .filter(|line| line["error"]["code"] == "USAGE")
        .collect();
    assert_eq!(unwritten.len(), 9);
    assert_eq!(unwritten[0]["usage"]["credits"], 1);
    assert_eq!(results.last().unwrap()["summary"]["credits"], 9);
    let journal = std::fs::read_to_string(out.join(journal::FILE_NAME)).unwrap();
    let record: Value = serde_json::from_str(journal.lines().next().unwrap()).unwrap();
    assert_eq!(
        (record["status"].as_str(), record["credits"].as_u64()),
        (Some("failed"), Some(1))
    );
    assert!(record["message"].as_str().is_some(), "{record}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_in_json_keeps_the_markdown_files_beside_the_new_ones() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    let url = "https://e.com/a";
    serve(&rig.server, url, 200, {
        let mut page = page_with(url, &[], 1);
        page["data"]["json"] =
            json!({"structured": null, "tables": [], "jsonld": [], "embedded": []});
        page
    })
    .await;
    std::fs::write(rig.work.path().join("urls.txt"), "e.com/a\ne.com/b\n").unwrap();
    serve(
        &rig.server,
        "https://e.com/b",
        200,
        page_with("https://e.com/b", &[], 1),
    )
    .await;
    let run = |format: &str| {
        rig.with_key()
            .args(["-i", "urls.txt", "-o", "out", "-q", "-f", format])
            .output()
            .unwrap()
    };

    let markdown = run("markdown");
    let json = run("json");

    assert_eq!(markdown.status.code(), Some(0), "{}", stderr_of(&markdown));
    assert_eq!(json.status.code(), Some(0), "{}", stderr_of(&json));
    let out = rig.work.path().join("out/e.com");
    assert_eq!(
        std::fs::read_to_string(out.join("a.md")).unwrap(),
        "# https://e.com/a\n"
    );
    let data: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("a.json")).unwrap()).unwrap();
    assert!(data["tables"].is_array());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_paths_apart_only_in_case_get_two_files() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 1).await;
    for url in ["https://e.com/Foo", "https://e.com/foo"] {
        serve(&rig.server, url, 200, page_with(url, &[], 1)).await;
    }

    let output = rig
        .with_key()
        .args(["https://e.com/Foo", "https://e.com/foo", "-o", "out", "-q"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let mut texts: Vec<String> = std::fs::read_dir(rig.work.path().join("out/e.com"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    texts.sort();
    assert_eq!(texts, ["# https://e.com/Foo\n", "# https://e.com/foo\n"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_file_counts_once_and_only_when_written() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 1).await;
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .and(body_partial_json(json!({"url": "https://e.com/foo"})))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "0")
                .set_body_json(failure("RATE_LIMITED", true, "m")),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;
    for url in ["https://e.com/Foo", "https://e.com/foo"] {
        serve(&rig.server, url, 200, page_with(url, &[], 1)).await;
    }
    serve(
        &rig.server,
        "https://e.com/FOO",
        404,
        failure("NOT_FOUND", false, "Gone."),
    )
    .await;

    let output = rig
        .with_key()
        .args([
            "https://e.com/Foo",
            "https://e.com/foo",
            "https://e.com/FOO",
        ])
        .args(["-o", "out", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(8), "{}", stderr_of(&output));
    let summary = lines(&output).last().unwrap()["summary"].clone();
    assert_eq!(
        (summary["ok"].as_u64(), summary["renamed"].as_u64()),
        (Some(2), Some(1))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_journal_cut_mid_character_resumes_and_the_next_rerun_reads_nothing_again() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    for url in ["https://e.com/p0", "https://e.com/p1"] {
        serve(&rig.server, url, 200, page_with(url, &[], 1)).await;
    }
    let out = rig.work.path().join("out");
    std::fs::create_dir_all(out.join("e.com")).unwrap();
    std::fs::write(out.join("e.com/p0.md"), "kept").unwrap();
    let done = json!({"v": 1, "url": "https://e.com/p0", "format": "markdown", "status": "ok", "file": "e.com/p0.md", "credits": 1, "ms": 5, "at": "2026-11-21T00:00:00Z"});
    let mut bytes = format!("{done}\n{{\"v\":1,\"url\":\"https://e.com/caf\u{e9}").into_bytes();
    bytes.pop();
    std::fs::write(out.join(journal::FILE_NAME), bytes).unwrap();
    let run = || {
        rig.with_key()
            .args(["e.com/p0", "e.com/p1", "-o", "out", "--json"])
            .output()
            .unwrap()
    };

    let first = run();
    let second = run();

    assert_eq!(first.status.code(), Some(0), "{}", stderr_of(&first));
    assert_eq!(second.status.code(), Some(0), "{}", stderr_of(&second));
    let counts = asked(&rig.server).await;
    assert_eq!(
        (counts.get("https://e.com/p0"), counts["https://e.com/p1"]),
        (None, 1)
    );
    assert_eq!(lines(&second).last().unwrap()["summary"]["skipped"], 2);
    let journal = std::fs::read(out.join(journal::FILE_NAME)).unwrap();
    let records = journal
        .split(|byte| *byte == b'\n')
        .filter(|line| serde_json::from_slice::<Value>(line).is_ok())
        .count();
    assert_eq!(records, 2);
}
