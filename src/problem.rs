//! A failure as the caller sees it: the server's reason code or one of the tool's own, the
//! sentence to show, what it cost, and the answer it came in.

use serde_json::{Map, Value, json};

use crate::codes::{self, Exit, Surface};
use crate::wire::{ApiError, Usage};

/// Boxed, so a `Result` carrying one stays one pointer wide.
#[derive(Debug, Clone, Default)]
pub struct Problem(Box<Detail>);

/// What a failure cost the caller.
#[derive(Debug, Clone, Default)]
pub enum Cost {
    /// Nothing that bills was asked: a free command, or a refusal before any page was sent.
    #[default]
    None,
    /// A page was asked for and its failure charged nothing.
    Zero,
    /// A page was read and charged, then the tool failed to deliver it.
    Charged(Usage),
    /// A page was asked for and the answer was lost on the way (504, timeout, broken
    /// connection, Ctrl-C): it may have been charged.
    Unknown,
}

#[derive(Debug, Clone, Default)]
pub struct Detail {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub request_id: Option<String>,
    pub doc_url: Option<String>,
    pub vendor: Option<String>,
    pub retry_after_s: Option<u64>,
    /// The server's answer as it came, for `--json`.
    pub envelope: Option<Value>,
    pub cost: Cost,
    /// The next step when the code that failed knows better than the reason code's own.
    pub next: Option<&'static str>,
}

impl std::ops::Deref for Problem {
    type Target = Detail;

    fn deref(&self) -> &Detail {
        &self.0
    }
}

impl std::ops::DerefMut for Problem {
    fn deref_mut(&mut self) -> &mut Detail {
        &mut self.0
    }
}

impl Problem {
    pub fn local(code: &str, message: impl Into<String>) -> Self {
        Problem(Box::new(Detail {
            code: code.to_owned(),
            message: message.into(),
            retryable: matches!(code, codes::NETWORK_ERROR),
            ..Detail::default()
        }))
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Problem::local(codes::USAGE, message)
    }

    pub fn from_api(error: ApiError, request_id: Option<String>, envelope: Option<Value>) -> Self {
        Problem(Box::new(Detail {
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            request_id,
            doc_url: error.doc_url,
            vendor: error.vendor,
            envelope,
            ..Detail::default()
        }))
    }

    /// Ctrl-C before the answer: a page asked for may have been charged; a free call cost nothing.
    pub fn interrupted(billable: bool) -> Self {
        let message = if billable {
            "Stopped before the answer came back."
        } else {
            "Cancelled."
        };
        Problem::local(codes::INTERRUPTED, message).priced(billable, true)
    }

    /// The cost of a failed call: none for a call that never bills, else zero, or unknown when the
    /// answer may have been lost after the page was read, which is never safe to send again.
    pub fn priced(mut self, billable: bool, lost: bool) -> Self {
        if !billable {
            return self;
        }
        self.cost = if lost {
            self.retryable = false;
            Cost::Unknown
        } else {
            Cost::Zero
        };
        self
    }

    /// This failure came after the page was read and charged.
    pub fn billed(mut self, usage: &Usage, request_id: Option<String>) -> Self {
        self.cost = Cost::Charged(usage.clone());
        self.request_id = request_id;
        self
    }

    /// What the failure cost in credits, when that is known.
    pub fn credits(&self) -> Option<u64> {
        match &self.cost {
            Cost::None | Cost::Zero => Some(0),
            Cost::Charged(usage) => Some(usage.credits),
            Cost::Unknown => None,
        }
    }

    pub fn exit(&self) -> Exit {
        codes::exit_for(&self.code, self.retryable)
    }

    /// `0 credits`, `10 credits`, `unknown (…)`; nothing for a failure of a free call.
    pub fn cost_text(&self) -> Option<String> {
        match &self.cost {
            Cost::None => None,
            Cost::Zero => Some(crate::report::credits(0)),
            Cost::Charged(usage) => Some(crate::report::credits(usage.credits)),
            Cost::Unknown => {
                Some("unknown (a page already read may still have been charged)".to_owned())
            }
        }
    }

    /// What to do next on this surface, or nothing when the failure's own sentence already says it.
    pub fn next_step(&self, surface: Surface) -> String {
        let step = match (self.next, &self.cost) {
            (Some(step), _) => step.to_owned(),
            (None, Cost::Unknown) => codes::uncertain_step(surface).to_owned(),
            (None, _) => codes::next_step(&self.code, self.retryable, &self.message, surface),
        };
        let said = step.trim_end_matches('.').to_lowercase();
        if said.is_empty() || self.message.to_lowercase().contains(&said) {
            String::new()
        } else {
            step
        }
    }

    /// The `--json` document: the server's envelope verbatim, or the same shape for the tool's
    /// own failures, with the URL as typed first when there is one. When a page may have been
    /// charged it says `"cost": null` and that sending it again is not safe.
    pub fn document(&self, url: Option<&str>) -> Value {
        let mut body = self.envelope.clone().unwrap_or_else(|| {
            let mut body = json!({
                "success": false,
                "error": {"code": self.code, "message": self.message, "retryable": self.retryable},
            });
            if let Cost::Charged(usage) = &self.cost {
                body["request_id"] = json!(self.request_id);
                body["usage"] = json!(usage);
            }
            body
        });
        if matches!(self.cost, Cost::Unknown) {
            body["cost"] = Value::Null;
            body["error"]["retryable"] = Value::Bool(false);
        }
        with_url(url, body)
    }
}

