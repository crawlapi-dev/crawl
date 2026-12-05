//! Every reason code the tool can meet, mapped to the exit code a caller branches on.

use std::process::ExitCode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Ok = 0,
    Bug = 1,
    Usage = 2,
    Auth = 3,
    Credits = 4,
    Final = 5,
    Later = 6,
    Service = 7,
    Partial = 8,
    Interrupted = 130,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit as u8)
    }
}

/// The codes `POST /v1/scrape` and the account routes answer (`api_schema.HTTP_STATUS`).
pub const SERVER_CODES: [&str; 20] = [
    "INVALID_REQUEST",
    "UNSAFE_URL",
    "UNAUTHORIZED",
    ACCOUNT_SUSPENDED,
    "INSUFFICIENT_CREDITS",
    "ROUTE_NOT_FOUND",
    "METHOD_NOT_ALLOWED",
    "RATE_LIMITED",
    "HOST_NOT_FOUND",
    "NOT_FOUND",
    "GONE",
    "LOGIN_REQUIRED",
    "UNSUPPORTED_CONTENT",
    "SCANNED_PDF",
    "BLOCKED",
    "NO_CONTENT",
    "TARGET_ERROR",
    "TIMEOUT",
    "ENGINE_FAILED",
    "INTERNAL",
];

pub const NO_API_KEY: &str = "NO_API_KEY";
pub const NETWORK_ERROR: &str = "NETWORK_ERROR";
pub const BUDGET_REACHED: &str = "BUDGET_REACHED";
pub const INTERRUPTED: &str = "INTERRUPTED";
pub const CLI_ERROR: &str = "CLI_ERROR";
pub const FORBIDDEN: &str = "FORBIDDEN";
pub const ACCOUNT_SUSPENDED: &str = "ACCOUNT_SUSPENDED";
pub const KEY_LIMIT: &str = "KEY_LIMIT";
pub const USAGE: &str = "USAGE";

pub fn exit_for(code: &str, retryable: bool) -> Exit {
    match code {
        CLI_ERROR => Exit::Bug,
        USAGE | "INVALID_REQUEST" | "ROUTE_NOT_FOUND" | "METHOD_NOT_ALLOWED" => Exit::Usage,
        NO_API_KEY | "UNAUTHORIZED" | FORBIDDEN | ACCOUNT_SUSPENDED | KEY_LIMIT => Exit::Auth,
        "INSUFFICIENT_CREDITS" | BUDGET_REACHED => Exit::Credits,
        "NOT_FOUND"
        | "GONE"
        | "HOST_NOT_FOUND"
        | "LOGIN_REQUIRED"
        | "UNSUPPORTED_CONTENT"
        | "SCANNED_PDF"
        | "UNSAFE_URL" => Exit::Final,
        "BLOCKED" | "NO_CONTENT" | "TARGET_ERROR" | "TIMEOUT" if !retryable => Exit::Final,
        "BLOCKED" | "NO_CONTENT" | "TARGET_ERROR" | "TIMEOUT" => Exit::Later,
        "RATE_LIMITED" | "ENGINE_FAILED" | "INTERNAL" | NETWORK_ERROR => Exit::Service,
        INTERRUPTED => Exit::Interrupted,
        _ if retryable => Exit::Service,
        _ => Exit::Final,
    }
}

/// Each exit code, what it means and what to do about it: `crawl help exit-codes`, the agent
/// skill (pinned by its test) and every failure's next step read it.
pub const EXITS: [(Exit, &str, &str); 10] = [
    (Exit::Ok, "ok", "Use the output."),
    (
        Exit::Bug,
        "a bug in crawl",
        "This is a bug in crawl; please report it.",
    ),
    (
        Exit::Usage,
        "the command is wrong",
        "Fix the command and run it again.",
    ),
    (
        Exit::Auth,
        "not signed in, or the key was refused",
        "Run `crawl login`, or set CRAWLAPI_API_KEY.",
    ),
    (
        Exit::Credits,
        "out of credits, or --max-credits reached",
        "Top up with `crawl billing packs`, or raise --max-credits.",
    ),
    (
        Exit::Final,
        "the page failed for good: not found, gone, sign-in only, unsupported",
        "Retrying will not help.",
    ),
    (
        Exit::Later,
        "the page failed for now: blocked, empty or too slow",
        "This can work later; retrying right away will not help.",
    ),
    (
        Exit::Service,
        "network or service trouble",
        "Retry with backoff.",
    ),
    (
        Exit::Partial,
        "some of several pages failed",
        "Read each page's result; rerun the same command to retry the ones that failed.",
    ),
    (
        Exit::Interrupted,
        "stopped by Ctrl-C",
        "Rerun the same command to resume.",
    ),
];

