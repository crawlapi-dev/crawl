//! `crawl upgrade` (alias `update`): detect how `crawl` was installed and upgrade through that
//! exact channel — delegating to Homebrew/npm/pnpm/bun/yarn/Cargo when package-managed, or doing
//! a resumable, stall-guarded, SHA-256-verified atomic in-place swap for standalone binaries.
//!
//! Over 400 lines with reason: install-method detection, release resolution, resumable archive
//! download, checksum verification, atomic swap, and tests form one cohesive upgrade unit.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use reqwest::header::{LOCATION, RANGE};
use reqwest::{Client, StatusCode};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::VERSION;
use crate::codes::{self, Exit};
use crate::output;
use crate::problem::Problem;
use crate::session::Session;

pub const RELEASE_REPO: &str = "crawlapi-dev/crawl";
const LATEST_RELEASE_URL: &str = "https://github.com/crawlapi-dev/crawl/releases/latest";
const DOWNLOAD_BASE_URL: &str = "https://github.com/crawlapi-dev/crawl/releases/download";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const DOCTOR_CHECK_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_DOWNLOAD_ATTEMPTS: u32 = 6;
const MAX_SUMS_BYTES: usize = 64 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const PROGRESS_RESET_BYTES: u64 = 64 * 1024;

static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallMethod {
    Standalone,
    Homebrew,
    Npm,
    Pnpm,
    Bun,
    Yarn,
    Npx,
    Cargo,
    System,
}

impl InstallMethod {
    pub fn label(self) -> &'static str {
        match self {
            InstallMethod::Standalone => "standalone",
            InstallMethod::Homebrew => "homebrew",
            InstallMethod::Npm => "npm",
            InstallMethod::Pnpm => "pnpm",
            InstallMethod::Bun => "bun",
            InstallMethod::Yarn => "yarn",
            InstallMethod::Npx => "npx",
            InstallMethod::Cargo => "cargo",
            InstallMethod::System => "system",
        }
    }

    pub fn command_hint(self) -> Option<&'static str> {
        match self {
            InstallMethod::Standalone => Some("crawl upgrade"),
            InstallMethod::Homebrew => Some("brew upgrade crawlapi-dev/tap/crawlapi"),
            InstallMethod::Npm => Some("npm install -g crawlapi@latest"),
            InstallMethod::Pnpm => Some("pnpm add -g crawlapi@latest"),
            InstallMethod::Bun => Some("bun add -g crawlapi@latest"),
            InstallMethod::Yarn => Some("yarn global add crawlapi@latest"),
            InstallMethod::Npx => Some("npx crawlapi@latest"),
            InstallMethod::Cargo => Some("cargo install crawlapi --locked"),
            InstallMethod::System => None,
        }
    }

    fn delegate_argv(self, has_binstall: bool) -> Option<(&'static str, &'static [&'static str])> {
        match self {
            InstallMethod::Homebrew => Some(("brew", &["upgrade", "crawlapi-dev/tap/crawlapi"])),
            InstallMethod::Npm => {
                let bin = if cfg!(windows) { "npm.cmd" } else { "npm" };
                Some((bin, &["install", "-g", "crawlapi@latest"]))
            }
            InstallMethod::Pnpm => {
                let bin = if cfg!(windows) { "pnpm.cmd" } else { "pnpm" };
                Some((bin, &["add", "-g", "crawlapi@latest"]))
            }
            InstallMethod::Bun => Some(("bun", &["add", "-g", "crawlapi@latest"])),
            InstallMethod::Yarn => {
                let bin = if cfg!(windows) { "yarn.cmd" } else { "yarn" };
                Some((bin, &["global", "add", "crawlapi@latest"]))
            }
            InstallMethod::Cargo if has_binstall => {
                Some(("cargo", &["binstall", "-y", "crawlapi"]))
            }
            InstallMethod::Cargo => Some(("cargo", &["install", "crawlapi", "--locked"])),
            InstallMethod::Standalone | InstallMethod::Npx | InstallMethod::System => None,
        }
    }
}

/// Detect how `exe` was installed strictly from its own path (and resolved symlink target), never
/// from ambient environment variables alone (e.g. a Mac with Homebrew installed can still run a
/// standalone `~/.local/bin/crawl`).
pub fn detect_install(exe: &Path) -> InstallMethod {
    let real = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    detect_install_paths(exe, &real)
}

