//! `crawl login`: the device grant of RFC 8628 against the app, ending in this machine's own CLI
//! key; or a key piped on stdin; or `--no-wait` / `crawl mcp` `login` for non-blocking agent
//! sign-in. `crawl logout`: revoke the key, then forget it.

use std::io::IsTerminal;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Method;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use tokio::io::AsyncReadExt;
use zeroize::Zeroizing;

use crate::api::{self, Client};
use crate::auth::store::{self, KeySource, PendingLogin, StoredKey};
use crate::codes::{self, Exit};
use crate::config::Settings;
use crate::output;
use crate::problem::Problem;
use crate::session::{self, Session};
use crate::wire::{AppFailure, DeviceGrant, DeviceRequest, TokenAnswer, TokenRequest};

const MAX_KEY_INPUT: u64 = 4096;
const MAX_HOST_CHARS: usize = 128;
const MAX_CLIENT_CHARS: usize = 80;

pub struct SignedIn {
    pub email: String,
    pub prefix: String,
    pub scope: String,
}

pub enum Step {
    Authenticated {
        signed_in: SignedIn,
        source: String,
        already_signed_in: bool,
    },
    ActionRequired {
        pending: PendingLogin,
        renewed: bool,
    },
    Pending {
        pending: PendingLogin,
        remaining_s: u64,
    },
    Denied,
}

pub enum Collect {
    Collected(StoredKey),
    StillPending(PendingLogin, u64),
    Denied,
    None,
}

enum PollOnce {
    Approved(SecretString, SignedIn, String),
    Pending(PendingLogin, u64),
    Denied,
    Expired,
}

pub async fn login(session: &Session, key_stdin: bool, no_browser: bool, no_wait: bool) -> Exit {
    let action = "sign in";
    if no_wait {
        return login_no_wait(session, no_browser).await;
    }
    let result = async {
        let settings = session.settings(&Default::default())?;
        let (key, signed_in) = if key_stdin {
            piped_key(session, &settings).await?
        } else {
            device(session, &settings, no_browser).await?
        };
        let path = store::save(&settings.dir, &key)?;
        store::delete_pending(&settings.dir);
        announce(session, &signed_in, &path.display().to_string());
        Ok(())
    }
    .await;
    crate::app::finish(session, action, result)
}

async fn login_no_wait(session: &Session, no_browser: bool) -> Exit {
    let action = "sign in";
    let settings = match session.settings(&Default::default()) {
        Ok(settings) => settings,
        Err(problem) => return session.fail(None, action, &problem),
    };
    let client = match Client::new(&settings, None, session.agent.as_deref(), session.backoff) {
        Ok(client) => client,
        Err(problem) => return session.fail(None, action, &problem),
    };
    let label = cli_client_label();
    match step(&client, &settings, &label).await {
        Ok(Step::Authenticated {
            signed_in,
            source,
            already_signed_in,
        }) => {
            if session.global.json {
                output::json_line(&json!({
                    "status": "authenticated",
                    "already_signed_in": already_signed_in,
                    "email": signed_in.email,
                    "prefix": signed_in.prefix,
                    "scope": signed_in.scope,
                    "path": source,
                }));
            } else if already_signed_in {
                let line = format!(
                    "Already signed in as {} · key {}… ({}) from {source}",
                    signed_in.email, signed_in.prefix, signed_in.scope
                );
                output::note(output::OK, "✓", &line);
            } else {
                announce(session, &signed_in, &source);
            }
            Exit::Ok
        }
        Ok(Step::ActionRequired { pending, renewed }) => {
            let expires_in = remaining_secs(&pending);
            if session.global.json {
                output::json_line(&json!({
                    "status": "action_required",
                    "renewed": renewed,
                    "verification_uri": pending.verification_uri,
                    "verification_uri_complete": pending.verification_uri_complete,
                    "user_code": pending.user_code,
                    "expires_in": expires_in,
                }));
            } else {
                let head = if renewed {
                    "Previous sign-in link expired; started a new one.\n"
                } else {
                    ""
                };
                output::say(&format!(
                    "{head}Open this link to approve sign-in (code {}, expires in {}):\n\n{}\n\nThen run `crawl login --no-wait` again.",
                    pending.user_code,
                    minutes_text(expires_in),
                    pending.verification_uri_complete,
                ));
                if session.may_open_browser(no_browser) {
                    let _ = open::that_detached(&pending.verification_uri_complete);
                }
            }
            Exit::Auth
        }
        Ok(Step::Pending {
            pending,
            remaining_s,
        }) => {
            if session.global.json {
                output::json_line(&json!({
                    "status": "pending",
                    "verification_uri": pending.verification_uri,
                    "verification_uri_complete": pending.verification_uri_complete,
                    "user_code": pending.user_code,
                    "expires_in": remaining_s,
                }));
            } else {
                output::say(&format!(
                    "Still waiting for browser approval (code {}, {} left):\n\n{}\n\nRun `crawl login --no-wait` again after approving.",
                    pending.user_code,
                    minutes_text(remaining_s),
                    pending.verification_uri_complete,
                ));
            }
            Exit::Auth
        }
        Ok(Step::Denied) => {
            let problem = ended("The sign-in was denied in the browser.");
            session.fail(None, action, &problem)
        }
        Err(problem) => session.fail(None, action, &problem),
    }
}

