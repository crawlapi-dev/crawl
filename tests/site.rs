//! `crawl site` through the real binary: breadth first on one host, within its depth, page cap
//! and globs, every page read once, and a rerun that reads nothing it already has.

mod common;

use common::{Rig, account_limits, asked, lines, page_with, serve, stderr_of};
use crawlapi::journal;

async fn a_small_site(rig: &Rig) {
    account_limits(&rig.server, 600, 3).await;
    let pages: [(&str, &[&str]); 6] = [
        (
            "https://e.com/docs",
            &[
                "https://e.com/docs/a",
                "https://e.com/docs/b/",
                "https://other.com/x",
                "https://e.com/docs#top",
                "https://e.com/blog/post",
                "https://e.com/docs/a",
            ],
        ),
        (
            "https://e.com/docs/a",
            &["https://e.com/docs/a/deep", "https://e.com/docs"],
        ),
        ("https://e.com/docs/b", &["https://e.com/docs/b/deep"]),
        ("https://e.com/blog/post", &[]),
        ("https://e.com/docs/a/deep", &[]),
        ("https://e.com/docs/b/deep", &[]),
    ];
    for (url, links) in pages {
        serve(&rig.server, url, 200, page_with(url, links, 1)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_crawl_stays_on_its_host_within_its_depth_and_reads_each_page_once() {
    let rig = Rig::start().await;
    a_small_site(&rig).await;

    let output = rig
        .with_key()
        .args(["site", "https://e.com/docs/", "--max-depth", "1", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let counts = asked(&rig.server).await;
    assert_eq!(
        counts.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "https://e.com/blog/post",
            "https://e.com/docs",
            "https://e.com/docs/a",
            "https://e.com/docs/b"
        ]
    );
    assert!(counts.values().all(|count| *count == 1));
    assert_eq!(lines(&output).last().unwrap()["summary"]["ok"], 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn globs_and_the_page_cap_narrow_the_crawl() {
    let rig = Rig::start().await;
    a_small_site(&rig).await;

    let narrowed = rig
        .with_key()
        .args([
            "site",
            "e.com/docs",
            "--include",
            "/docs/**",
            "--exclude",
            "/docs/b/**",
            "--json",
        ])
        .output()
        .unwrap();
    let narrowed_asked = asked(&rig.server).await;
    rig.server.reset().await;
    a_small_site(&rig).await;
    let capped = rig
        .with_key()
        .args(["site", "e.com/docs", "--max-pages", "2", "--json"])
        .output()
        .unwrap();

    assert_eq!(narrowed.status.code(), Some(0), "{}", stderr_of(&narrowed));
    assert_eq!(
        narrowed_asked
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [
            "https://e.com/docs",
            "https://e.com/docs/a",
            "https://e.com/docs/a/deep"
        ]
    );
    assert_eq!(capped.status.code(), Some(0));
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rerun_into_the_folder_reads_nothing_it_already_has() {
    let rig = Rig::start().await;
    a_small_site(&rig).await;
    let crawl = || {
        rig.with_key()
            .args(["site", "e.com/docs", "-o", "out", "--max-pages", "4", "-q"])
            .output()
            .unwrap()
    };

    let first = crawl();
    let after_first = asked(&rig.server).await;
    let second = crawl();

    assert_eq!(first.status.code(), Some(0), "{}", stderr_of(&first));
    assert_eq!(second.status.code(), Some(0), "{}", stderr_of(&second));
    assert_eq!(after_first.values().sum::<usize>(), 4);
    assert_eq!(asked(&rig.server).await, after_first);
    let out = rig.work.path().join("out");
    assert!(out.join("e.com/docs.md").is_file());
    assert!(out.join("e.com/docs/a.md").is_file());
    assert_eq!(
        std::fs::read_to_string(out.join(journal::FILE_NAME))
            .unwrap()
            .lines()
            .count(),
        4
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_that_is_no_web_address_is_a_usage_error() {
    let rig = Rig::start().await;

    let output = rig
        .with_key()
        .args(["site", "mailto:a@e.com", "--json"])
        .output()
        .unwrap();
    let word = rig.with_key().args(["site", "not-a-url"]).output().unwrap();

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(word.status.code(), Some(2));
    let told = stderr_of(&word);
    assert!(
        told.contains("`not-a-url` is not an http(s) address"),
        "{told}"
    );
    assert!(!told.contains("-o <folder>"), "{told}");
    assert!(rig.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_with_a_scheme_in_its_query_gets_https() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 1).await;
    let start = "https://e.com/go?u=https://x.com";
    serve(&rig.server, start, 200, page_with(start, &[], 1)).await;

    let output = rig
        .with_key()
        .args(["site", "e.com/go?u=https://x.com", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert_eq!(asked(&rig.server).await[start], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_crawl_on_its_own_port_never_reads_another_port_on_the_host() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    let start = "http://127.0.0.1:19000/";
    let links = [
        "http://127.0.0.1:19000/a",
        "http://127.0.0.1:19002/x",
        "http://127.0.0.1/y",
        "https://127.0.0.1:19000/z",
    ];
    serve(&rig.server, start, 200, page_with(start, &links, 1)).await;
    serve(&rig.server, links[0], 200, page_with(links[0], &[], 1)).await;

    let output = rig
        .with_key()
        .args(["site", start, "--json", "--max-depth", "1"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let urls: Vec<String> = asked(&rig.server).await.into_keys().collect();
    assert_eq!(urls, [start, links[0]]);
}
