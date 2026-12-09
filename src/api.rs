//! The one HTTP client: the api's `/v1/*` and the app's `/api/cli/*`, with the retries that can
//! never bill a page twice.
//!
//! Over 400 lines with reason: both hosts go through one `send`, whose retry, backoff and
//! never-ran rules are one contract with no seam between them.

#[cfg(feature = "remote")]
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue, RETRY_AFTER, USER_AGENT};
use reqwest::{Method, RequestBuilder, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::answer::{api_body, app_body, page};
#[cfg(feature = "remote")]
use crate::answer::{api_body_or, page_or};
use crate::auth::store::{KeySource, StoredKey};
use crate::codes;
use crate::config::Settings;
use crate::problem::Problem;
use crate::quota::RateQuota;
use crate::wire::{Account, AccountBody, Format, Head, Revoked, ScrapeRequest, Scraped};

pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const HTTP2_KEEP_ALIVE: Duration = Duration::from_secs(30);
pub const SERVER_DEFAULT_TIMEOUT_MS: u64 = 30_000;
const ANSWER_MARGIN_MS: u64 = 30_000;
const MAX_WAIT_MS: u64 = 95_000;
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const BALANCE_TIMEOUT: Duration = Duration::from_secs(3);
pub const RATE_LIMITED_ATTEMPTS: u32 = 5;
const SERVER_RETRIES: usize = 2;
/// A page call connects again across a blip; a free call fails at once and the caller reruns it.
const CONNECT_RETRIES: usize = 2;
pub const MAX_RETRY_AFTER_S: u64 = 60;

#[derive(Debug, Clone, Copy)]
pub struct Backoff {
    pub server: [Duration; SERVER_RETRIES],
    pub rate_limited_default: Duration,
    /// What a login poll adds to its interval on `slow_down` (RFC 8628 §3.5).
    pub slow_down: Duration,
}

impl Backoff {
    pub const PRODUCTION: Backoff = Backoff {
        server: [Duration::from_secs(1), Duration::from_secs(3)],
        rate_limited_default: Duration::from_secs(2),
        slow_down: Duration::from_secs(5),
    };
}

/// Which failures a call may send again. A page failure is never sent again: the server already
/// tried everything it may, and only a failure is free.
#[derive(Debug, Clone, Copy)]
pub struct Retries {
    pub server_errors: bool,
    pub rate_limited: bool,
}

pub const ONCE: Retries = Retries {
    server_errors: false,
    rate_limited: false,
};
pub const READ: Retries = Retries {
    server_errors: true,
    rate_limited: true,
};

#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub body: Vec<u8>,
    pub quota: RateQuota,
    pub retry_after_s: Option<u64>,
}

#[derive(Debug)]
pub struct Page {
    pub raw_body: Vec<u8>,
    pub scraped: Scraped,
    pub request_id: Option<String>,
}

impl Page {
    pub fn envelope(&self) -> Value {
        serde_json::from_slice(&self.raw_body).unwrap_or(Value::Null)
    }

    /// Compact single-line JSON with `"url"` prepended, splicing straight onto the server's raw
    /// JSON object when possible to skip a full AST parse + re-serialize on `--json` streams.
    pub fn json_line_with_url(&self, typed: &str) -> String {
        if let Ok(raw) = std::str::from_utf8(&self.raw_body) {
            let trimmed = raw.trim();
            if let Some(rest) = trimmed.strip_prefix('{')
                && trimmed.ends_with('}')
                && !trimmed.contains('\n')
                && !trimmed.contains('\r')
                && !rest.trim_start().starts_with("\"url\"")
            {
                let url_json = serde_json::to_string(typed).expect("a string always serializes");
                let rest = rest.trim_start();
                let mut out = String::with_capacity(trimmed.len() + url_json.len() + 8);
                out.push_str("{\"url\":");
                out.push_str(&url_json);
                if rest != "}" {
                    out.push(',');
                }
                out.push_str(rest);
                return out;
            }
        }
        serde_json::to_string(&crate::problem::with_url(Some(typed), self.envelope()))
            .expect("a JSON value always serializes")
    }

    pub fn drop_raw(&mut self) {
        self.raw_body = Vec::new();
    }
}

#[derive(Debug)]
pub struct Scrape {
    pub quota: RateQuota,
    pub result: Result<Page, Problem>,
}