pub fn mcp_client_label(agent: Option<&str>) -> String {
    let base = format!("crawl-mcp/{}", env!("CARGO_PKG_VERSION"));
    let raw = match agent {
        Some(agent) => format!("{base} ({agent})"),
        None => base,
    };
    raw.chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_CLIENT_CHARS)
        .collect()
}

fn cli_client_label() -> String {
    format!("crawl/{}", env!("CARGO_PKG_VERSION"))
}

/// Non-blocking RFC 8628 sign-in step shared by `crawl mcp` (`login` tool) and `crawl login
/// --no-wait`: verifies an existing key first, finishes a pending browser approval if ready,
/// auto-renews an expired pending grant once, or starts a fresh grant.
pub async fn step(
    client: &Client,
    settings: &Settings,
    client_label: &str,
) -> Result<Step, Problem> {
    match store::lookup(&settings.dir, &session::env) {
        Ok(stored) => {
            output::remember_secret(&stored.key);
            let source = stored.source.clone();
            let keyed = client.with_key(stored.key, stored.source);
            match keyed.account().await {
                Ok(account) => {
                    store::delete_pending(&settings.dir);
                    return Ok(Step::Authenticated {
                        signed_in: SignedIn {
                            email: account.email,
                            prefix: account.key.prefix,
                            scope: account.key.scope,
                        },
                        source: source.to_string(),
                        already_signed_in: true,
                    });
                }
                Err(problem)
                    if problem.code == "UNAUTHORIZED" && matches!(source, KeySource::File(_)) => {}
                Err(problem) => return Err(problem),
            }
        }
        Err(problem) if problem.code == codes::NO_API_KEY => {}
        Err(problem) => return Err(problem),
    }

    if let Some(pending) = store::read_pending(&settings.dir)? {
        if pending.app_url == settings.app_url {
            if now_s() >= pending.expires_at_s {
                store::delete_pending(&settings.dir);
                let fresh = start_device(client, settings, client_label).await?;
                return Ok(Step::ActionRequired {
                    pending: fresh,
                    renewed: true,
                });
            }
            return match poll_once(client, settings, pending).await? {
                PollOnce::Approved(_, signed_in, path) => Ok(Step::Authenticated {
                    signed_in,
                    source: path,
                    already_signed_in: false,
                }),
                PollOnce::Pending(pending, remaining_s) => Ok(Step::Pending {
                    pending,
                    remaining_s,
                }),
                PollOnce::Denied => Ok(Step::Denied),
                PollOnce::Expired => {
                    let fresh = start_device(client, settings, client_label).await?;
                    Ok(Step::ActionRequired {
                        pending: fresh,
                        renewed: true,
                    })
                }
            };
        }
        store::delete_pending(&settings.dir);
    }

    let fresh = start_device(client, settings, client_label).await?;
    Ok(Step::ActionRequired {
        pending: fresh,
        renewed: false,
    })
}