pub fn with_url(url: Option<&str>, body: Value) -> Value {
    let Some(url) = url else { return body };
    let mut ordered = Map::new();
    ordered.insert("url".to_owned(), Value::String(url.to_owned()));
    if let Value::Object(fields) = body {
        ordered.extend(fields.into_iter().filter(|(key, _)| key != "url"));
    }
    Value::Object(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(credits: u64) -> Usage {
        Usage {
            credits,
            remaining: 90,
        }
    }

    #[test]
    fn a_local_failure_has_the_api_shape_with_the_url_first() {
        let problem = Problem::local(codes::NO_API_KEY, "No API key.");

        let document = problem.document(Some("example.com"));

        assert_eq!(
            serde_json::to_string(&document).unwrap(),
            r#"{"url":"example.com","success":false,"error":{"code":"NO_API_KEY","message":"No API key.","retryable":false}}"#
        );
        assert_eq!(problem.exit(), Exit::Auth);
    }

    #[test]
    fn a_server_failure_is_printed_verbatim_after_the_url() {
        let envelope = json!({"success": false, "request_id": "req_1", "error": {"code": "BLOCKED", "message": "m", "retryable": true, "vendor": "cloudflare"}});
        let error: ApiError = serde_json::from_value(envelope["error"].clone()).unwrap();
        let problem = Problem::from_api(error, Some("req_1".into()), Some(envelope));

        let text = serde_json::to_string(&problem.document(Some("x.com"))).unwrap();

        assert!(
            text.starts_with(r#"{"url":"x.com","success":false,"request_id":"req_1""#),
            "{text}"
        );
        assert_eq!(problem.exit(), Exit::Later);
    }

    #[test]
    fn a_page_charged_then_not_delivered_says_what_it_cost() {
        let problem = Problem::usage("disk full").billed(&usage(10), Some("req_9".into()));

        let document = problem.document(None);

        assert_eq!(problem.credits(), Some(10));
        assert_eq!(problem.cost_text().as_deref(), Some("10 credits"));
        assert_eq!(document["usage"]["credits"], 10);
        assert_eq!(document["request_id"], "req_9");
        assert!(document.get("cost").is_none());
    }

    #[test]
    fn each_cost_reads_as_it_is_and_a_free_call_names_none() {
        let free = Problem::local(codes::NETWORK_ERROR, "down").priced(false, true);
        let zero = Problem::local("NOT_FOUND", "gone").priced(true, false);
        let lost = Problem::local(codes::NETWORK_ERROR, "504").priced(true, true);

        assert_eq!(free.cost_text(), None);
        assert_eq!(
            (free.credits(), zero.credits(), lost.credits()),
            (Some(0), Some(0), None)
        );
        assert!(free.retryable);
        assert_eq!(zero.cost_text().as_deref(), Some("0 credits"));
        assert!(
            lost.cost_text()
                .unwrap()
                .starts_with("unknown (a page already read")
        );
        assert!(!lost.retryable);
        assert_eq!(lost.document(None)["cost"], Value::Null);
        assert!(lost.document(None).get("cost").is_some());
        assert!(zero.document(None).get("cost").is_none());
    }

    #[test]
    fn ctrl_c_is_unknown_only_for_a_call_that_bills() {
        let page = Problem::interrupted(true);
        let login = Problem::interrupted(false);

        assert_eq!(
            (page.exit(), login.exit()),
            (Exit::Interrupted, Exit::Interrupted)
        );
        assert!(matches!(page.cost, Cost::Unknown));
        assert!(matches!(login.cost, Cost::None));
        assert!(!login.message.contains("charged"));
    }

    #[test]
    fn a_next_step_the_sentence_already_gives_is_not_repeated() {
        let blocked = Problem::local(
            "BLOCKED",
            "The site asks to pay (HTTP 402); retrying will not help.",
        );
        let no_key = Problem::local(
            codes::NO_API_KEY,
            "No API key: run `crawl login`, or set CRAWLAPI_API_KEY.",
        );
        let mut told = Problem::local(
            "UNAUTHORIZED",
            "The sign-in code expired; run `crawl login` again.",
        );
        told.next = Some("Run `crawl login` again.");

        assert_eq!(blocked.next_step(Surface::Cli), "");
        assert_eq!(no_key.next_step(Surface::Cli), "");
        assert_eq!(told.next_step(Surface::Cli), "");
        assert_eq!(
            Problem::local("NOT_FOUND", "m").next_step(Surface::Cli),
            "Retrying will not help."
        );
    }

    #[test]
    fn a_lost_answer_says_how_to_check_before_paying_twice_on_each_surface() {
        let lost = Problem::local(codes::NETWORK_ERROR, "No answer.").priced(true, true);

        assert!(lost.next_step(Surface::Cli).contains("crawl requests"));
        let mcp = lost.next_step(Surface::Mcp);
        assert!(
            mcp.contains("`account`") && !mcp.contains("crawl "),
            "{mcp}"
        );
    }

    #[test]
    fn a_network_failure_is_retryable() {
        assert!(Problem::local(codes::NETWORK_ERROR, "down").retryable);
        assert_eq!(Problem::usage("bad").exit(), Exit::Usage);
    }
}