/// How a client reaches the api for a caller whose key it does not hold: a server that verified
/// the caller another way names each call's address, body and headers, and reads a refusal that
/// carries no api envelope.
#[cfg(feature = "remote")]
pub trait Route: Send + Sync {
    fn scrape(
        &self,
        url: &str,
        format: Format,
        timeout_ms: Option<u32>,
        schema: Option<&Value>,
    ) -> Call;
    fn account(&self) -> Call;
    fn refused(&self, reply: &Reply, billable: bool) -> Problem;
}

/// One `POST` of a [`Route`].
#[cfg(feature = "remote")]
pub struct Call {
    pub address: String,
    pub body: Value,
    pub headers: Vec<(&'static str, String)>,
}

#[derive(Clone)]
enum ApiRoute {
    Public,
    #[cfg(feature = "remote")]
    Routed(Arc<dyn Route>),
}

pub struct Client {
    http: reqwest::Client,
    pub api_url: String,
    pub app_url: String,
    key: Option<SecretString>,
    auth_header: Option<HeaderValue>,
    user_agent: Option<HeaderValue>,
    source: Option<KeySource>,
    backoff: Backoff,
    route: ApiRoute,
}

/// `crawl/<version> (<os>-<arch>[; mode=<mode>][; agent=<name>])`, which the api reads to attribute a call.
pub fn cli_user_agent(mode: Option<&str>, agent: Option<&str>) -> String {
    let mut ua = format!("crawl/{} ({}", env!("CARGO_PKG_VERSION"), platform());
    if let Some(mode) = mode {
        ua.push_str("; mode=");
        ua.push_str(mode);
    }
    if let Some(agent) = agent {
        ua.push_str("; agent=");
        ua.push_str(agent);
    }
    ua.push(')');
    ua
}

pub fn user_agent(agent: Option<&str>) -> String {
    cli_user_agent(None, agent)
}

/// `crawl-mcp/<version> (<os>-<arch>[; agent=<name>])`, which the api reads to attribute a call.
pub fn mcp_user_agent(agent: Option<&str>) -> String {
    let base = format!("crawl-mcp/{} ({}", env!("CARGO_PKG_VERSION"), platform());
    match agent {
        Some(agent) => format!("{base}; agent={agent})"),
        None => format!("{base})"),
    }
}

/// `crawl-mcp/<version> (http[; agent=<name>])`, which the api reads to attribute a call.
#[cfg(feature = "remote")]
pub fn mcp_http_user_agent(agent: Option<&str>) -> String {
    let base = format!("crawl-mcp/{} (http", env!("CARGO_PKG_VERSION"));
    match agent {
        Some(agent) => format!("{base}; agent={agent})"),
        None => format!("{base})"),
    }
}

pub fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        other => other,
    };
    format!("{os}-{arch}")
}

/// How long to wait for an answer: the page's own deadline plus the time to extract and send it,
/// under the 90 s after which the api's edge gives up.
pub fn answer_wait(timeout_ms: Option<u32>) -> Duration {
    let page_ms = timeout_ms.map_or(SERVER_DEFAULT_TIMEOUT_MS, u64::from);
    Duration::from_millis((page_ms + ANSWER_MARGIN_MS).min(MAX_WAIT_MS))
}

pub fn http_client_with_ua(ua: &str) -> Result<reqwest::Client, Problem> {
    reqwest::Client::builder()
        .user_agent(ua)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_idle_timeout(POOL_IDLE_TIMEOUT)
        .http2_keep_alive_interval(HTTP2_KEEP_ALIVE)
        .http2_keep_alive_while_idle(true)
        .build()
        .map_err(|error| Problem::local(codes::CLI_ERROR, error.to_string()))
}

pub fn http_client(agent: Option<&str>) -> Result<reqwest::Client, Problem> {
    http_client_with_ua(&user_agent(agent))
}

impl Client {
    pub fn new(
        settings: &Settings,
        key: Option<SecretString>,
        agent: Option<&str>,
        backoff: Backoff,
    ) -> Result<Client, Problem> {
        let http = http_client(agent)?;
        Ok(Client::with_http(http, settings, key, None, backoff))
    }

