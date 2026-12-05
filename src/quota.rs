//! The account's room as the api reports it on every answer, in the IETF draft's headers:
//! `RateLimit-Policy: "minute";q=600;w=60, "concurrency";q=50;qu="concurrent-requests"` and
//! `RateLimit: "minute";r=599;t=1, "concurrency";r=49`.

use reqwest::header::HeaderMap;

const POLICY: &str = "ratelimit-policy";
const LIMIT: &str = "ratelimit";
const MINUTE: &str = "minute";
const CONCURRENCY: &str = "concurrency";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RateQuota {
    pub per_minute: Option<u32>,
    pub remaining: Option<u32>,
    pub concurrency: Option<u32>,
}

impl RateQuota {
    pub fn from_headers(headers: &HeaderMap) -> RateQuota {
        let text = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
        };
        RateQuota::parse(text(POLICY), text(LIMIT))
    }

    pub fn parse(policy: &str, limit: &str) -> RateQuota {
        RateQuota {
            per_minute: param(policy, MINUTE, "q"),
            remaining: param(limit, MINUTE, "r"),
            concurrency: param(policy, CONCURRENCY, "q"),
        }
    }
}

/// One numeric parameter of one named item in a structured-field list.
fn param(header: &str, item: &str, key: &str) -> Option<u32> {
    let quoted = format!("\"{item}\"");
    header
        .split(',')
        .map(str::trim)
        .find_map(|member| {
            let mut parts = member.split(';').map(str::trim);
            (parts.next() == Some(quoted.as_str())).then_some(parts)
        })?
        .find_map(|part| part.strip_prefix(key)?.strip_prefix('='))?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_api_headers_read_back_into_their_numbers() {
        let quota = RateQuota::parse(
            r#""minute";q=600;w=60, "concurrency";q=50;qu="concurrent-requests""#,
            r#""minute";r=598;t=1, "concurrency";r=48"#,
        );

        assert_eq!(
            quota,
            RateQuota {
                per_minute: Some(600),
                remaining: Some(598),
                concurrency: Some(50),
            }
        );
    }

    #[test]
    fn a_full_minute_has_no_wait_and_missing_headers_give_nothing() {
        let full = RateQuota::parse("", r#""minute";r=0, "concurrency";r=5"#);

        assert_eq!((full.remaining, full.concurrency), (Some(0), None));
        assert_eq!(RateQuota::parse("", ""), RateQuota::default());
        assert_eq!(RateQuota::parse(r#""minute";q=abc"#, "").per_minute, None);
    }

    #[test]
    fn a_header_map_is_read_case_insensitively() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "RateLimit-Policy",
            r#""minute";q=100;w=60"#.parse().unwrap(),
        );
        headers.insert("RateLimit", r#""minute";r=7"#.parse().unwrap());

        let quota = RateQuota::from_headers(&headers);

        assert_eq!((quota.per_minute, quota.remaining), (Some(100), Some(7)));
    }
}
