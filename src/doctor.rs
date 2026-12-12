//! `crawl doctor`: is this binary the `crawl` on PATH, is there a usable key, and does the api
//! answer to it. Exits 3 for a missing or refused key and 7 when the api cannot be reached.

use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use serde_json::json;

use crate::args::PageArgs;
use crate::auth::store::{self, KeySource};
use crate::codes::Exit;
use crate::output;
use crate::problem::Problem;
use crate::report;
use crate::session::{self, Session};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Serialize)]
struct Check {
    name: &'static str,
    status: Status,
    detail: String,
}

fn check(name: &'static str, status: Status, detail: impl Into<String>) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
    }
}

pub async fn run(session: &Session) -> Exit {
    let me = std::env::current_exe().ok();
    let method = me
        .as_deref()
        .map(crate::upgrade::detect_install)
        .unwrap_or(crate::upgrade::InstallMethod::Standalone);
    let settings_res = session.settings(&PageArgs::default());
    let skip_release_check = match &settings_res {
        Ok(s) => is_loopback(&s.api_url),
        Err(_) => true,
    };
    let release_fut = async {
        if skip_release_check {
            None
        } else {
            crate::upgrade::latest_version_quick().await
        }
    };
    let mut api_checks = Vec::new();
    let (latest, exit) = match settings_res {
        Ok(settings) => {
            tokio::join!(
                release_fut,
                credentials_and_api(session, &settings, &mut api_checks)
            )
        }
        Err(problem) => {
            api_checks.push(check("settings", Status::Fail, problem.message.clone()));
            api_checks.push(check("api", Status::Skip, "skipped (settings invalid)"));
            (release_fut.await, Exit::Usage)
        }
    };
    let mut checks = vec![
        version_check(me.as_deref(), method, latest.as_deref()),
        path_check(me.as_deref()),
    ];
    checks.extend(api_checks);
    if session.global.json {
        output::json(&json!({"ok": exit == Exit::Ok, "checks": checks}));
    } else {
        let lines: String = checks
            .iter()
            .map(|each| {
                let mark = match each.status {
                    Status::Pass => "✓",
                    Status::Warn => "!",
                    Status::Fail => "✗",
                    Status::Skip => "-",
                };
                format!("{mark} {:<12}{}\n", each.name, each.detail)
            })
            .collect();
        output::answer(&lines);
    }
    exit
}

fn is_loopback(origin: &str) -> bool {
    url::Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]"))
}

fn version_check(
    me: Option<&Path>,
    method: crate::upgrade::InstallMethod,
    latest: Option<&str>,
) -> Check {
    let current = env!("CARGO_PKG_VERSION");
    let loc = me.map_or_else(|| "unknown path".to_owned(), |p| p.display().to_string());
    if let Some(latest) = latest
        && crate::upgrade::is_newer(current, latest)
    {
        let hint = method
            .command_hint()
            .map(|cmd| format!("run `{cmd}`"))
            .unwrap_or_else(|| "upgrade via your package manager".to_owned());
        return check(
            "version",
            Status::Warn,
            format!(
                "crawl {current} → {latest} available ({}: {loc}; {hint})",
                method.label()
            ),
        );
    }
    check(
        "version",
        Status::Pass,
        format!("crawl {current} ({}: {loc})", method.label()),
    )
}

async fn credentials_and_api(
    session: &Session,
    settings: &crate::config::Settings,
    checks: &mut Vec<Check>,
) -> Exit {
    let stored = match store::lookup(&settings.dir, &session::env) {
        Ok(stored) => stored,
        Err(problem) => {
            let detail = match store::read_pending(&settings.dir) {
                Ok(Some(pending))
                    if pending.app_url == settings.app_url
                        && crate::auth::login::remaining_secs(&pending) > 0 =>
                {
                    format!(
                        "sign-in pending (code {}, {} left): approve {} or run `crawl login --no-wait`",
                        pending.user_code,
                        crate::auth::login::minutes_text(crate::auth::login::remaining_secs(
                            &pending
                        )),
                        pending.verification_uri_complete,
                    )
                }
                _ => problem.message.clone(),
            };
            checks.push(check("credentials", Status::Fail, detail));
            checks.push(check("api", Status::Skip, "skipped (no API key)"));
            return problem.exit();
        }
    };
    output::remember_secret(&stored.key);
    let from = match &stored.source {
        KeySource::File(_) if cfg!(unix) => format!("from {} (mode 600)", stored.source),
        source => format!("from {source}"),
    };
    let shaped = {
        use secrecy::ExposeSecret;
        store::key_shape_valid(stored.key.expose_secret())
    };
    checks.push(if shaped {
        check("credentials", Status::Pass, from)
    } else {
        check(
            "credentials",
            Status::Warn,
            format!("{from}; the key is not shaped like a crawlapi key (ck_ and 43 characters)"),
        )
    });
    let client = match crate::api::Client::keyed(
        settings,
        stored,
        session.agent.as_deref(),
        session.backoff,
    ) {
        Ok(client) => client,
        Err(problem) => return failed(checks, &problem),
    };
    let started = Instant::now();
    match client.account().await {
        Ok(account) => {
            let mut detail = format!(
                "{} in {} ms · {} · {} credits · {} a minute, {} at once · key {}… ({})",
                settings.api_url,
                started.elapsed().as_millis(),
                account.email,
                report::grouped(account.credits.balance),
                account.limits.rate_limit_per_min,
                account.limits.max_concurrency,
                account.key.prefix,
                account.key.scope,
            );
            if account.key.scope != "cli" {
                detail.push_str("; `crawl keys` and `crawl billing` need `crawl login`");
            }
            checks.push(check("api", Status::Pass, detail));
            Exit::Ok
        }
        Err(problem) => failed(checks, &problem),
    }
}

fn failed(checks: &mut Vec<Check>, problem: &Problem) -> Exit {
    let detail = format!("{}: {}", problem.code, problem.message);
    checks.push(check("api", Status::Fail, detail));
    problem.exit()
}

/// The first `crawl` on PATH should be this binary; another one ahead of it (Debian's game in
/// /usr/games) would run instead.
fn path_check(me: Option<&Path>) -> Check {
    let name = if cfg!(windows) { "crawl.exe" } else { "crawl" };
    let first = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    });
    let same = |found: &Path| {
        let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        me.is_some_and(|me| real(found) == real(me))
    };
    match first {
        Some(found) if same(&found) => check("path", Status::Pass, found.display().to_string()),
        Some(found) => check(
            "path",
            Status::Warn,
            format!(
                "`crawl` runs {}, not this binary; put {} first on PATH or run `crawlapi`",
                found.display(),
                me.and_then(Path::parent)
                    .map_or_else(|| PathBuf::from("its folder"), Path::to_owned)
                    .display()
            ),
        ),
        None => check(
            "path",
            Status::Warn,
            "`crawl` is not on PATH; add its folder to PATH",
        ),
    }
}
