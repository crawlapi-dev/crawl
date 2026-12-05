//! `crawl setup`: everything an AI agent needs in one step. It installs the skill, says whether
//! this machine is signed in, detects agent CLIs on PATH, and prints the MCP lines for each
//! client; it never edits another program's settings and never writes a key anywhere.

use std::path::Path;

use serde_json::json;

use crate::args::PageArgs;
use crate::auth::store::{self, KeySource};
use crate::codes::Exit;
use crate::output;
use crate::session::{self, Session};
use crate::skill;

const SERVER: &str = r#"{"mcpServers": {"crawlapi": {"command": "crawl", "args": ["mcp"]}}}"#;
const CODEX: &str = "[mcp_servers.crawlapi]\ncommand = \"crawl\"\nargs = [\"mcp\"]";

pub fn run(session: &Session, project: bool) -> Exit {
    let installed = match skill::base(session, project).and_then(|base| skill::install(&base)) {
        Ok(installed) => installed,
        Err(problem) => return session.fail(None, "install the skill", &problem),
    };
    let source = session
        .settings(&PageArgs::default())
        .ok()
        .and_then(|settings| store::lookup(&settings.dir, &session::env).ok())
        .map(|stored| match stored.source {
            KeySource::Env => "env",
            KeySource::File(_) => "file",
        });
    let detected = detected_clients();
    let (claude, pi, opencode, amp, grok, gemini) = if project {
        (
            "claude mcp add --transport stdio --scope project crawlapi -- crawl mcp",
            "pi mcp add -l crawlapi --exposure direct -- crawl mcp",
            "opencode mcp add crawlapi -- crawl mcp",
            "amp mcp add crawlapi --workspace -- crawl mcp",
            "grok mcp add --scope project crawlapi -- crawl mcp",
            "gemini mcp add -s project crawlapi crawl mcp",
        )
    } else {
        (
            "claude mcp add --transport stdio --scope user crawlapi -- crawl mcp",
            "pi mcp add crawlapi --exposure direct -- crawl mcp",
            "opencode mcp add --global crawlapi -- crawl mcp",
            "amp mcp add crawlapi -- crawl mcp",
            "grok mcp add crawlapi -- crawl mcp",
            "gemini mcp add -s user crawlapi crawl mcp",
        )
    };
    if session.global.json {
        output::json(&json!({
            "skill": installed,
            "signed_in": source.is_some(),
            "key_source": source,
            "detected": detected,
            "mcp": {"command": "crawl", "args": ["mcp"]},
            "clients": {
                "claude_code": claude,
                "codex": "codex mcp add crawlapi -- crawl mcp",
                "pi": pi,
                "opencode": opencode,
                "amp": amp,
                "grok": grok,
                "gemini": gemini,
            },
        }));
        return Exit::Ok;
    }
    skill::tell_installed(session, &installed);
    match source {
        Some(_) => output::note(output::OK, "✓", "Signed in."),
        None => output::note(
            output::WARN,
            "!",
            "Not signed in yet: run `crawl login`, or call the `login` tool inside your agent after connecting MCP.",
        ),
    }
    if !detected.is_empty() {
        output::note(
            output::OK,
            "✓",
            &format!("Detected on PATH: {}", detected.join(", ")),
        );
    }
    let mark = |name: &str| {
        if detected.contains(&name) {
            " (detected)"
        } else {
            ""
        }
    };
    output::answer(&format!(
        "\
MCP: add crawl to each agent you use. No key goes in any config file — agents can also sign in
from chat with the `login` MCP tool.

Claude Code{claude_mark}
  {claude}

Codex{codex_mark}
  codex mcp add crawlapi -- crawl mcp
  or in ~/.codex/config.toml:
{codex}

pi{pi_mark}
  {pi}

OpenCode{opencode_mark}
  {opencode}

Amp{amp_mark}
  {amp}

Grok{grok_mark}
  {grok}

Gemini CLI{gemini_mark}
  {gemini}

Crush (in crushrc)
  mcp add crawlapi --command crawl --args mcp

Claude Desktop (claude_desktop_config.json), Cursor (~/.cursor/mcp.json),
Antigravity (~/.gemini/config/mcp_config.json), Kimi Code (~/.kimi-code/mcp.json),
Windsurf (~/.codeium/windsurf/mcp_config.json):
  {SERVER}

In CI, set CRAWLAPI_API_KEY in the environment the agent runs in; where a client expands
variables, pass it on as \"env\": {{\"CRAWLAPI_API_KEY\": \"${{CRAWLAPI_API_KEY}}\"}}. Never paste
the key itself into a config file.
",
        claude_mark = mark("claude"),
        codex_mark = mark("codex"),
        pi_mark = mark("pi"),
        opencode_mark = mark("opencode"),
        amp_mark = mark("amp"),
        grok_mark = mark("grok"),
        gemini_mark = mark("gemini"),
        codex = indent(CODEX),
    ));
    Exit::Ok
}

fn detected_clients() -> Vec<&'static str> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    let dirs: Vec<_> = std::env::split_paths(&path).collect();
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    ["claude", "codex", "pi", "opencode", "amp", "grok", "gemini"]
        .into_iter()
        .filter(|name| {
            let file = format!("{name}{suffix}");
            dirs.iter().any(|dir| Path::new(dir).join(&file).is_file())
        })
        .collect()
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}