pub fn detect_install_paths(raw: &Path, real: &Path) -> InstallMethod {
    let norm = |p: &Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
    let raw_s = norm(raw);
    let real_s = norm(real);
    let both = |pred: fn(&str) -> bool| pred(&real_s) || pred(&raw_s);

    if both(|s| {
        s.contains("/cellar/crawlapi/")
            || s.contains("/caskroom/crawlapi/")
            || s.contains("/homebrew/cellar/")
            || s.contains("/homebrew/opt/crawlapi")
            || s.contains("/linuxbrew/cellar/")
            || s.contains("/linuxbrew/opt/crawlapi")
    }) {
        return InstallMethod::Homebrew;
    }
    if both(|s| {
        s.contains("/_npx/")
            || s.contains("/pnpm/dlx/")
            || s.contains("/bunx-")
            || s.contains("/npm-cache/_npx")
    }) {
        return InstallMethod::Npx;
    }
    if both(|s| s.contains("node_modules")) {
        if both(|s| s.contains("/.pnpm/") || s.contains("/pnpm/")) {
            return InstallMethod::Pnpm;
        }
        if both(|s| s.contains("/.bun/")) {
            return InstallMethod::Bun;
        }
        if both(|s| s.contains("/.yarn/") || s.contains("/yarn/")) {
            return InstallMethod::Yarn;
        }
        return InstallMethod::Npm;
    }
    if both(|s| s.contains("/.cargo/bin/"))
        || std::env::var_os("CARGO_HOME").is_some_and(|home| {
            let cargo_bin = norm(&PathBuf::from(home).join("bin"));
            real_s.starts_with(&format!("{cargo_bin}/"))
                || raw_s.starts_with(&format!("{cargo_bin}/"))
        })
    {
        return InstallMethod::Cargo;
    }
    if both(|s| {
        s.starts_with("/nix/store/")
            || s.starts_with("/snap/")
            || s.starts_with("/usr/bin/")
            || s.starts_with("/usr/sbin/")
            || s.starts_with("/bin/")
            || s.starts_with("/sbin/")
    }) {
        return InstallMethod::System;
    }
    InstallMethod::Standalone
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let base = clean.split(['-', '+']).next()?;
    let mut parts = base.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

pub fn current_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Some("aarch64-pc-windows-msvc"),
        _ => None,
    }
}

fn archive_name(target: &str) -> String {
    let ext = if target.contains("windows") {
        "zip"
    } else {
        "tar.gz"
    };
    format!("crawl-{target}.{ext}")
}

#[derive(Debug, Clone)]
pub struct ReleaseSource {
    pub latest_url: String,
    pub download_base: String,
    pub allow_http: bool,
    pub stall_timeout: Duration,
    pub retry_base: Duration,
}

impl ReleaseSource {
    pub fn production() -> Self {
        Self {
            latest_url: LATEST_RELEASE_URL.to_owned(),
            download_base: DOWNLOAD_BASE_URL.to_owned(),
            allow_http: false,
            stall_timeout: STALL_TIMEOUT,
            retry_base: Duration::from_secs(2),
        }
    }
}

fn build_http(allow_http: bool, follow_redirects: bool) -> Result<Client, Problem> {
    let mut builder = Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .user_agent(format!("crawlapi-cli/{VERSION}"))
        .https_only(!allow_http);
    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    builder
        .build()
        .map_err(|error| Problem::local(codes::NETWORK_ERROR, format!("http client: {error}")))
}

fn tag_from_location(location: &str) -> Option<String> {
    let (_, tail) = location.rsplit_once("/releases/tag/")?;
    let tag = tail.split(['?', '#']).next()?.trim();
    if tag.is_empty() || parse_semver(tag).is_none() {
        return None;
    }
    Some(tag.to_owned())
}

/// Resolve the latest release tag (`vX.Y.Z`) from GitHub's `/releases/latest` redirect (no API rate
/// limits). Returns the clean semver string without leading `v`.
pub async fn resolve_latest_version(
    source: &ReleaseSource,
    timeout: Duration,
) -> Result<String, Problem> {
    let client = build_http(source.allow_http, false)?;
    let mut last_err = String::new();
    for attempt in 1..=3u32 {
        let req = client.head(&source.latest_url).timeout(timeout).send();
        let outcome = tokio::select! {
            res = req => res,
            _ = tokio::signal::ctrl_c() => return Err(Problem::interrupted(false)),
        };
        match outcome {
            Ok(resp) if resp.status().is_redirection() => {
                if let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
                    && let Some(tag) = tag_from_location(loc)
                {
                    return Ok(tag.strip_prefix('v').unwrap_or(&tag).to_owned());
                }
                return Err(Problem::local(
                    codes::NETWORK_ERROR,
                    "Could not read the latest release tag from the redirect.",
                ));
            }
            Ok(resp) => {
                last_err = format!("release check returned HTTP {}", resp.status().as_u16());
            }
            Err(error) => {
                last_err = format!("could not check latest release: {error}");
            }
        }
        if attempt < 3 {
            tokio::time::sleep(Duration::from_millis(400 * u64::from(attempt))).await;
        }
    }
    Err(Problem::local(codes::NETWORK_ERROR, last_err))
}