/// If a non-expired pending browser approval exists for this `app_url`, try once to collect its
/// key without starting a new grant. Lets an MCP agent call `scrape`/`account` right after the
/// user approves the link.
pub async fn try_finish_pending(client: &Client, settings: &Settings) -> Result<Collect, Problem> {
    let Some(pending) = store::read_pending(&settings.dir)? else {
        return Ok(Collect::None);
    };
    if pending.app_url != settings.app_url || now_s() >= pending.expires_at_s {
        store::delete_pending(&settings.dir);
        return Ok(Collect::None);
    }
    match poll_once(client, settings, pending).await? {
        PollOnce::Approved(key, _, path) => Ok(Collect::Collected(StoredKey {
            key,
            source: KeySource::File(path.into()),
        })),
        PollOnce::Pending(pending, remaining_s) => Ok(Collect::StillPending(pending, remaining_s)),
        PollOnce::Denied => Ok(Collect::Denied),
        PollOnce::Expired => Ok(Collect::None),
    }
}

async fn start_device(
    client: &Client,
    settings: &Settings,
    client_label: &str,
) -> Result<PendingLogin, Problem> {
    let host = host_name();
    let platform = api::platform();
    let request = DeviceRequest {
        client: client_label,
        host: &host,
        platform: &platform,
    };
    let grant: DeviceGrant = client
        .app(
            Method::POST,
            "/device",
            crate::app::body(&request).as_ref(),
            api::ONCE,
        )
        .await?;
    let pending = PendingLogin {
        device_code: SecretString::from(grant.device_code),
        user_code: grant.user_code,
        verification_uri: grant.verification_uri,
        verification_uri_complete: grant.verification_uri_complete,
        app_url: settings.app_url.clone(),
        expires_at_s: now_s().saturating_add(grant.expires_in),
        interval_s: grant.interval,
        next_poll_at_s: 0,
    };
    store::save_pending(&settings.dir, &pending)?;
    Ok(pending)
}

async fn poll_once(
    client: &Client,
    settings: &Settings,
    mut pending: PendingLogin,
) -> Result<PollOnce, Problem> {
    let now = now_s();
    if now >= pending.expires_at_s {
        store::delete_pending(&settings.dir);
        return Ok(PollOnce::Expired);
    }
    if now < pending.next_poll_at_s {
        let remaining = pending.expires_at_s.saturating_sub(now);
        return Ok(PollOnce::Pending(pending, remaining));
    }
    let body = crate::app::body(&TokenRequest {
        device_code: pending.device_code.expose_secret(),
    });
    let reply = client
        .app_reply(Method::POST, "/token", body.as_ref(), api::ONCE)
        .await?;
    if reply.status.is_success() {
        let answer: TokenAnswer = crate::answer::app_body(reply)?;
        let key = SecretString::from(answer.api_key);
        output::remember_secret(&key);
        let path = store::save(&settings.dir, &key)?;
        store::delete_pending(&settings.dir);
        return Ok(PollOnce::Approved(
            key,
            SignedIn {
                email: answer.email,
                prefix: answer.prefix,
                scope: answer.scope,
            },
            path.display().to_string(),
        ));
    }
    let error = serde_json::from_slice::<AppFailure>(&reply.body).map(|failure| failure.error);
    match error.as_deref().unwrap_or_default() {
        "authorization_pending" => {
            pending.next_poll_at_s = now_s().saturating_add(pending.interval_s);
            store::save_pending(&settings.dir, &pending)?;
            let remaining = remaining_secs(&pending);
            Ok(PollOnce::Pending(pending, remaining))
        }
        "slow_down" => {
            let bump = client.backoff().slow_down.as_secs().max(1);
            pending.interval_s = pending.interval_s.saturating_add(bump);
            pending.next_poll_at_s = now_s().saturating_add(pending.interval_s);
            store::save_pending(&settings.dir, &pending)?;
            let remaining = remaining_secs(&pending);
            Ok(PollOnce::Pending(pending, remaining))
        }
        "too_many_requests" => {
            let wait = reply.retry_after_s.unwrap_or(5);
            pending.next_poll_at_s = now_s().saturating_add(wait);
            store::save_pending(&settings.dir, &pending)?;
            let remaining = remaining_secs(&pending);
            Ok(PollOnce::Pending(pending, remaining))
        }
        "access_denied" => {
            store::delete_pending(&settings.dir);
            Ok(PollOnce::Denied)
        }
        "expired_token" => {
            store::delete_pending(&settings.dir);
            Ok(PollOnce::Expired)
        }
        _ => {
            if reply.status.is_client_error() {
                store::delete_pending(&settings.dir);
            }
            Err(crate::answer::app_problem(&reply))
        }
    }
}

pub fn remaining_secs(pending: &PendingLogin) -> u64 {
    pending.expires_at_s.saturating_sub(now_s())
}