    pub fn with_http(
        http: reqwest::Client,
        settings: &Settings,
        key: Option<SecretString>,
        source: Option<KeySource>,
        backoff: Backoff,
    ) -> Client {
        let auth_header = key.as_ref().map(bearer);
        Client {
            http,
            api_url: settings.api_url.clone(),
            app_url: settings.app_url.clone(),
            key,
            auth_header,
            user_agent: None,
            source,
            backoff,
            route: ApiRoute::Public,
        }
    }

    #[cfg(feature = "remote")]
    pub fn with_http_and_ua(
        http: reqwest::Client,
        api_url: String,
        key: SecretString,
        user_agent: &str,
        backoff: Backoff,
    ) -> Client {
        let auth_header = Some(bearer(&key));
        Client {
            http,
            api_url,
            app_url: String::new(),
            key: Some(key),
            auth_header,
            user_agent: HeaderValue::from_str(user_agent).ok(),
            source: None,
            backoff,
            route: ApiRoute::Public,
        }
    }

    /// A client whose calls go by `route` to `api_url`, authenticated as `auth`.
    #[cfg(feature = "remote")]
    pub fn routed(
        http: reqwest::Client,
        api_url: String,
        auth: &SecretString,
        route: Arc<dyn Route>,
        backoff: Backoff,
    ) -> Client {
        Client {
            http,
            api_url,
            app_url: String::new(),
            key: None,
            auth_header: Some(bearer(auth)),
            user_agent: None,
            source: None,
            backoff,
            route: ApiRoute::Routed(route),
        }
    }

    /// A client carrying a stored key, which names where the key came from when it is refused.
    pub fn keyed(
        settings: &Settings,
        stored: StoredKey,
        agent: Option<&str>,
        backoff: Backoff,
    ) -> Result<Client, Problem> {
        Client::keyed_with_mode(settings, stored, None, agent, backoff)
    }

    pub fn keyed_with_mode(
        settings: &Settings,
        stored: StoredKey,
        mode: Option<&str>,
        agent: Option<&str>,
        backoff: Backoff,
    ) -> Result<Client, Problem> {
        let http = http_client_with_ua(&cli_user_agent(mode, agent))?;
        Ok(Client::with_http(
            http,
            settings,
            Some(stored.key),
            Some(stored.source),
            backoff,
        ))
    }

    /// A refused key says where it came from, so a stale `CRAWLAPI_API_KEY` is found at once.
    fn named<T>(&self, result: Result<T, Problem>) -> Result<T, Problem> {
        result.map_err(|mut problem| {
            if problem.code == "UNAUTHORIZED"
                && let Some(source) = &self.source
            {
                problem.message = format!("{} (key from {source})", problem.message);
            }
            problem
        })
    }

    /// Whether this client's own key is the one shown as `prefix`.
    pub fn carries(&self, prefix: &str) -> bool {
        self.key
            .as_ref()
            .is_some_and(|key| key.expose_secret().starts_with(prefix))
    }

    pub fn with_key(&self, key: SecretString, source: KeySource) -> Client {
        let auth_header = Some(bearer(&key));
        Client {
            http: self.http.clone(),
            api_url: self.api_url.clone(),
            app_url: self.app_url.clone(),
            key: Some(key),
            auth_header,
            user_agent: self.user_agent.clone(),
            source: Some(source),
            backoff: self.backoff,
            route: self.route.clone(),
        }
    }

    pub fn backoff(&self) -> Backoff {
        self.backoff
    }

    pub async fn scrape(
        &self,
        url: &str,
        format: Format,
        timeout_ms: Option<u32>,
        retries: Retries,
    ) -> Scrape {
        self.scrape_with_schema(url, format, timeout_ms, None, retries)
            .await
    }