/// Fast best-effort version lookup for `crawl doctor`; returns `None` if offline or slow.
pub async fn latest_version_quick() -> Option<String> {
    let source = ReleaseSource::production();
    let client = build_http(false, false).ok()?;
    let resp = tokio::time::timeout(
        DOCTOR_CHECK_TIMEOUT,
        client
            .head(&source.latest_url)
            .timeout(DOCTOR_CHECK_TIMEOUT)
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    let loc = resp.headers().get(LOCATION)?.to_str().ok()?;
    let tag = tag_from_location(loc)?;
    Some(tag.strip_prefix('v').unwrap_or(&tag).to_owned())
}

pub fn parse_sha256sums(contents: &str, filename: &str) -> Option<String> {
    for line in contents.lines() {
        let mut fields = line.split_whitespace();
        let Some(hash) = fields.next() else {
            continue;
        };
        let Some(name) = fields.next() else {
            continue;
        };
        let name = name.strip_prefix('*').unwrap_or(name);
        if name == filename && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn sha256_file(path: &Path) -> Result<String, Problem> {
    let mut file = File::open(path).map_err(|e| {
        Problem::local(
            codes::CLI_ERROR,
            format!("cannot read {}: {e}", path.display()),
        )
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            Problem::local(codes::CLI_ERROR, format!("read {}: {e}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, Problem> {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|e| {
            Problem::local(
                codes::CLI_ERROR,
                format!("cannot create temp folder {}: {e}", dir.display()),
            )
        })?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn fetch_text(
    client: &Client,
    url: &str,
    stall: Duration,
    retry_base: Duration,
) -> Result<String, Problem> {
    let mut last_err = String::new();
    for attempt in 1..=MAX_DOWNLOAD_ATTEMPTS {
        let send = tokio::time::timeout(HEADER_TIMEOUT, client.get(url).send());
        let resp = tokio::select! {
            res = send => match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => { last_err = e.to_string(); retry_wait(attempt, retry_base).await?; continue; }
                Err(_) => { last_err = "timed out waiting for headers".to_owned(); retry_wait(attempt, retry_base).await?; continue; }
            },
            _ = tokio::signal::ctrl_c() => return Err(Problem::interrupted(false)),
        };
        if !resp.status().is_success() {
            last_err = format!("HTTP {} from {url}", resp.status().as_u16());
            if resp.status().is_server_error() || resp.status() == StatusCode::TOO_MANY_REQUESTS {
                retry_wait(attempt, retry_base).await?;
                continue;
            }
            return Err(Problem::local(codes::NETWORK_ERROR, last_err));
        }
        let mut resp = resp;
        let mut buf = Vec::new();
        loop {
            let chunk = tokio::select! {
                res = tokio::time::timeout(stall, resp.chunk()) => res,
                _ = tokio::signal::ctrl_c() => return Err(Problem::interrupted(false)),
            };
            match chunk {
                Ok(Ok(Some(bytes))) => {
                    if buf.len() + bytes.len() > MAX_SUMS_BYTES {
                        return Err(Problem::local(
                            codes::NETWORK_ERROR,
                            "SHA256SUMS exceeded size cap.",
                        ));
                    }
                    buf.extend_from_slice(&bytes);
                }
                Ok(Ok(None)) => {
                    return String::from_utf8(buf).map_err(|_| {
                        Problem::local(codes::NETWORK_ERROR, "SHA256SUMS was not valid UTF-8.")
                    });
                }
                Ok(Err(e)) => {
                    last_err = e.to_string();
                    break;
                }
                Err(_) => {
                    last_err = "stalled while downloading SHA256SUMS".to_owned();
                    break;
                }
            }
        }
        retry_wait(attempt, retry_base).await?;
    }
    Err(Problem::local(
        codes::NETWORK_ERROR,
        format!("Could not download {url}: {last_err}"),
    ))
}

async fn retry_wait(attempt: u32, base: Duration) -> Result<(), Problem> {
    if attempt >= MAX_DOWNLOAD_ATTEMPTS {
        return Ok(());
    }
    let wait = base.saturating_mul(attempt.min(5));
    tokio::select! {
        _ = tokio::time::sleep(wait) => Ok(()),
        _ = tokio::signal::ctrl_c() => Err(Problem::interrupted(false)),
    }
}

/// Resumable, stall-guarded archive download using HTTP `Range: bytes=<offset>-`.
/// Survives mid-stream TCP drops, 416 Range resets, and stalled sockets without hanging.
pub async fn download_resumable(
    client: &Client,
    url: &str,
    dest: &Path,
    stall: Duration,
    retry_base: Duration,
    show_progress: bool,
    quiet: bool,
) -> Result<(), Problem> {
    let part = dest.with_extension("part");
    let _ = fs::remove_file(&part);
    let mut attempt: u32 = 1;
    let last_err: String;
    let mut bar: Option<ProgressBar> = None;
    let mut last_piped_note = Instant::now();

    loop {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&part)
            .map_err(|e| {
                Problem::local(
                    codes::CLI_ERROR,
                    format!("cannot open {}: {e}", part.display()),
                )
            })?;
        let mut offset = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut req = client.get(url);
        if offset > 0 {
            req = req.header(RANGE, format!("bytes={offset}-"));
        }

        let send = tokio::time::timeout(HEADER_TIMEOUT, req.send());
        let resp = tokio::select! {
            res = send => match res {
                Ok(Ok(resp)) => resp,
                Ok(Err(e)) => {
                    if attempt >= MAX_DOWNLOAD_ATTEMPTS {
                        last_err = e.to_string();
                        break;
                    }
                    note_retry(attempt, retry_base, quiet, &bar);
                    retry_wait(attempt, retry_base).await?;
                    attempt += 1;
                    continue;
                }
                Err(_) => {
                    if attempt >= MAX_DOWNLOAD_ATTEMPTS {
                        last_err = "timed out connecting to release server".to_owned();
                        break;
                    }
                    note_retry(attempt, retry_base, quiet, &bar);
                    retry_wait(attempt, retry_base).await?;
                    attempt += 1;
                    continue;
                }
            },
            _ = tokio::signal::ctrl_c() => {
                let _ = fs::remove_file(&part);
                return Err(Problem::interrupted(false));
            }
        };

        let status = resp.status();
        let total_size = match status {
            StatusCode::PARTIAL_CONTENT => {
                file.seek(SeekFrom::End(0)).map_err(|e| {
                    Problem::local(codes::CLI_ERROR, format!("seek {}: {e}", part.display()))
                })?;
                resp.content_length().map(|rem| offset + rem)
            }
            StatusCode::OK => {
                file.set_len(0)
                    .and_then(|()| file.seek(SeekFrom::Start(0)))
                    .map_err(|e| {
                        Problem::local(codes::CLI_ERROR, format!("reset {}: {e}", part.display()))
                    })?;
                offset = 0;
                resp.content_length()
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                let _ = fs::remove_file(&part);
                if attempt >= MAX_DOWNLOAD_ATTEMPTS {
                    last_err = "server rejected Range (HTTP 416)".to_owned();
                    break;
                }
                retry_wait(attempt, retry_base).await?;
                attempt += 1;
                continue;
            }
            other => {
                if (other.is_server_error() || other == StatusCode::TOO_MANY_REQUESTS)
                    && attempt < MAX_DOWNLOAD_ATTEMPTS
                {
                    note_retry(attempt, retry_base, quiet, &bar);
                    retry_wait(attempt, retry_base).await?;
                    attempt += 1;
                    continue;
                }
                let _ = fs::remove_file(&part);
                return Err(Problem::local(
                    codes::NETWORK_ERROR,
                    format!("Could not download {url} (HTTP {}).", other.as_u16()),
                ));
            }
        };

        if let Some(total) = total_size
            && total > MAX_ARCHIVE_BYTES
        {
            let _ = fs::remove_file(&part);
            return Err(Problem::local(
                codes::NETWORK_ERROR,
                "Release archive exceeded maximum allowed size.",
            ));
        }

        if show_progress && bar.is_none() {
            let pb = ProgressBar::with_draw_target(total_size, ProgressDrawTarget::stderr());
            let tpl = if total_size.is_some() {
                "{bar:30} {bytes}/{total_bytes} ({bytes_per_sec})"
            } else {
                "{spinner} {bytes} ({bytes_per_sec})"
            };
            pb.set_style(ProgressStyle::with_template(tpl).expect("fixed template"));
            pb.set_position(offset);
            bar = Some(pb);
        } else if let Some(pb) = &bar {
            pb.set_position(offset);
        }

        let start_offset = offset;
        let mut resp = resp;
        let mut stream_err: Option<String> = None;
        loop {
            let next = tokio::select! {
                res = tokio::time::timeout(stall, resp.chunk()) => res,
                _ = tokio::signal::ctrl_c() => {
                    if let Some(pb) = &bar { pb.finish_and_clear(); }
                    let _ = fs::remove_file(&part);
                    return Err(Problem::interrupted(false));
                }
            };
            match next {
                Ok(Ok(Some(chunk))) => {
                    offset = offset.saturating_add(chunk.len() as u64);
                    if offset > MAX_ARCHIVE_BYTES {
                        if let Some(pb) = &bar {
                            pb.finish_and_clear();
                        }
                        let _ = fs::remove_file(&part);
                        return Err(Problem::local(
                            codes::NETWORK_ERROR,
                            "Release archive exceeded maximum allowed size.",
                        ));
                    }
                    file.write_all(&chunk).map_err(|e| {
                        Problem::local(codes::CLI_ERROR, format!("write {}: {e}", part.display()))
                    })?;
                    if let Some(pb) = &bar {
                        pb.set_position(offset);
                    } else if !quiet && last_piped_note.elapsed() >= Duration::from_secs(10) {
                        last_piped_note = Instant::now();
                        output::note(
                            output::DIM,
                            "·",
                            &format!("downloaded {} KiB…", offset / 1024),
                        );
                    }
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    stream_err = Some(e.to_string());
                    break;
                }
                Err(_) => {
                    stream_err = Some(format!("download stalled for {}s", stall.as_secs()));
                    break;
                }
            }
        }
        let _ = file.flush();
        drop(file);

        let complete = stream_err.is_none() && total_size.is_none_or(|t| offset >= t);
        if complete {
            if let Some(pb) = &bar {
                pb.finish_and_clear();
            }
            fs::rename(&part, dest).map_err(|e| {
                Problem::local(codes::CLI_ERROR, format!("move {}: {e}", dest.display()))
            })?;
            return Ok(());
        }

        let err_msg =
            stream_err.unwrap_or_else(|| "connection closed before download finished".into());
        if offset.saturating_sub(start_offset) >= PROGRESS_RESET_BYTES {
            attempt = 1;
        }
        if attempt >= MAX_DOWNLOAD_ATTEMPTS {
            last_err = err_msg;
            break;
        }
        note_retry(attempt, retry_base, quiet, &bar);
        retry_wait(attempt, retry_base).await?;
        attempt += 1;
    }

    if let Some(pb) = &bar {
        pb.finish_and_clear();
    }
    let _ = fs::remove_file(&part);
    Err(Problem::local(
        codes::NETWORK_ERROR,
        format!("Could not finish downloading release: {last_err}"),
    ))
}

fn note_retry(attempt: u32, base: Duration, quiet: bool, bar: &Option<ProgressBar>) {
    if quiet {
        return;
    }
    let delay = base.saturating_mul(attempt.min(5)).as_secs();
    let msg = format!(
        "Download interrupted (attempt {attempt}/{MAX_DOWNLOAD_ATTEMPTS}); resuming in {delay}s…"
    );
    match bar {
        Some(pb) => pb.suspend(|| output::note(output::WARN, "!", &msg)),
        None => output::note(output::WARN, "!", &msg),
    }
}

fn unpack_binary(archive: &Path, work_dir: &Path) -> Result<PathBuf, Problem> {
    let bin_name = if cfg!(windows) { "crawl.exe" } else { "crawl" };
    let out = work_dir.join(bin_name);
    if archive
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
    {
        let tar_ok = Command::new("tar")
            .args(["-xf"])
            .arg(archive)
            .arg("-C")
            .arg(work_dir)
            .arg(bin_name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !tar_ok || !out.is_file() {
            let status = Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Expand-Archive -LiteralPath $args[0] -DestinationPath $args[1] -Force",
                ])
                .arg(archive)
                .arg(work_dir)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map_err(|e| {
                    Problem::local(codes::CLI_ERROR, format!("cannot unpack archive: {e}"))
                })?;
            if !status.success() {
                return Err(Problem::local(
                    codes::CLI_ERROR,
                    "Could not unpack release archive.",
                ));
            }
        }
    } else {
        let status = Command::new("tar")
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(work_dir)
            .arg(bin_name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| Problem::local(codes::CLI_ERROR, format!("cannot run `tar`: {e}")))?;
        if !status.success() {
            return Err(Problem::local(
                codes::CLI_ERROR,
                "Could not unpack release archive with `tar`.",
            ));
        }
    }
    if !out.is_file() {
        return Err(Problem::local(
            codes::CLI_ERROR,
            format!("Release archive did not contain `{bin_name}`."),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&out)
            .map_err(|e| Problem::local(codes::CLI_ERROR, format!("chmod: {e}")))?
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&out, perms)
            .map_err(|e| Problem::local(codes::CLI_ERROR, format!("chmod: {e}")))?;
    }
    Ok(out)
}

fn verify_binary_runs(bin: &Path, expected_version: &str) -> Result<(), Problem> {
    let out = Command::new(bin).arg("--version").output().map_err(|e| {
        Problem::local(
            codes::CLI_ERROR,
            format!("Downloaded binary could not run: {e}"),
        )
    })?;
    if !out.status.success() {
        return Err(Problem::local(
            codes::CLI_ERROR,
            "Downloaded binary exited non-zero on `--version`.",
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if !text.contains(expected_version) {
        return Err(Problem::local(
            codes::CLI_ERROR,
            format!(
                "Downloaded binary reported `{}` instead of `crawl {expected_version}`.",
                text.trim()
            ),
        ));
    }
    Ok(())
}

/// Atomically replace `target` in its own directory (same filesystem), keeping any sibling
/// `crawlapi` alias in sync. On Windows, renames a running `.exe` aside first.
pub fn replace_binary(target: &Path, new_bin: &Path) -> Result<(), Problem> {
    let dir = target.parent().ok_or_else(|| {
        Problem::local(
            codes::CLI_ERROR,
            format!("cannot resolve folder of {}", target.display()),
        )
    })?;
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let staged = dir.join(format!(".crawl.new.{}.{id}", std::process::id()));
    let result = (|| -> Result<(), Problem> {
        let bytes = fs::read(new_bin)
            .map_err(|e| Problem::local(codes::CLI_ERROR, format!("read staged binary: {e}")))?;
        let mut out = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)
            .map_err(|e| {
                Problem::local(
                    codes::CLI_ERROR,
                    format!(
                        "Cannot write to {} ({e}). Check folder permissions.",
                        dir.display()
                    ),
                )
            })?;
        out.write_all(&bytes)
            .and_then(|()| out.sync_all())
            .map_err(|e| Problem::local(codes::CLI_ERROR, format!("write binary: {e}")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = out
                .metadata()
                .map_err(|e| Problem::local(codes::CLI_ERROR, format!("metadata: {e}")))?
                .permissions();
            perms.set_mode(0o755);
            out.set_permissions(perms)
                .map_err(|e| Problem::local(codes::CLI_ERROR, format!("chmod: {e}")))?;
        }
        drop(out);

        swap_in_place(&staged, target)?;
        sync_sibling_alias(dir, target, &bytes);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

#[cfg(unix)]
fn swap_in_place(staged: &Path, target: &Path) -> Result<(), Problem> {
    fs::rename(staged, target).map_err(|e| {
        Problem::local(
            codes::CLI_ERROR,
            format!("Cannot replace {}: {e}", target.display()),
        )
    })
}

#[cfg(windows)]
fn swap_in_place(staged: &Path, target: &Path) -> Result<(), Problem> {
    if let Some(dir) = target.parent()
        && let Some(name) = target.file_name().and_then(OsStr::to_str)
        && let Ok(entries) = fs::read_dir(dir)
    {
        let prefix = format!("{name}.old.");
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&prefix))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let backup = if target.exists() {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let b = target.with_file_name(format!(
            "{}.old.{}.{id}",
            target
                .file_name()
                .and_then(OsStr::to_str)
                .unwrap_or("crawl.exe"),
            std::process::id()
        ));
        fs::rename(target, &b).map_err(|e| {
            Problem::local(
                codes::CLI_ERROR,
                format!("Cannot move running {}: {e}", target.display()),
            )
        })?;
        Some(b)
    } else {
        None
    };
    if let Err(e) = fs::rename(staged, target) {
        if let Some(b) = backup {
            let _ = fs::rename(&b, target);
        }
        return Err(Problem::local(
            codes::CLI_ERROR,
            format!("Cannot replace {}: {e}", target.display()),
        ));
    }
    if let Some(b) = backup {
        let _ = fs::remove_file(b);
    }
    Ok(())
}

fn sync_sibling_alias(dir: &Path, target: &Path, bytes: &[u8]) {
    #[cfg(unix)]
    {
        let _ = bytes;
        let alias = dir.join("crawlapi");
        if target.file_name() == Some(OsStr::new("crawl"))
            && fs::symlink_metadata(&alias).is_ok_and(|m| m.file_type().is_symlink())
        {
            let _ = fs::remove_file(&alias);
            let _ = std::os::unix::fs::symlink("crawl", &alias);
        }
    }
    #[cfg(windows)]
    {
        let alias = dir.join("crawlapi.exe");
        if target.file_name() == Some(OsStr::new("crawl.exe")) && alias.is_file() {
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let staged = dir.join(format!(".crawlapi.new.{}.{id}", std::process::id()));
            if fs::write(&staged, bytes).is_ok() {
                if swap_in_place(&staged, &alias).is_err() {
                    let _ = fs::remove_file(&staged);
                }
            }
        }
    }
}

fn on_path(program: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    let name = if cfg!(windows) && !program.ends_with(".exe") {
        format!("{program}.exe")
    } else {
        program.to_owned()
    };
    std::env::split_paths(&paths).any(|dir| dir.join(&name).is_file())
}

fn refresh_installed_skill(exe: &Path) -> bool {
    let Some(home) = etcetera::home_dir().ok() else {
        return false;
    };
    if !home.join(".agents/skills/crawlapi-cli/SKILL.md").is_file() {
        return false;
    }
    Command::new(exe)
        .args(["skill", "install", "-q"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn shadowed_by(me: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) { "crawl.exe" } else { "crawl" };
    let first = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })?;
    let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    (real(&first) != real(me)).then_some(first)
}

pub async fn run(session: &Session, check_only: bool, force: bool) -> Exit {
    let me = match std::env::current_exe() {
        Ok(path) => path,
        Err(e) => {
            return session.fail(
                None,
                "find this binary",
                &Problem::local(codes::CLI_ERROR, format!("current_exe: {e}")),
            );
        }
    };
    run_with(
        session,
        &ReleaseSource::production(),
        &me,
        check_only,
        force,
    )
    .await
}

pub async fn run_with(
    session: &Session,
    source: &ReleaseSource,
    exe: &Path,
    check_only: bool,
    force: bool,
) -> Exit {
    let method = detect_install(exe);
    let target_exe = fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let latest = match resolve_latest_version(source, HEADER_TIMEOUT).await {
        Ok(ver) => ver,
        Err(problem) => return session.fail(None, "check for updates", &problem),
    };
    let available = is_newer(VERSION, &latest);

    if check_only || (!available && !force) {
        if session.global.json {
            output::json(&json!({
                "current": VERSION,
                "latest": latest,
                "update_available": available,
                "updated": false,
                "method": method.label(),
                "path": target_exe,
                "command": method.command_hint(),
            }));
        } else if !session.global.quiet {
            if available {
                let cmd = method
                    .command_hint()
                    .unwrap_or("your system package manager");
                output::note(
                    output::WARN,
                    "!",
                    &format!(
                        "crawl {latest} is available (installed: {VERSION} via {}). Run: `{cmd}`",
                        method.label()
                    ),
                );
            } else {
                output::note(
                    output::OK,
                    "✓",
                    &format!(
                        "Already up to date (crawl {VERSION} · {} at {})",
                        method.label(),
                        target_exe.display()
                    ),
                );
            }
        }
        return Exit::Ok;
    }

    if method == InstallMethod::Npx {
        let problem = Problem::usage(
            "Running from an ephemeral package cache (`npx`). Run `npx crawlapi@latest`, or install permanently with `npm install -g crawlapi` or `curl -fsSL https://crawlapi.dev/install.sh | sh`.",
        );
        return session.fail(None, "upgrade crawl", &problem);
    }
    if method == InstallMethod::System {
        let problem = Problem::usage(format!(
            "crawl is managed in a system store ({}); upgrade it with your system package manager.",
            target_exe.display()
        ));
        return session.fail(None, "upgrade crawl", &problem);
    }

    if method != InstallMethod::Standalone {
        return delegate_upgrade(session, method, &target_exe, &latest);
    }

    standalone_upgrade(session, source, &target_exe, &latest).await
}

fn delegate_upgrade(
    session: &Session,
    method: InstallMethod,
    target_exe: &Path,
    latest: &str,
) -> Exit {
    let has_binstall = method == InstallMethod::Cargo && on_path("cargo-binstall");
    let Some((program, args)) = method.delegate_argv(has_binstall) else {
        let problem = Problem::usage(format!(
            "Upgrade crawl using your package manager ({}).",
            method.label()
        ));
        return session.fail(None, "upgrade crawl", &problem);
    };
    let cmd_str = format!("{program} {}", args.join(" "));
    if !session.global.quiet && !session.global.json {
        output::note(
            output::DIM,
            "·",
            &format!(
                "Detected {} install ({}). Running `{cmd_str}`…",
                method.label(),
                target_exe.display()
            ),
        );
    }
    let mut cmd = Command::new(program);
    cmd.args(args);
    if session.global.json {
        cmd.stdout(Stdio::null());
    }
    let status = match cmd.status() {
        Ok(status) => status,
        Err(e) => {
            let problem = Problem::local(
                codes::CLI_ERROR,
                format!("Could not run `{cmd_str}` ({e}). Run it directly to upgrade."),
            );
            return session.fail(None, "upgrade crawl", &problem);
        }
    };
    if !status.success() {
        let problem = Problem::local(
            codes::CLI_ERROR,
            format!(
                "`{cmd_str}` exited with status {}.",
                status.code().unwrap_or(1)
            ),
        );
        return session.fail(None, "upgrade crawl", &problem);
    }
    let skill_refreshed = refresh_installed_skill(target_exe);
    if session.global.json {
        output::json(&json!({
            "current": VERSION,
            "latest": latest,
            "updated": true,
            "method": method.label(),
            "command": cmd_str,
            "skill_refreshed": skill_refreshed,
            "restart_mcp": true,
        }));
    } else if !session.global.quiet {
        output::note(
            output::OK,
            "✓",
            &format!("Upgraded crawl to {latest} via {}.", method.label()),
        );
        output::note(
            output::DIM,
            "·",
            &format!("If an AI agent is running `crawl mcp`, restart it to load crawl {latest}."),
        );
    }
    Exit::Ok
}

async fn standalone_upgrade(
    session: &Session,
    source: &ReleaseSource,
    target_exe: &Path,
    latest: &str,
) -> Exit {
    let Some(target) = current_target() else {
        let problem = Problem::usage(
            "No prebuilt binary for this platform; upgrade with `cargo install crawlapi --locked`.",
        );
        return session.fail(None, "upgrade crawl", &problem);
    };
    let archive = archive_name(target);
    let tag = format!("v{latest}");
    let base = format!("{}/{tag}", source.download_base.trim_end_matches('/'));
    let sums_url = format!("{base}/SHA256SUMS");
    let archive_url = format!("{base}/{archive}");

    let client = match build_http(source.allow_http, true) {
        Ok(client) => client,
        Err(problem) => return session.fail(None, "upgrade crawl", &problem),
    };
    let work = match TempDirGuard::new("crawl-upgrade") {
        Ok(work) => work,
        Err(problem) => return session.fail(None, "upgrade crawl", &problem),
    };

    if !session.global.quiet && !session.global.json {
        output::note(
            output::DIM,
            "·",
            &format!("Upgrading crawl {VERSION} → {latest} ({target})…"),
        );
    }

    let sums = match fetch_text(&client, &sums_url, source.stall_timeout, source.retry_base).await {
        Ok(text) => text,
        Err(problem) => return session.fail(None, "download SHA256SUMS", &problem),
    };
    let Some(expected_sha) = parse_sha256sums(&sums, &archive) else {
        let problem = Problem::local(
            codes::NETWORK_ERROR,
            format!("{archive} is missing from SHA256SUMS for {tag}."),
        );
        return session.fail(None, "verify release checksums", &problem);
    };

    let archive_path = work.path().join(&archive);
    let show_bar = !session.global.quiet
        && !session.global.json
        && session.agent.is_none()
        && output::stderr_is_tty();
    if let Err(problem) = download_resumable(
        &client,
        &archive_url,
        &archive_path,
        source.stall_timeout,
        source.retry_base,
        show_bar,
        session.global.quiet || session.global.json,
    )
    .await
    {
        return session.fail(None, "download release archive", &problem);
    }

    let actual_sha = match sha256_file(&archive_path) {
        Ok(hash) => hash,
        Err(problem) => return session.fail(None, "hash release archive", &problem),
    };
    if actual_sha != expected_sha {
        let problem = Problem::local(
            codes::NETWORK_ERROR,
            format!(
                "Checksum mismatch for {archive} (expected {expected_sha}, got {actual_sha}); nothing was changed."
            ),
        );
        return session.fail(None, "verify release checksum", &problem);
    }

    let unpacked = match unpack_binary(&archive_path, work.path()) {
        Ok(bin) => bin,
        Err(problem) => return session.fail(None, "unpack release archive", &problem),
    };
    if let Err(problem) = verify_binary_runs(&unpacked, latest) {
        return session.fail(None, "verify downloaded binary", &problem);
    }
    if let Err(problem) = replace_binary(target_exe, &unpacked) {
        return session.fail(None, "install updated binary", &problem);
    }

    let skill_refreshed = refresh_installed_skill(target_exe);
    let shadow = shadowed_by(target_exe);
    if session.global.json {
        output::json(&json!({
            "current": VERSION,
            "latest": latest,
            "updated": true,
            "method": "standalone",
            "path": target_exe,
            "sha256": actual_sha,
            "skill_refreshed": skill_refreshed,
            "shadowed_by": shadow,
            "restart_mcp": true,
        }));
    } else if !session.global.quiet {
        let extra = if skill_refreshed {
            " · refreshed agent skill"
        } else {
            ""
        };
        output::note(
            output::OK,
            "✓",
            &format!(
                "Upgraded crawl {VERSION} → {latest} at {}{extra}",
                target_exe.display()
            ),
        );
        if let Some(other) = shadow {
            output::note(
                output::WARN,
                "!",
                &format!(
                    "`crawl` on PATH resolves to {} first, not {}.",
                    other.display(),
                    target_exe.display()
                ),
            );
        }
        output::note(
            output::DIM,
            "·",
            &format!(
                "If an AI agent is running `crawl mcp`, restart it to load crawl {latest} (run `crawl doctor` to verify)."
            ),
        );
    }
    Exit::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_method_detection_distinguishes_every_channel() {
        let cases = [
            (
                "/opt/homebrew/bin/crawl",
                "/opt/homebrew/Cellar/crawlapi/0.1.2/bin/crawl",
                InstallMethod::Homebrew,
            ),
            (
                "/home/linuxbrew/.linuxbrew/bin/crawl",
                "/home/linuxbrew/.linuxbrew/Cellar/crawlapi/0.1.2/bin/crawl",
                InstallMethod::Homebrew,
            ),
            (
                "/usr/local/lib/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                "/usr/local/lib/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                InstallMethod::Npm,
            ),
            (
                "/Users/me/Library/pnpm/global/5/.pnpm/@crawlapi+cli-darwin-arm64@0.1.2/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                "/Users/me/Library/pnpm/global/5/.pnpm/@crawlapi+cli-darwin-arm64@0.1.2/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                InstallMethod::Pnpm,
            ),
            (
                "/Users/me/.bun/install/global/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                "/Users/me/.bun/install/global/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                InstallMethod::Bun,
            ),
            (
                "/Users/me/.npm/_npx/12345/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                "/Users/me/.npm/_npx/12345/node_modules/@crawlapi/cli-darwin-arm64/bin/crawl",
                InstallMethod::Npx,
            ),
            (
                "/Users/me/.cargo/bin/crawl",
                "/Users/me/.cargo/bin/crawl",
                InstallMethod::Cargo,
            ),
            (
                "/nix/store/abc-crawlapi-0.1.2/bin/crawl",
                "/nix/store/abc-crawlapi-0.1.2/bin/crawl",
                InstallMethod::System,
            ),
            (
                "/Users/me/.local/bin/crawlapi",
                "/Users/me/.local/bin/crawl",
                InstallMethod::Standalone,
            ),
        ];
        for (raw, real, expected) in cases {
            assert_eq!(
                detect_install_paths(Path::new(raw), Path::new(real)),
                expected,
                "{raw} -> {real}"
            );
        }
    }

    #[test]
    fn semver_comparison_and_sha256sums_parsing() {
        assert!(is_newer("0.1.2", "0.1.3"));
        assert!(is_newer("0.1.2", "0.1.10"));
        assert!(is_newer("0.1.2", "v0.2.0"));
        assert!(!is_newer("0.1.2", "0.1.2"));
        assert!(!is_newer("0.1.10", "0.1.2"));

        let sha = "a".repeat(64);
        let sums = format!(
            "{sha}  crawl-aarch64-apple-darwin.tar.gz\n{sha} *crawl-x86_64-pc-windows-msvc.zip\nbad  crawl-bad.tar.gz\n"
        );
        assert_eq!(
            parse_sha256sums(&sums, "crawl-aarch64-apple-darwin.tar.gz").as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(
            parse_sha256sums(&sums, "crawl-x86_64-pc-windows-msvc.zip").as_deref(),
            Some(sha.as_str())
        );
        assert_eq!(parse_sha256sums(&sums, "crawl-bad.tar.gz"), None);
        assert_eq!(
            tag_from_location("https://github.com/crawlapi-dev/crawl/releases/tag/v0.1.3?x=1")
                .as_deref(),
            Some("v0.1.3")
        );
    }
}
