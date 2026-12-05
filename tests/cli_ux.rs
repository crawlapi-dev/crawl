//! The commands around reading pages, through the real binary: the skill, setup, doctor, the
//! help topics and shell completions.

mod common;

use common::{KEY, Rig, account_limits, stderr_of, stdout_of};
use crawlapi::skill::SKILL;
use serde_json::Value;

fn in_home(rig: &Rig) -> assert_cmd::Command {
    let mut command = rig.crawl();
    command.env("HOME", rig.home.path());
    command
}

#[tokio::test(flavor = "multi_thread")]
async fn the_skill_is_printed_installed_into_each_agent_found_and_removed() {
    let rig = Rig::start().await;
    let home = rig.home.path();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(home.join(".codex/skills")).unwrap();

    let shown = in_home(&rig).args(["skill", "show"]).output().unwrap();
    let shown_json = in_home(&rig)
        .args(["skill", "show", "--json"])
        .output()
        .unwrap();
    let installed = in_home(&rig)
        .args(["skill", "install", "--json"])
        .output()
        .unwrap();
    let linked_text = |agent: &str| {
        std::fs::read_to_string(home.join(agent).join("skills/crawlapi-cli/SKILL.md")).ok()
    };
    let claude = linked_text(".claude");
    let codex = linked_text(".codex");
    let removed = in_home(&rig).args(["skill", "uninstall"]).output().unwrap();

    assert_eq!(stdout_of(&shown), SKILL);
    let document: Value = serde_json::from_slice(&shown_json.stdout).unwrap();
    assert_eq!(
        document,
        serde_json::json!({"name": "crawlapi-cli", "content": SKILL})
    );
    assert_eq!(
        installed.status.code(),
        Some(0),
        "{}",
        stderr_of(&installed)
    );
    let report: Value = serde_json::from_slice(&installed.stdout).unwrap();
    assert_eq!(report["linked"].as_array().unwrap().len(), 2);
    assert_eq!(
        (claude.as_deref(), codex.as_deref()),
        (Some(SKILL), Some(SKILL))
    );
    assert!(!home.join(".cursor").exists());
    assert_eq!(removed.status.code(), Some(0));
    for gone in [
        ".agents/skills/crawlapi-cli",
        ".claude/skills/crawlapi-cli",
        ".codex/skills/crawlapi-cli",
    ] {
        assert!(
            std::fs::symlink_metadata(home.join(gone)).is_err(),
            "{gone}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn setup_installs_the_skill_and_prints_mcp_lines_without_the_key() {
    let rig = Rig::start().await;

    let output = in_home(&rig)
        .env("CRAWLAPI_API_KEY", KEY)
        .arg("setup")
        .output()
        .unwrap();
    let project = in_home(&rig)
        .args(["setup", "--project", "--json"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    let stdout = stdout_of(&output);
    for line in [
        "claude mcp add --transport stdio --scope user crawlapi -- crawl mcp",
        "\n  pi mcp add crawlapi --exposure direct -- crawl mcp\n",
        "\n  opencode mcp add --global crawlapi -- crawl mcp\n",
        "\n  amp mcp add crawlapi -- crawl mcp\n",
        "\n  grok mcp add crawlapi -- crawl mcp\n",
        "\n  gemini mcp add -s user crawlapi crawl mcp\n",
    ] {
        assert!(stdout.contains(line), "{stdout}");
    }
    let clients = &serde_json::from_str::<Value>(&stdout_of(&project)).unwrap()["clients"];
    assert_eq!(
        clients["claude_code"],
        "claude mcp add --transport stdio --scope project crawlapi -- crawl mcp"
    );
    assert_eq!(
        clients["pi"],
        "pi mcp add -l crawlapi --exposure direct -- crawl mcp"
    );
    assert_eq!(
        clients["opencode"],
        "opencode mcp add crawlapi -- crawl mcp"
    );
    assert_eq!(
        clients["amp"],
        "amp mcp add crawlapi --workspace -- crawl mcp"
    );
    assert_eq!(
        clients["grok"],
        "grok mcp add --scope project crawlapi -- crawl mcp"
    );
    assert_eq!(
        clients["gemini"],
        "gemini mcp add -s project crawlapi crawl mcp"
    );
    assert!(
        stdout.contains(r#""command": "crawl", "args": ["mcp"]"#),
        "{stdout}"
    );
    assert!(!stdout.contains(KEY) && !stderr_of(&output).contains(KEY));
    assert!(stderr_of(&output).contains("Signed in."));
    assert!(
        rig.home
            .path()
            .join(".agents/skills/crawlapi-cli/SKILL.md")
            .is_file()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn doctor_passes_with_a_working_key_and_exits_3_without_one() {
    let rig = Rig::start().await;
    account_limits(&rig.server, 100, 5).await;

    let healthy = in_home(&rig)
        .env("CRAWLAPI_API_KEY", KEY)
        .args(["doctor", "--json"])
        .output()
        .unwrap();
    let human = in_home(&rig)
        .env("CRAWLAPI_API_KEY", KEY)
        .arg("doctor")
        .output()
        .unwrap();
    let missing = in_home(&rig).arg("doctor").output().unwrap();
    let missing_json = in_home(&rig).args(["doctor", "--json"]).output().unwrap();
    let unset = in_home(&rig)
        .env("CRAWLAPI_API_URL", "")
        .args(["doctor", "--json"])
        .output()
        .unwrap();

    assert_eq!(healthy.status.code(), Some(0), "{}", stderr_of(&healthy));
    let report: Value = serde_json::from_slice(&healthy.stdout).unwrap();
    assert_eq!(report["ok"], true);
    let names: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| check["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["version", "path", "credentials", "api"]);
    assert!(stdout_of(&human).contains("✓ api"));
    assert!(stdout_of(&human).contains("you@example.com"));
    assert!(!stdout_of(&human).contains(KEY));
    assert_eq!(missing.status.code(), Some(3));
    assert!(stdout_of(&missing).contains("✗ credentials"));
    let signed_out: Value = serde_json::from_slice(&missing_json.stdout).unwrap();
    let checks = signed_out["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 4);
    assert_eq!(
        checks[3],
        serde_json::json!({"name": "api", "status": "skip", "detail": "skipped (no API key)"})
    );
    assert_eq!(unset.status.code(), Some(2));
    let unsettled: Value = serde_json::from_slice(&unset.stdout).unwrap();
    let checks = unsettled["checks"].as_array().unwrap();
    assert_eq!(
        (checks.len(), &checks[2]["name"]),
        (4, &Value::from("settings"))
    );
    assert_eq!(
        checks[3],
        serde_json::json!({"name": "api", "status": "skip", "detail": "skipped (settings invalid)"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn each_help_topic_and_each_command_has_help() {
    let rig = Rig::start().await;
    let help = |words: &[&str]| {
        let output = rig.crawl().arg("help").args(words).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(0),
            "{words:?}: {}",
            stderr_of(&output)
        );
        stdout_of(&output)
    };

    assert!(help(&["exit-codes"]).contains("130"));
    assert!(help(&["environment"]).contains("CRAWLAPI_API_KEY"));
    assert!(help(&["formats"]).contains("--links"));
    assert!(help(&["agents"]).contains("crawl mcp"));
    assert!(help(&["keys", "create"]).contains("Usage: crawl keys create"));
    assert!(help(&[]).contains("crawl <URL>"));
    let unknown = rig.crawl().args(["help", "nope"]).output().unwrap();
    assert_eq!(unknown.status.code(), Some(2));
    assert!(stderr_of(&unknown).contains("exit-codes"));
    assert!(!stderr_of(&unknown).contains("Cost: 0 credits"));
}

#[tokio::test(flavor = "multi_thread")]
async fn skill_install_and_uninstall_never_clobber_custom_skill_files() {
    let rig = Rig::start().await;
    let home = rig.home.path();
    let skill_dir = home.join(".agents/skills/crawlapi-cli");
    std::fs::create_dir_all(&skill_dir).unwrap();
    let skill_file = skill_dir.join("SKILL.md");
    std::fs::write(&skill_file, "my custom skill\n").unwrap();

    let installed = in_home(&rig)
        .args(["skill", "install", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        installed.status.code(),
        Some(0),
        "{}",
        stderr_of(&installed)
    );
    assert_eq!(
        std::fs::read_to_string(&skill_file).unwrap(),
        "my custom skill\n"
    );

    let removed = in_home(&rig).args(["skill", "uninstall"]).output().unwrap();
    assert_eq!(removed.status.code(), Some(0), "{}", stderr_of(&removed));
    assert_eq!(
        std::fs::read_to_string(&skill_file).unwrap(),
        "my custom skill\n"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn completions_are_printed_for_each_shell() {
    let rig = Rig::start().await;
    for shell in ["bash", "zsh", "fish"] {
        let output = rig.crawl().args(["completions", shell]).output().unwrap();

        assert_eq!(output.status.code(), Some(0), "{shell}");
        let script = stdout_of(&output);
        assert!(script.contains("crawl"), "{shell}");
        assert!(script.contains("doctor"), "{shell}");
    }
}
