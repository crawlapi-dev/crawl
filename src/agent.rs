//! Which AI agent, if any, runs this process: environment variables only, never a process scan.

const MAX_NAME_CHARS: usize = 32;

pub fn detect() -> Option<String> {
    let vars: Vec<(String, String)> = std::env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    detect_in(&vars)
}

pub fn detect_in(vars: &[(String, String)]) -> Option<String> {
    let value = |name: &str| {
        vars.iter()
            .find(|(key, value)| key == name && !value.trim().is_empty())
            .map(|(_, value)| value.as_str())
    };
    let prefixed = |prefix: &str| vars.iter().any(|(key, _)| key.starts_with(prefix));
    if let Some(named) = value("AI_AGENT").and_then(normalized) {
        return Some(named);
    }
    let found = if value("CLAUDECODE").is_some() {
        "claude-code"
    } else if prefixed("CODEX_") {
        "codex"
    } else if value("GEMINI_CLI").is_some() {
        "gemini-cli"
    } else if value("CURSOR_AGENT").is_some() || value("CURSOR_TRACE_ID").is_some() {
        "cursor"
    } else if value("OPENCODE").is_some() {
        "opencode"
    } else if prefixed("AMP_") {
        "amp"
    } else if prefixed("CLINE_") {
        "cline"
    } else if prefixed("COPILOT_") {
        "copilot"
    } else if value("TERM_PROGRAM").is_some_and(|term| term.eq_ignore_ascii_case("kiro")) {
        "kiro"
    } else if value("PATH").is_some_and(|path| path.contains("/.pi/agent")) {
        "pi"
    } else {
        return None;
    };
    Some(found.to_owned())
}

/// The name as the api's request log accepts it: `[a-z0-9@._-]`, at most 32 characters.
pub fn normalized(raw: &str) -> Option<String> {
    let name: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|ch| if ch.is_whitespace() { '-' } else { ch })
        .filter(|ch| ch.is_ascii_alphanumeric() || "@._-".contains(*ch))
        .take(MAX_NAME_CHARS)
        .collect();
    (!name.is_empty()).then_some(name)
}

#[cfg(feature = "remote")]
pub fn from_oauth_client_name(raw: &str) -> Option<String> {
    let norm = normalized(raw)?;
    if matches!(norm.as_str(), "mcp-client" | "rmcp" | "unknown") {
        return None;
    }
    Some(norm)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pairs: &[(&str, &str)]) -> Option<String> {
        let vars: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        detect_in(&vars)
    }

    #[test]
    fn each_agent_is_named_by_its_own_variable() {
        let cases = [
            (vec![("AI_AGENT", "Claude Code")], "claude-code"),
            (vec![("CLAUDECODE", "1")], "claude-code"),
            (vec![("CODEX_SANDBOX", "seatbelt")], "codex"),
            (vec![("CODEX_HOME", "/x")], "codex"),
            (vec![("GEMINI_CLI", "1")], "gemini-cli"),
            (vec![("CURSOR_AGENT", "1")], "cursor"),
            (vec![("CURSOR_TRACE_ID", "abc")], "cursor"),
            (vec![("OPENCODE", "1")], "opencode"),
            (vec![("AMP_THREAD", "t")], "amp"),
            (vec![("CLINE_ACTIVE", "true")], "cline"),
            (vec![("COPILOT_AGENT", "1")], "copilot"),
            (vec![("TERM_PROGRAM", "kiro")], "kiro"),
            (vec![("PATH", "/usr/bin:/Users/me/.pi/agent/bin")], "pi"),
        ];
        for (vars, name) in cases {
            assert_eq!(with(&vars).as_deref(), Some(name), "{vars:?}");
        }
    }

    #[test]
    fn ai_agent_wins_and_is_cut_to_the_logged_alphabet() {
        assert_eq!(
            with(&[("CLAUDECODE", "1"), ("AI_AGENT", "My Agent/2!")]).as_deref(),
            Some("my-agent2")
        );
        assert_eq!(
            with(&[("AI_AGENT", &"a".repeat(40))]).map(|name| name.len()),
            Some(32)
        );
        assert_eq!(
            with(&[("AI_AGENT", "!!!"), ("OPENCODE", "1")]).as_deref(),
            Some("opencode")
        );
    }

    #[test]
    fn a_plain_terminal_is_no_agent() {
        assert_eq!(
            with(&[("TERM_PROGRAM", "iTerm.app"), ("PATH", "/usr/bin")]),
            None
        );
        assert_eq!(with(&[("CLAUDECODE", " ")]), None);
    }

    #[cfg(feature = "remote")]
    #[test]
    fn an_oauth_client_name_is_a_safe_agent_bucket() {
        assert_eq!(
            from_oauth_client_name("Claude Desktop").as_deref(),
            Some("claude-desktop")
        );
        assert_eq!(from_oauth_client_name("MCP Client"), None);
        assert_eq!(from_oauth_client_name("rmcp"), None);
    }
}
