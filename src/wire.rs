//! The shapes the api and app put on the wire, as far as the tool reads them: the api's are
//! published in `https://docs.crawlapi.dev/openapi.json`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Hash,
    clap::ValueEnum,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    #[default]
    Markdown,
    Json,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Format::Markdown => "md",
            Format::Json => "json",
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ScrapeRequest<'a> {
    pub url: &'a str,
    pub format: Format,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<&'a Value>,
}

/// The part of every api answer, success or failure, that says which it is.
#[derive(Debug, Deserialize)]
pub struct Head {
    pub success: bool,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub error: Option<ApiError>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    #[serde(default)]
    pub doc_url: Option<String>,
    #[serde(default)]
    pub vendor: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PageEnvelope {
    pub success: bool,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub error: Option<ApiError>,
    #[serde(default)]
    pub data: Option<ScrapeData>,
    #[serde(default)]
    pub usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
pub struct Scraped {
    pub data: ScrapeData,
    pub usage: Usage,
}

#[derive(Debug, Deserialize)]
pub struct ScrapeData {
    pub metadata: Metadata,
    #[serde(default)]
    pub links: Vec<String>,
    #[serde(default)]
    pub markdown: Option<String>,
    #[serde(default)]
    pub json: Option<Value>,
}

impl ScrapeData {
    /// The page as the format asked for it, its markdown or its data as JSON, ending in a newline
    /// unless it is empty, so whatever is printed after it starts on a line of its own.
    pub fn text(&self, format: Format, pretty: bool) -> String {
        self.text_for(format, pretty, false)
    }

    pub fn text_for(&self, format: Format, pretty: bool, prefer_extracted: bool) -> String {
        match format {
            Format::Markdown => {
                let mut text = self.markdown.clone().unwrap_or_default();
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text
            }
            Format::Json => {
                let chosen = if prefer_extracted {
                    self.json
                        .as_ref()
                        .and_then(|v| v.get("extracted"))
                        .or(self.json.as_ref())
                } else {
                    self.json.as_ref()
                };
                let mut text = match chosen {
                    Some(value) if pretty => serde_json::to_string_pretty(value),
                    Some(value) => serde_json::to_string(value),
                    None if pretty => serde_json::to_string_pretty(&Value::Null),
                    None => serde_json::to_string(&Value::Null),
                }
                .expect("a JSON value always serializes");
                text.push('\n');
                text
            }
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct Metadata {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub final_url: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub login_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub credits: u64,
    pub remaining: u64,
}

#[derive(Debug, Deserialize)]
pub struct AccountBody {
    pub data: Account,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub email: String,
    pub credits: AccountCredits,
    pub limits: AccountLimits,
    pub key: AccountKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountCredits {
    pub balance: u64,
    pub held: u64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AccountLimits {
    pub rate_limit_per_min: u32,
    pub max_concurrency: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountKey {
    pub id: String,
    pub prefix: String,
    pub name: String,
    pub scope: String,
}

#[derive(Debug, Deserialize)]
pub struct Revoked {
    pub revoked: bool,
}

/// The app's refusal: `{"error": "<code>", "request_id": "…"}`.
#[derive(Debug, Deserialize)]
pub struct AppFailure {
    pub error: String,
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeviceRequest<'a> {
    pub client: &'a str,
    pub host: &'a str,
    pub platform: &'a str,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceGrant {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Serialize)]
pub struct TokenRequest<'a> {
    pub device_code: &'a str,
}

#[derive(Debug, Deserialize)]
pub struct TokenAnswer {
    pub api_key: String,
    pub prefix: String,
    pub scope: String,
    pub email: String,
}

#[derive(Debug, Deserialize)]
pub struct KeyList {
    pub keys: Vec<ApiKey>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiKey {
    pub id: String,
    pub prefix: String,
    pub name: String,
    pub scope: String,
    pub active: bool,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateKey<'a> {
    pub name: &'a str,
    pub description: &'a str,
}

#[derive(Debug, Deserialize)]
pub struct CreatedKey {
    pub key: String,
    pub prefix: String,
    pub name: String,
    pub scope: String,
}

#[derive(Debug, Deserialize)]
pub struct Tally {
    pub requests: u64,
    pub successes: u64,
    pub failures: u64,
    pub credits: u64,
}

#[derive(Debug, Deserialize)]
pub struct DailyUsage {
    pub days: Vec<DayUsage>,
}

#[derive(Debug, Deserialize)]
pub struct DayUsage {
    pub day: String,
    #[serde(flatten)]
    pub tally: Tally,
}

#[derive(Debug, Deserialize)]
pub struct DomainUsage {
    pub domains: Vec<DomainTally>,
}

#[derive(Debug, Deserialize)]
pub struct DomainTally {
    pub domain: String,
    #[serde(flatten)]
    pub tally: Tally,
}

#[derive(Debug, Deserialize)]
pub struct RecentRequests {
    pub requests: Vec<RecentRequest>,
}

#[derive(Debug, Deserialize)]
pub struct RecentRequest {
    pub request_id: String,
    pub created_at: String,
    pub domain: String,
    pub code: String,
    pub credits: u64,
    pub ms: u64,
}

#[derive(Debug, Deserialize)]
pub struct Packs {
    pub packs: Vec<Pack>,
}

#[derive(Debug, Deserialize)]
pub struct Pack {
    pub id: String,
    pub name: String,
    pub price_cents: u64,
    pub currency: String,
    pub credits: u64,
    pub rate_limit_per_min: u32,
    pub max_concurrency: u32,
    pub featured: bool,
}

#[derive(Debug, Deserialize)]
pub struct Purchases {
    pub purchases: Vec<Purchase>,
}

#[derive(Debug, Deserialize)]
pub struct Purchase {
    pub id: String,
    pub pack_id: String,
    pub status: String,
    pub price_cents: u64,
    pub currency: String,
    pub credits: u64,
    pub refunded_credits: u64,
    pub disputed_credits: u64,
    pub created_at: String,
}

#[derive(Debug, Deserialize)]
pub struct AutoTopUp {
    pub enabled: bool,
    pub pack_id: Option<String>,
    pub threshold_credits: Option<u64>,
    pub monthly_cap_cents: Option<u64>,
    pub stopped: Option<String>,
    pub card: Option<Card>,
    pub spent_cents: u64,
}

#[derive(Debug, Deserialize)]
pub struct Card {
    pub brand: Option<String>,
    pub last4: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CheckoutRequest<'a> {
    pub pack_id: &'a str,
}

#[derive(Debug, Deserialize)]
pub struct Checkout {
    pub url: String,
}