pub fn minutes_text(seconds: u64) -> String {
    let mins = seconds.div_ceil(60).max(1);
    if mins == 1 {
        "1 min".to_owned()
    } else {
        format!("{mins} min")
    }
}

fn now_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn announce(session: &Session, signed_in: &SignedIn, path: &str) {
    if session.global.json {
        output::json_line(&json!({
            "status": "authenticated",
            "email": signed_in.email,
            "prefix": signed_in.prefix,
            "scope": signed_in.scope,
            "path": path,
        }));
    } else {
        let line = format!(
            "Signed in as {} · key {}… ({}) saved to {path}",
            signed_in.email, signed_in.prefix, signed_in.scope
        );
        output::note(output::OK, "✓", &line);
    }
    if session::env(store::ENV_KEY).is_some_and(|key| !key.trim().is_empty()) {
        output::note(
            output::WARN,
            "!",
            "CRAWLAPI_API_KEY is set and is used before the saved key.",
        );
    }
}

async fn piped_key(
    session: &Session,
    settings: &Settings,
) -> Result<(SecretString, SignedIn), Problem> {
    if std::io::stdin().is_terminal() {
        return Err(Problem::usage(
            "Pipe the key in (pbpaste | crawl login --key-stdin); typing it would put it in your shell history.",
        ));
    }
    let mut text = Zeroizing::new(String::new());
    tokio::io::stdin()
        .take(MAX_KEY_INPUT)
        .read_to_string(&mut text)
        .await
        .map_err(|_| Problem::usage("The key on stdin is not text."))?;
    let key = SecretString::from(text.trim().to_owned());
    if !store::key_shape_valid(key.expose_secret()) {
        return Err(Problem::usage(
            "That is not a crawlapi key (ck_ and 43 characters).",
        ));
    }
    output::remember_secret(&key);
    let client = Client::new(
        settings,
        Some(key.clone()),
        session.agent.as_deref(),
        session.backoff,
    )?;
    let account = client.account().await?;
    let signed_in = SignedIn {
        email: account.email,
        prefix: account.key.prefix,
        scope: account.key.scope,
    };
    Ok((key, signed_in))
}

async fn device(
    session: &Session,
    settings: &Settings,
    no_browser: bool,
) -> Result<(SecretString, SignedIn), Problem> {
    let client = Client::new(settings, None, session.agent.as_deref(), session.backoff)?;
    let host = host_name();
    let platform = api::platform();
    let client_name = cli_client_label();
    let request = DeviceRequest {
        client: &client_name,
        host: &host,
        platform: &platform,
    };
    let grant: DeviceGrant = client
        .app(
            Method::POST,
            "/device",
            crate::app::body(&request).as_ref(),
            api::ONCE,
        )
        .await?;
    show_grant(session, &grant, no_browser);
    let answer = poll(&client, &grant, session.backoff.slow_down).await?;
    let key = SecretString::from(answer.api_key);
    output::remember_secret(&key);
    let signed_in = SignedIn {
        email: answer.email,
        prefix: answer.prefix,
        scope: answer.scope,
    };
    Ok((key, signed_in))
}

fn show_grant(session: &Session, grant: &DeviceGrant, no_browser: bool) {
    if session.global.json {
        output::json_line(&json!({
            "status": "action_required",
            "verification_uri": grant.verification_uri,
            "verification_uri_complete": grant.verification_uri_complete,
            "user_code": grant.user_code,
            "expires_in": grant.expires_in,
        }));
        return;
    }
    let link = &grant.verification_uri_complete;
    if session.agent.is_some() {
        output::say(&format!(
            "Ask the user to open this link and approve the sign-in:\n  {link}\nThe page must show the code {}.",
            grant.user_code
        ));
    } else {
        output::say(&format!(
            "Open {link}\nand check the page shows the code {}.",
            grant.user_code
        ));
    }
    if session.may_open_browser(no_browser) && open::that_detached(link).is_ok() {
        eprintln!("Opened your browser. Waiting for you to approve…");
    } else {
        eprintln!("Waiting for the approval…");
    }
}