/// Who reads a failure: a person or script at the command line, a model through local `crawl mcp`,
/// or a model through the remote HTTP MCP server (where OAuth handles login at the transport layer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    Cli,
    Mcp,
    McpRemote,
}

/// What a caller should do next, after the failure's own sentence. A wrong command's sentence
/// says what is wrong, so it has none.
pub fn next_step(code: &str, retryable: bool, message: &str, surface: Surface) -> String {
    let exit = exit_for(code, retryable);
    let step = match (code, surface) {
        _ if exit == Exit::Usage => "",
        ("NO_CONTENT", Surface::Cli) if message.contains("format=markdown") => {
            "Retry with -f markdown to read the page's text."
        }
        ("NO_CONTENT", Surface::Mcp | Surface::McpRemote)
            if message.contains("format=markdown") =>
        {
            "Retry with format=\"markdown\" to read the page's text."
        }
        ("INSUFFICIENT_CREDITS", Surface::Cli) => {
            "Top up with `crawl billing packs` (needs `crawl login`)."
        }
        ("INSUFFICIENT_CREDITS", Surface::Mcp | Surface::McpRemote) => {
            "Ask the user to top up their credits."
        }
        (BUDGET_REACHED, Surface::Cli) => "Raise --max-credits to allow more spend.",
        (BUDGET_REACHED, Surface::Mcp | Surface::McpRemote) => {
            "Raise max_credits to allow more spend."
        }
        (KEY_LIMIT, Surface::Cli) => {
            "Revoke an unused key with `crawl keys revoke <prefix>` or at https://app.crawlapi.dev/keys, then try again."
        }
        (KEY_LIMIT, Surface::Mcp | Surface::McpRemote) => {
            "Ask the user to revoke an unused key at https://app.crawlapi.dev/keys, then retry."
        }
        (FORBIDDEN, Surface::Cli) => "Run `crawl login` to authorize this machine.",
        (FORBIDDEN, Surface::Mcp) => "Call `login` to authorize this machine.",
        (FORBIDDEN, Surface::McpRemote) => "Re-authenticate your MCP connection and retry.",
        (INTERRUPTED, Surface::Mcp | Surface::McpRemote) => "Retry the call if still needed.",
        (ACCOUNT_SUSPENDED, Surface::Cli) => {
            "Contact support@crawlapi.dev to resolve the account suspension."
        }
        (ACCOUNT_SUSPENDED, Surface::Mcp | Surface::McpRemote) => {
            "Ask the user to contact support@crawlapi.dev about the account suspension."
        }
        (_, Surface::Mcp) if exit == Exit::Auth => {
            "Call `login` to get a browser approval link for the user (or ask them to set CRAWLAPI_API_KEY)."
        }
        (_, Surface::McpRemote) if exit == Exit::Auth => {
            "Re-authenticate your MCP connection and retry."
        }
        _ => EXITS
            .iter()
            .find(|(each, _, _)| *each == exit)
            .map_or("", |(_, _, action)| action),
    };
    step.to_owned()
}

