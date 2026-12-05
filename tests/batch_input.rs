//! Where the URLs come from and how the api slows a run down: a slow stdin holds back no finished
//! page and no Ctrl-C, and a 429 without our envelope still waits and slows the run.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use common::{KEY, Rig, account_limits, asked, lines, page_with, serve, stderr_of};
use wiremock::matchers::{method, path};
use wiremock::{Mock, ResponseTemplate};

const PROMPT: Duration = Duration::from_secs(5);

fn spawn_reading_stdin(rig: &Rig) -> Child {
    std::process::Command::new(assert_cmd::cargo::cargo_bin("crawl"))
        .env_clear()
        .current_dir(rig.work.path())
        .env("CRAWLAPI_API_URL", rig.server.uri())
        .env("CRAWLAPI_CONFIG_DIR", rig.config_dir())
        .env("CRAWLAPI_API_KEY", KEY)
        .args(["-i", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Each stdout line as it is printed.
fn stdout_lines(child: &mut Child) -> mpsc::Receiver<String> {
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if sender.send(line.unwrap()).is_err() {
                return;
            }
        }
    });
    receiver
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_page_is_printed_while_stdin_is_still_open_and_ctrl_c_needs_no_eof() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    serve(
        &rig.server,
        "https://e.com/1",
        200,
        page_with("https://e.com/1", &[], 1),
    )
    .await;
    let mut child = spawn_reading_stdin(&rig);
    let printed = stdout_lines(&mut child);
    let mut stdin = child.stdin.take().unwrap();

    stdin.write_all(b"e.com/1\n").unwrap();
    stdin.flush().unwrap();
    let first = printed
        .recv_timeout(PROMPT)
        .expect("the first page is printed before EOF");
    let interrupted = Instant::now();
    std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    let status = child.wait().unwrap();

    assert!(first.contains("https://e.com/1"), "{first}");
    assert_eq!(status.code(), Some(130));
    assert!(interrupted.elapsed() < PROMPT);
    let summary = printed.recv_timeout(PROMPT).unwrap();
    assert!(summary.contains(r#""ok":1"#), "{summary}");
    drop(stdin);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_429_without_our_envelope_is_waited_out_and_the_page_read() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 4).await;
    Mock::given(method("POST"))
        .and(path("/v1/scrape"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "1")
                .insert_header("content-type", "text/html")
                .set_body_string("<html><h1>429 Too Many Requests</h1></html>"),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&rig.server)
        .await;
    let urls: Vec<String> = (0..3)
        .map(|index| format!("https://e.com/p{index}"))
        .collect();
    for url in &urls {
        serve(&rig.server, url, 200, page_with(url, &[], 1)).await;
    }
    let started = Instant::now();

    let output = rig.with_key().args(&urls).arg("--json").output().unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let summary = lines(&output).last().unwrap()["summary"].clone();
    assert_eq!(
        (summary["ok"].as_u64(), summary["failed"].as_u64()),
        (Some(3), Some(0))
    );
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 4);
    assert!(started.elapsed() >= Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread")]
async fn max_credits_exits_promptly_when_stdin_stays_open() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 600, 2).await;
    for url in ["https://e.com/1", "https://e.com/2"] {
        serve(&rig.server, url, 200, page_with(url, &[], 1)).await;
    }
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("crawl"))
        .env_clear()
        .current_dir(rig.work.path())
        .env("CRAWLAPI_API_URL", rig.server.uri())
        .env("CRAWLAPI_CONFIG_DIR", rig.config_dir())
        .env("CRAWLAPI_API_KEY", KEY)
        .args(["-i", "-", "--json", "--max-credits", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"e.com/1\ne.com/2\n").unwrap();
    stdin.flush().unwrap();

    let started = Instant::now();
    let status = child.wait().unwrap();

    assert_eq!(status.code(), Some(4));
    assert!(started.elapsed() < PROMPT, "took {:?}", started.elapsed());
    assert_eq!(asked(&rig.server).await.values().sum::<usize>(), 1);
    drop(stdin);
}