async fn poll(
    client: &Client,
    grant: &DeviceGrant,
    slow_down: Duration,
) -> Result<TokenAnswer, Problem> {
    let deadline = Instant::now() + Duration::from_secs(grant.expires_in);
    let mut interval = Duration::from_secs(grant.interval);
    let body = crate::app::body(&TokenRequest {
        device_code: &grant.device_code,
    });
    loop {
        tokio::select! {
            () = tokio::time::sleep(interval) => {}
            _ = tokio::signal::ctrl_c() => return Err(Problem::interrupted(false)),
        }
        if Instant::now() >= deadline {
            return Err(ended("The sign-in code expired."));
        }
        let Ok(reply) = client
            .app_reply(Method::POST, "/token", body.as_ref(), api::ONCE)
            .await
        else {
            continue;
        };
        if reply.status.is_success() {
            return crate::answer::app_body(reply);
        }
        let error = serde_json::from_slice::<AppFailure>(&reply.body).map(|failure| failure.error);
        match error.as_deref().unwrap_or_default() {
            "authorization_pending" | "internal_error" | "unavailable" => {}
            "slow_down" => interval += slow_down,
            "too_many_requests" => {
                interval += Duration::from_secs(reply.retry_after_s.unwrap_or(1))
            }
            "access_denied" => return Err(ended("The sign-in was denied in the browser.")),
            "expired_token" => return Err(ended("The sign-in code expired.")),
            _ if reply.status.is_server_error() => {}
            _ => return Err(crate::answer::app_problem(&reply)),
        }
    }
}

/// A sign-in that ended without a key; the one step is the command just run.
fn ended(message: &str) -> Problem {
    let mut ended = Problem::local("UNAUTHORIZED", message);
    ended.next = Some("Run `crawl login` again.");
    ended
}

/// This machine's name, shown on the approval page so a person can tell their own terminal.
fn host_name() -> String {
    let raw = system_host_name()
        .or_else(|| session::env("COMPUTERNAME"))
        .or_else(|| session::env("HOSTNAME"))
        .unwrap_or_default();
    let clean: String = raw
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_HOST_CHARS)
        .collect();
    if clean.trim().is_empty() {
        "unknown".to_owned()
    } else {
        clean.trim().to_owned()
    }
}

#[cfg(unix)]
fn system_host_name() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: gethostname writes at most buffer.len() bytes into the buffer it is given.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return None;
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

#[cfg(not(unix))]
fn system_host_name() -> Option<String> {
    None
}

pub async fn logout(session: &Session) -> Exit {
    let action = "sign out";
    let settings = match session.settings(&Default::default()) {
        Ok(settings) => settings,
        Err(problem) => return session.fail(None, action, &problem),
    };
    store::delete_pending(&settings.dir);
    let stored = match session.key(&settings) {
        Ok(stored) => stored,
        Err(problem) if problem.code == codes::NO_API_KEY => {
            return said(
                session,
                json!({"status": "signed_out", "revoked": false}),
                "Not signed in on this machine.",
            );
        }
        Err(problem) => return session.fail(None, action, &problem),
    };
    let KeySource::File(path) = stored.source.clone() else {
        let text =
            "The key comes from CRAWLAPI_API_KEY; unset it to sign out. Nothing was changed.";
        return said(
            session,
            json!({"status": "env_key", "revoked": false}),
            text,
        );
    };
    let client = match Client::keyed(&settings, stored, session.agent.as_deref(), session.backoff) {
        Ok(client) => client,
        Err(problem) => return session.fail(None, action, &problem),
    };
    let revoked = client.revoke_own_key().await;
    if let Err(problem) = store::delete(&settings.dir) {
        return session.fail(None, action, &problem);
    }
    let shown = path.display().to_string();
    match revoked {
        Ok(_) => said(
            session,
            json!({"status": "signed_out", "revoked": true, "path": shown}),
            &format!("Signed out: the key is revoked and removed from {shown}."),
        ),
        Err(problem) if problem.exit() == Exit::Auth => said(
            session,
            json!({"status": "signed_out", "revoked": false, "path": shown}),
            &format!("Signed out: the key was already revoked; removed it from {shown}."),
        ),
        Err(problem) => {
            let mut problem = problem;
            problem.message = format!(
                "Removed the key from {shown}, but it could not be revoked: it stays active until you revoke it at {}/keys.",
                settings.app_url
            );
            session.fail(None, "revoke the key", &problem)
        }
    }
}

fn said(session: &Session, value: serde_json::Value, text: &str) -> Exit {
    if session.global.json {
        output::json_line(&value);
    } else {
        output::note(output::OK, "✓", text);
    }
    Exit::Ok
}
