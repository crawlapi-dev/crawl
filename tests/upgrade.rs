use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crawlapi::api::Backoff;
use crawlapi::args::{Global, parse_from};
use crawlapi::codes::Exit;
use crawlapi::session::Session;
use crawlapi::upgrade::{self, ReleaseSource};

fn session(json: bool) -> Session {
    Session {
        global: Global {
            json,
            quiet: true,
            no_color: true,
        },
        agent: None,
        cwd: std::env::current_dir().unwrap(),
        backoff: Backoff::PRODUCTION,
    }
}

#[cfg(unix)]
fn build_test_archive(dir: &Path, version: &str) -> (String, Vec<u8>, String) {
    use std::os::unix::fs::PermissionsExt;
    let target = upgrade::current_target().expect("supported test target");
    let archive_name = format!("crawl-{target}.tar.gz");
    let staging = dir.join("stage");
    fs::create_dir_all(&staging).unwrap();
    let bin = staging.join("crawl");
    // Pad the script past 4 KiB so Range-resume splits cleanly across TCP chunks.
    let pad = "#".repeat(8192);
    fs::write(
        &bin,
        format!("#!/bin/sh\necho 'crawl {version}'\n# {pad}\n"),
    )
    .unwrap();
    let mut perms = fs::metadata(&bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&bin, perms).unwrap();

    let archive_path = dir.join(&archive_name);
    let ok = Command::new("tar")
        .arg("-czf")
        .arg(&archive_path)
        .arg("-C")
        .arg(&staging)
        .arg("crawl")
        .status()
        .unwrap()
        .success();
    assert!(ok, "tar archive built");
    let bytes = fs::read(&archive_path).unwrap();
    let sha = upgrade::hex_lower(&Sha256::digest(&bytes));
    (archive_name, bytes, sha)
}

#[cfg(unix)]
async fn serve_release(
    tag: String,
    archive_name: String,
    archive_bytes: Vec<u8>,
    sums_body: String,
    drop_first_download: bool,
) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let downloads = Arc::new(AtomicUsize::new(0));
    let dl_counter = Arc::clone(&downloads);
    let base_clone = base.clone();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let tag = tag.clone();
            let archive_name = archive_name.clone();
            let archive_bytes = archive_bytes.clone();
            let sums_body = sums_body.clone();
            let dl_counter = Arc::clone(&dl_counter);
            let base_clone = base_clone.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let _method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let range_start = req.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.eq_ignore_ascii_case("range") {
                        v.trim()
                            .strip_prefix("bytes=")?
                            .strip_suffix('-')?
                            .parse::<usize>()
                            .ok()
                    } else {
                        None
                    }
                });

                if path == "/releases/latest" {
                    let resp = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {base_clone}/releases/tag/{tag}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    return;
                }
                if path == format!("/releases/download/{tag}/SHA256SUMS") {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        sums_body.len(),
                        sums_body
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    return;
                }
                if path == format!("/releases/download/{tag}/{archive_name}") {
                    let hit = dl_counter.fetch_add(1, Ordering::SeqCst);
                    if drop_first_download && hit == 0 {
                        let cut = archive_bytes.len() / 2;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            archive_bytes.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&archive_bytes[..cut]).await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    if let Some(start) = range_start {
                        if start >= archive_bytes.len() {
                            let _ = stream
                                .write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        let slice = &archive_bytes[start..];
                        let head = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            start,
                            archive_bytes.len() - 1,
                            archive_bytes.len(),
                            slice.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(slice).await;
                        return;
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        archive_bytes.len()
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&archive_bytes).await;
                    return;
                }
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            });
        }
    });

    (base, downloads)
}