    pub async fn scrape_with_schema(
        &self,
        url: &str,
        format: Format,
        timeout_ms: Option<u32>,
        schema: Option<&Value>,
        retries: Retries,
    ) -> Scrape {
        let (address, body, headers) = match &self.route {
            ApiRoute::Public => (
                format!("{}/v1/scrape", self.api_url),
                serde_json::to_value(ScrapeRequest {
                    url,
                    format,
                    timeout: timeout_ms,
                    schema,
                })
                .expect("scrape request serializes"),
                Vec::<(&'static str, String)>::new(),
            ),
            #[cfg(feature = "remote")]
            ApiRoute::Routed(route) => {
                let call = route.scrape(url, format, timeout_ms, schema);
                (call.address, call.body, call.headers)
            }
        };
        let reply = self
            .send(
                retries,
                answer_wait(timeout_ms),
                true,
                &self.api_url,
                || {
                    headers.iter().fold(
                        self.http.post(&address).json(&body),
                        |request, (name, value)| request.header(*name, value),
                    )
                },
            )
            .await;
        match reply {
            Ok(reply) => {
                let quota = reply.quota.clone();
                let parsed = match &self.route {
                    ApiRoute::Public => page(reply),
                    #[cfg(feature = "remote")]
                    ApiRoute::Routed(route) => page_or(reply, |reply| route.refused(reply, true)),
                };
                Scrape {
                    quota,
                    result: self.named(parsed),
                }
            }
            Err(problem) => Scrape {
                quota: RateQuota::default(),
                result: Err(problem),
            },
        }
    }

    pub async fn account(&self) -> Result<Account, Problem> {
        self.account_within(READ, CALL_TIMEOUT).await
    }

    /// The balance after a run of pages has settled: one short try, nothing when it fails, so a
    /// rate limit or a slow api never holds the run's end.
    pub async fn balance(&self) -> Option<u64> {
        let account = self.account_within(ONCE, BALANCE_TIMEOUT).await.ok()?;
        Some(account.credits.balance)
    }

    async fn account_within(&self, retries: Retries, wait: Duration) -> Result<Account, Problem> {
        match &self.route {
            ApiRoute::Public => {
                let address = format!("{}/v1/account", self.api_url);
                let reply = self
                    .send(retries, wait, false, &self.api_url, || {
                        self.http.get(&address)
                    })
                    .await?;
                self.named(api_body::<AccountBody>(reply).map(|body| body.data))
            }
            #[cfg(feature = "remote")]
            ApiRoute::Routed(route) => {
                let call = route.account();
                let reply = self
                    .send(retries, wait, false, &self.api_url, || {
                        call.headers.iter().fold(
                            self.http.post(&call.address).json(&call.body),
                            |request, (name, value)| request.header(*name, value),
                        )
                    })
                    .await?;
                self.named(
                    api_body_or::<AccountBody>(reply, |reply| route.refused(reply, false))
                        .map(|body| body.data),
                )
            }
        }
    }

    pub async fn revoke_own_key(&self) -> Result<bool, Problem> {
        let address = format!("{}/v1/account/key", self.api_url);
        let reply = self
            .send(ONCE, CALL_TIMEOUT, false, &self.api_url, || {
                self.http.delete(&address)
            })
            .await?;
        self.named(api_body::<Revoked>(reply).map(|body| body.revoked))
    }

    /// A call to the app under `/api/cli`, with the key when the client has one.
    pub async fn app<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        retries: Retries,
    ) -> Result<T, Problem> {
        let reply = self.app_reply(method, path, body, retries).await?;
        self.named(app_body(reply))
    }

    pub async fn app_reply(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        retries: Retries,
    ) -> Result<Reply, Problem> {
        let address = format!("{}/api/cli{path}", self.app_url);
        self.send(retries, CALL_TIMEOUT, false, &self.app_url, || {
            let request = self.http.request(method.clone(), &address);
            match body {
                Some(body) => request.json(body),
                None => request,
            }
        })
        .await
    }

    async fn send(
        &self,
        retries: Retries,
        wait: Duration,
        billable: bool,
        base_url: &str,
        build: impl Fn() -> RequestBuilder,
    ) -> Result<Reply, Problem> {
        let host = endpoint_host(base_url);
        let mut rate_limited = 1;
        let mut server = 0;
        let mut connect = 0;
        loop {
            let mut request = build().timeout(wait);
            if let Some(header) = &self.auth_header {
                request = request.header(AUTHORIZATION, header.clone());
            }
            if let Some(ua) = &self.user_agent {
                request = request.header(USER_AGENT, ua.clone());
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) if billable && error.is_connect() && connect < CONNECT_RETRIES => {
                    tracing::debug!(
                        "connect failed, retrying: {}",
                        crate::output::redact(&error.to_string())
                    );
                    tokio::time::sleep(self.backoff.server[connect]).await;
                    connect += 1;
                    continue;
                }
                Err(error) => return Err(network(&error, wait, billable, &host)),
            };
            let status = response.status();
            let headers = response.headers().clone();
            let retry_after_s = retry_after(&headers);
            let body = read_capped(response, wait, billable, &host).await?;
            if status == StatusCode::TOO_MANY_REQUESTS
                && retries.rate_limited
                && rate_limited < RATE_LIMITED_ATTEMPTS
            {
                rate_limited += 1;
                let pause = retry_after_s.map_or(self.backoff.rate_limited_default, |seconds| {
                    Duration::from_secs(seconds.min(MAX_RETRY_AFTER_S))
                });
                tracing::debug!("rate limited, waiting {pause:?}");
                tokio::time::sleep(pause).await;
                continue;
            }
            if retries.server_errors && server < SERVER_RETRIES && never_ran(status, &body) {
                tracing::debug!("HTTP {status}, retrying");
                tokio::time::sleep(jittered(self.backoff.server[server])).await;
                server += 1;
                continue;
            }
            return Ok(Reply {
                status,
                body,
                quota: RateQuota::from_headers(&headers),
                retry_after_s,
            });
        }
    }
}