/// What to do when a page may have been charged and its answer was lost.
pub fn uncertain_step(surface: Surface) -> &'static str {
    match surface {
        Surface::Cli => "Check `crawl requests` before retrying so you do not pay twice.",
        Surface::Mcp | Surface::McpRemote => {
            "Call `account` before retrying so you do not pay twice."
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_server_code_has_its_documented_class() {
        let expected = [
            ("INVALID_REQUEST", Exit::Usage),
            ("UNSAFE_URL", Exit::Final),
            ("UNAUTHORIZED", Exit::Auth),
            (ACCOUNT_SUSPENDED, Exit::Auth),
            ("INSUFFICIENT_CREDITS", Exit::Credits),
            ("ROUTE_NOT_FOUND", Exit::Usage),
            ("METHOD_NOT_ALLOWED", Exit::Usage),
            ("RATE_LIMITED", Exit::Service),
            ("HOST_NOT_FOUND", Exit::Final),
            ("NOT_FOUND", Exit::Final),
            ("GONE", Exit::Final),
            ("LOGIN_REQUIRED", Exit::Final),
            ("UNSUPPORTED_CONTENT", Exit::Final),
            ("SCANNED_PDF", Exit::Final),
            ("BLOCKED", Exit::Later),
            ("NO_CONTENT", Exit::Later),
            ("TARGET_ERROR", Exit::Later),
            ("TIMEOUT", Exit::Later),
            ("ENGINE_FAILED", Exit::Service),
            ("INTERNAL", Exit::Service),
        ];
        assert_eq!(expected.map(|(code, _)| code), SERVER_CODES);
        for (code, exit) in expected {
            let retryable = matches!(exit, Exit::Later | Exit::Service);
            assert_eq!(exit_for(code, retryable), exit, "{code}");
        }
    }

    #[test]
    fn a_blocked_page_that_will_never_open_is_final() {
        for code in ["BLOCKED", "NO_CONTENT", "TARGET_ERROR", "TIMEOUT"] {
            assert_eq!(exit_for(code, false), Exit::Final, "{code}");
            assert_eq!(exit_for(code, true), Exit::Later, "{code}");
        }
    }

    #[test]
    fn the_tool_and_control_codes_have_their_classes() {
        for (code, exit) in [
            (NO_API_KEY, Exit::Auth),
            (FORBIDDEN, Exit::Auth),
            (KEY_LIMIT, Exit::Auth),
            (BUDGET_REACHED, Exit::Credits),
            (NETWORK_ERROR, Exit::Service),
            (INTERRUPTED, Exit::Interrupted),
            (CLI_ERROR, Exit::Bug),
            (USAGE, Exit::Usage),
        ] {
            assert_eq!(exit_for(code, false), exit, "{code}");
        }
    }

    #[test]
    fn an_unknown_future_code_follows_its_retryable_flag() {
        assert_eq!(exit_for("SOMETHING_NEW", true), Exit::Service);
        assert_eq!(exit_for("SOMETHING_NEW", false), Exit::Final);
    }

    #[test]
    fn each_surface_is_told_only_what_it_can_do() {
        let step = |code: &str, surface| next_step(code, false, "m", surface);

        let credits = step("INSUFFICIENT_CREDITS", Surface::Cli);
        assert!(credits.contains("crawl billing packs"), "{credits}");
        assert!(!credits.contains("--max-credits"), "{credits}");
        let budget = step(BUDGET_REACHED, Surface::Cli);
        assert!(budget.contains("--max-credits") && !budget.contains("billing"));
        assert!(step(KEY_LIMIT, Surface::Cli).contains("crawl keys revoke <prefix>"));
        assert_eq!(
            step(KEY_LIMIT, Surface::Mcp),
            "Ask the user to revoke an unused key at https://app.crawlapi.dev/keys, then retry."
        );
        assert_eq!(
            step(FORBIDDEN, Surface::Cli),
            "Run `crawl login` to authorize this machine."
        );
        assert_eq!(
            step(FORBIDDEN, Surface::Mcp),
            "Call `login` to authorize this machine."
        );
        assert_eq!(step(USAGE, Surface::Cli), "");
        for surface in [Surface::Cli, Surface::Mcp] {
            let suspended = step(ACCOUNT_SUSPENDED, surface);
            assert!(suspended.contains("support@crawlapi.dev"), "{suspended}");
            assert!(!suspended.contains("crawl login"), "{suspended}");
        }
        assert_eq!(step("INVALID_REQUEST", Surface::Mcp), "");
        let markdown = next_step(
            "NO_CONTENT",
            false,
            "no data; format=markdown returns its text.",
            Surface::Cli,
        );
        assert_eq!(markdown, "Retry with -f markdown to read the page's text.");
        let all_codes = SERVER_CODES.into_iter().chain([
            NO_API_KEY,
            NETWORK_ERROR,
            BUDGET_REACHED,
            INTERRUPTED,
            CLI_ERROR,
            FORBIDDEN,
            KEY_LIMIT,
            USAGE,
            "UNKNOWN_FUTURE_CODE",
        ]);
        for code in all_codes {
            for retryable in [false, true] {
                for message in ["m", "format=markdown"] {
                    let told = next_step(code, retryable, message, Surface::Mcp);
                    assert!(
                        !told.contains("crawl ") && !told.contains("--"),
                        "{code} (retryable={retryable}, message={message}): {told}"
                    );
                    let remote = next_step(code, retryable, message, Surface::McpRemote);
                    assert!(
                        !remote.contains("crawl ")
                            && !remote.contains("--")
                            && !remote.contains("`login`"),
                        "remote {code} (retryable={retryable}, message={message}): {remote}"
                    );
                }
            }
        }
    }

    #[test]
    fn every_exit_code_is_explained_once() {
        let mut explained: Vec<u8> = EXITS.iter().map(|(exit, _, _)| *exit as u8).collect();
        explained.dedup();
        assert_eq!(explained, [0, 1, 2, 3, 4, 5, 6, 7, 8, 130]);
    }

    #[test]
    fn exit_numbers_are_the_published_ones() {
        let numbers = [
            Exit::Ok,
            Exit::Bug,
            Exit::Usage,
            Exit::Auth,
            Exit::Credits,
            Exit::Final,
            Exit::Later,
            Exit::Service,
            Exit::Partial,
            Exit::Interrupted,
        ]
        .map(|exit| exit as u8);
        assert_eq!(numbers, [0, 1, 2, 3, 4, 5, 6, 7, 8, 130]);
    }
}