#[test]
fn update_alias_and_flags_parse() {
    let up = parse_from(["crawl", "upgrade", "--check"]).unwrap();
    assert!(matches!(
        up.command,
        Some(crawlapi::args::Command::Upgrade {
            check: true,
            force: false
        })
    ));
    let alias = parse_from(["crawl", "update", "--force"]).unwrap();
    assert!(matches!(
        alias.command,
        Some(crawlapi::args::Command::Upgrade {
            check: false,
            force: true
        })
    ));
    assert!(parse_from(["crawl", "upgrade", "--check", "--force"]).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn standalone_upgrade_resumes_mid_stream_drop_verifies_sha_and_preserves_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let work = tempfile::tempdir().unwrap();
    let (archive_name, archive_bytes, sha) = build_test_archive(work.path(), "99.0.0");
    let sums = format!("{sha}  {archive_name}\n");
    let (base, downloads) =
        serve_release("v99.0.0".into(), archive_name, archive_bytes, sums, true).await;

    let bin_dir = work.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let installed = bin_dir.join("crawl");
    let alias = bin_dir.join("crawlapi");
    fs::write(&installed, "#!/bin/sh\necho 'crawl 0.1.0'\n").unwrap();
    let mut perms = fs::metadata(&installed).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&installed, perms).unwrap();
    std::os::unix::fs::symlink("crawl", &alias).unwrap();

    let source = ReleaseSource {
        latest_url: format!("{base}/releases/latest"),
        download_base: format!("{base}/releases/download"),
        allow_http: true,
        stall_timeout: Duration::from_secs(5),
        retry_base: Duration::from_millis(20),
    };

    // Invoke via the `crawlapi` symlink: must update the target `crawl` binary, not replace the symlink!
    let exit = upgrade::run_with(&session(false), &source, &alias, false, false).await;
    assert_eq!(exit, Exit::Ok);
    assert!(
        downloads.load(Ordering::SeqCst) >= 2,
        "must resume after mid-stream drop"
    );
    assert!(
        fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink(),
        "crawlapi symlink preserved"
    );
    let out = Command::new(&installed).arg("--version").output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "crawl 99.0.0");
}

#[cfg(unix)]
#[tokio::test]
async fn checksum_mismatch_refuses_upgrade_and_leaves_original_binary_untouched() {
    let work = tempfile::tempdir().unwrap();
    let (archive_name, archive_bytes, _sha) = build_test_archive(work.path(), "99.0.0");
    let bad_sums = format!("{}  {archive_name}\n", "0".repeat(64));
    let (base, _) = serve_release(
        "v99.0.0".into(),
        archive_name,
        archive_bytes,
        bad_sums,
        false,
    )
    .await;

    let bin_dir = work.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let installed = bin_dir.join("crawl");
    fs::write(&installed, "ORIGINAL_BINARY").unwrap();

    let source = ReleaseSource {
        latest_url: format!("{base}/releases/latest"),
        download_base: format!("{base}/releases/download"),
        allow_http: true,
        stall_timeout: Duration::from_secs(5),
        retry_base: Duration::from_millis(10),
    };

    let exit = upgrade::run_with(&session(false), &source, &installed, false, false).await;
    assert_eq!(exit, Exit::Service);
    assert_eq!(fs::read_to_string(&installed).unwrap(), "ORIGINAL_BINARY");
}

#[cfg(unix)]
#[tokio::test]
async fn check_mode_never_modifies_binary_and_npx_cache_refuses_self_overwrite() {
    let work = tempfile::tempdir().unwrap();
    let (archive_name, archive_bytes, sha) = build_test_archive(work.path(), "99.0.0");
    let sums = format!("{sha}  {archive_name}\n");
    let (base, downloads) =
        serve_release("v99.0.0".into(), archive_name, archive_bytes, sums, false).await;

    let bin_dir = work.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let installed = bin_dir.join("crawl");
    fs::write(&installed, "ORIGINAL").unwrap();

    let source = ReleaseSource {
        latest_url: format!("{base}/releases/latest"),
        download_base: format!("{base}/releases/download"),
        allow_http: true,
        stall_timeout: Duration::from_secs(5),
        retry_base: Duration::from_millis(10),
    };

    let check_exit = upgrade::run_with(&session(true), &source, &installed, true, false).await;
    assert_eq!(check_exit, Exit::Ok);
    assert_eq!(downloads.load(Ordering::SeqCst), 0);
    assert_eq!(fs::read_to_string(&installed).unwrap(), "ORIGINAL");

    let npx_dir = work
        .path()
        .join(".npm/_npx/999/node_modules/@crawlapi/cli-darwin-arm64/bin");
    fs::create_dir_all(&npx_dir).unwrap();
    let npx_bin = npx_dir.join("crawl");
    fs::write(&npx_bin, "NPX").unwrap();
    let npx_exit = upgrade::run_with(&session(false), &source, &npx_bin, false, false).await;
    assert_eq!(npx_exit, Exit::Usage);
    assert_eq!(fs::read_to_string(&npx_bin).unwrap(), "NPX");
}