fn bearer(key: &SecretString) -> HeaderValue {
    let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
        .unwrap_or_else(|_| HeaderValue::from_static("Bearer invalid"));
    value.set_sensitive(true);
    value
}

/// An answer that means nothing was charged, so sending again cannot bill twice: the gateway
/// found no server (502), the server was not taking requests (503), or the api's own failure.
/// A 504 is not one: the api may still finish the page and charge it.
fn never_ran(status: StatusCode, body: &[u8]) -> bool {
    match status.as_u16() {
        502 | 503 => true,
        500 => serde_json::from_slice::<Head>(body)
            .ok()
            .and_then(|head| head.error)
            .is_some_and(|error| matches!(error.code.as_str(), "ENGINE_FAILED" | "INTERNAL")),
        _ => false,
    }
}

fn retry_after(headers: &HeaderMap) -> Option<u64> {
    headers.get(RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()
}

fn jittered(base: Duration) -> Duration {
    use std::hash::{BuildHasher, Hasher};
    let noise = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let factor = 0.8 + (noise % 401) as f64 / 1000.0;
    base.mul_f64(factor)
}

async fn read_capped(
    mut response: reqwest::Response,
    wait: Duration,
    billable: bool,
    host: &str,
) -> Result<Vec<u8>, Problem> {
    let initial = response.content_length().map_or(0, |len| {
        usize::try_from(len)
            .unwrap_or(MAX_BODY_BYTES)
            .min(MAX_BODY_BYTES)
    });
    let mut body = Vec::with_capacity(initial);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > MAX_BODY_BYTES {
                    return Err(Problem::local(
                        codes::NETWORK_ERROR,
                        "The answer was larger than 8 MiB; it was not read.",
                    )
                    .priced(billable, true));
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(error) => return Err(network(&error, wait, billable, host)),
        }
    }
}

fn endpoint_host(base_url: &str) -> String {
    url::Url::parse(base_url)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?;
            Some(match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        })
        .unwrap_or_else(|| "crawlapi".to_owned())
}

/// Nothing reached the server when it could not be connected to; any other break may have come
/// after a page was read and charged.
fn network(error: &reqwest::Error, wait: Duration, billable: bool, host: &str) -> Problem {
    let message = if error.is_connect() {
        format!("Could not connect to {host}; check the network and try again.")
    } else if error.is_timeout() {
        format!("No answer within {}s from {host}.", wait.as_secs())
    } else {
        format!("The connection to {host} broke before the answer arrived.")
    };
    tracing::debug!(
        "network error: {}",
        crate::output::redact(&error.to_string())
    );
    Problem::local(codes::NETWORK_ERROR, message).priced(billable, !error.is_connect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_agents_carry_optional_mode_and_agent_without_tracking_ids() {
        let ver = env!("CARGO_PKG_VERSION");
        let plat = platform();
        assert_eq!(user_agent(None), format!("crawl/{ver} ({plat})"));
        assert_eq!(
            cli_user_agent(Some("page"), None),
            format!("crawl/{ver} ({plat}; mode=page)")
        );
        assert_eq!(
            cli_user_agent(Some("site"), Some("claude-code")),
            format!("crawl/{ver} ({plat}; mode=site; agent=claude-code)")
        );
        assert_eq!(mcp_user_agent(None), format!("crawl-mcp/{ver} ({plat})"));
        assert_eq!(
            mcp_user_agent(Some("cursor")),
            format!("crawl-mcp/{ver} ({plat}; agent=cursor)")
        );
    }
}
