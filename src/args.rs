//! The command line: `crawl <URL>` reads a page; a known word runs that command instead.
//!
//! Over 400 lines with reason: one declaration per command and flag, and the parse rules and tests
//! that read the whole grammar; no seam splits a command line in two.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::config::parse_timeout;
use crate::problem::Problem;
use crate::wire::Format;

const ABOUT: &str = "crawl — web scraping CLI & MCP server for AI agents (markdown, JSON, schema)";

const EXAMPLES: &str = "\
Examples:
  crawl example.com                       markdown to stdout
  crawl news.ycombinator.com -f json      the page's data (JSON-LD, tables, product…)
  crawl example.com --schema product.json extract fields matching a JSON Schema file
  crawl example.com --json | jq .usage    full result with credits and request id
  crawl -i urls.txt -o pages/             many pages to files; rerun to resume
  cat urls.txt | crawl -i - --json        stream one JSON result per line
  crawl site docs.example.com -o docs/    a site's pages, following its links
  crawl login                             sign in from the browser
  crawl setup                             teach AI agents to use crawl (skill and MCP)
  crawl upgrade                           upgrade crawl using the same install method";

const FOOTER: &str = "\
Exit codes: 0 ok · 1 bug · 2 usage · 3 auth · 4 credits · 5 page failed (final)
            6 page failed (try later) · 7 network/service · 8 some failed · 130 interrupted
Failed pages cost 0 credits.  Docs: https://docs.crawlapi.dev/cli";

#[derive(Parser, Debug)]
#[command(
    name = "crawl",
    version,
    about = ABOUT,
    before_help = EXAMPLES,
    after_help = FOOTER,
    help_template = "{about}\n\n{before-help}{usage-heading} {usage}\n\n{all-args}{after-help}",
    override_usage = "crawl <URL>... [OPTIONS]\n       crawl <COMMAND>",
    disable_help_subcommand = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,

    /// The pages to read: example.com or https://example.com/path
    pub urls: Vec<String>,

    #[command(flatten)]
    pub read: ReadArgs,

    #[command(flatten)]
    pub global: Global,
}

#[derive(Args, Debug, Clone, Default)]
pub struct Global {
    /// Print the answer as JSON on stdout (one line per page for batch/site), success or failure
    #[arg(long, global = true, overrides_with = "json")]
    pub json: bool,

    /// No receipt or progress on stderr; errors still print
    #[arg(short, long, global = true, overrides_with = "quiet")]
    pub quiet: bool,

    /// No color (same as NO_COLOR=1)
    #[arg(long, global = true, overrides_with = "no_color")]
    pub no_color: bool,
}

#[derive(Args, Debug, Clone, Default)]
pub struct PageArgs {
    /// What to get from the page: readable markdown, or the page's data
    #[arg(short, long, value_enum)]
    pub format: Option<Format>,

    /// The whole request's deadline, 1s–60s: 30s, 45000ms, 1m, or seconds [default: 30s]
    #[arg(short, long, value_parser = parse_timeout, value_name = "DURATION")]
    pub timeout: Option<u32>,

    /// Extract fields matching this JSON Schema file (implies -f json)
    #[arg(long, value_name = "FILE")]
    pub schema: Option<PathBuf>,
}

const MAX_SCHEMA_BYTES: usize = 16 * 1024;
const MAX_SCHEMA_FILE_READ_BYTES: u64 = 64 * 1024;

/// Validate and load `--schema <FILE>` before any API call; implies `Format::Json`.
pub fn load_schema(
    page: &PageArgs,
) -> Result<(Option<Format>, Option<serde_json::Value>), Problem> {
    let Some(path) = page.schema.as_deref() else {
        return Ok((page.format, None));
    };
    if page.format == Some(Format::Markdown) {
        return Err(Problem::usage("--schema requires --format json."));
    }
    let meta = std::fs::metadata(path)
        .map_err(|error| Problem::usage(format!("cannot read {}: {error}", path.display())))?;
    if meta.is_dir() {
        return Err(Problem::usage(format!(
            "{} is a directory; --schema needs a JSON file.",
            path.display()
        )));
    }
    if meta.len() > MAX_SCHEMA_FILE_READ_BYTES {
        return Err(Problem::usage(format!(
            "{} is larger than {} KiB.",
            path.display(),
            MAX_SCHEMA_FILE_READ_BYTES / 1024
        )));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| Problem::usage(format!("cannot read {}: {error}", path.display())))?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_SCHEMA_FILE_READ_BYTES + 1),
        &mut bytes,
    )
    .map_err(|error| Problem::usage(format!("cannot read {}: {error}", path.display())))?;
    if bytes.len() as u64 > MAX_SCHEMA_FILE_READ_BYTES {
        return Err(Problem::usage(format!(
            "{} is larger than {} KiB.",
            path.display(),
            MAX_SCHEMA_FILE_READ_BYTES / 1024
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        Problem::usage(format!("{} is not valid JSON: {error}", path.display()))
    })?;
    if !value.is_object() {
        return Err(Problem::usage(format!(
            "{} must contain a JSON Schema object.",
            path.display()
        )));
    }
    let compact_len = serde_json::to_vec(&value).map(|raw| raw.len()).unwrap_or(0);
    if compact_len > MAX_SCHEMA_BYTES {
        return Err(Problem::usage(format!(
            "{} is larger than {} KiB.",
            path.display(),
            MAX_SCHEMA_BYTES / 1024
        )));
    }
    Ok((Some(Format::Json), Some(value)))
}

#[derive(Args, Debug, Clone, Default)]
pub struct SpendArgs {
    /// Start no page once N credits are spent; the last page may go over by its own price
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub max_credits: Option<u64>,

    /// Pages read at once, at most your account's limit [default: your account's limit]
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    pub concurrency: Option<u32>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ReadArgs {
    #[command(flatten)]
    pub page: PageArgs,

    /// One page: write it to this file. Several: write them into this folder
    #[arg(short, long, value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Read the URLs from a file, or from stdin with `-`, one per line
    #[arg(short, long, value_name = "FILE|-")]
    pub input: Option<String>,

    /// Print the page's links, one per line, instead of its text
    #[arg(long)]
    pub links: bool,

    #[command(flatten)]
    pub spend: SpendArgs,
}

#[derive(Args, Debug, Clone)]
pub struct SiteArgs {
    /// Where the crawl starts; only pages on this host are read
    pub url: String,

    #[command(flatten)]
    pub page: PageArgs,

    /// Write the pages into this folder; rerun the same command to resume
    #[arg(short, long, value_name = "FOLDER")]
    pub output: Option<PathBuf>,

    /// Pages to read at most
    #[arg(long, value_name = "N", default_value_t = 25, value_parser = clap::value_parser!(u32).range(1..))]
    pub max_pages: u32,

    /// Links to follow from the start page at most
    #[arg(long, value_name = "N", default_value_t = 2)]
    pub max_depth: u32,

    /// Read only paths matching this glob (`*` within a segment, `**` across): /blog/**
    #[arg(long, value_name = "GLOB")]
    pub include: Vec<String>,

    /// Never read paths matching this glob
    #[arg(long, value_name = "GLOB")]
    pub exclude: Vec<String>,

    #[command(flatten)]
    pub spend: SpendArgs,
}

#[derive(Args, Debug, Clone)]
pub struct RangeArgs {
    /// The last N days, today included (UTC)
    #[arg(long, value_name = "N", default_value_t = 7, value_parser = clap::value_parser!(u32).range(1..=i64::from(crate::usage::MAX_USAGE_DAYS)), conflicts_with_all = ["from", "to"])]
    pub days: u32,

    /// First day, YYYY-MM-DD (with --to)
    #[arg(long, value_name = "DATE", requires = "to")]
    pub from: Option<String>,

    /// Last day, YYYY-MM-DD (with --from)
    #[arg(long, value_name = "DATE", requires = "from")]
    pub to: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Read pages (the same as `crawl <URL>...`)
    Scrape {
        /// The pages to read
        #[arg(required_unless_present = "input")]
        urls: Vec<String>,
        #[command(flatten)]
        read: ReadArgs,
    },
    /// Read a site: the start page, then the pages it links to on the same host
    Site(SiteArgs),
    /// Sign in from the browser, or store a key piped on stdin
    Login {
        /// Read the key from stdin instead (pipe it; never type it)
        #[arg(long, conflicts_with = "no_wait")]
        key_stdin: bool,
        /// Print the link instead of opening the browser
        #[arg(long)]
        no_browser: bool,
        /// Start or finish browser sign-in without blocking (for AI agents and scripts)
        #[arg(long)]
        no_wait: bool,
    },
    /// Revoke this machine's key and forget it
    Logout,
    /// Balance, limits, and the key in use
    Account,
    /// List, create and revoke API keys
    #[command(subcommand)]
    Keys(KeysCommand),
    /// Requests, successes, failures and credits a day (or a domain)
    Usage {
        #[command(flatten)]
        range: RangeArgs,
        /// One row per domain instead of one per day
        #[arg(long)]
        by_domain: bool,
    },
    /// The latest requests, newest first
    Requests {
        #[command(flatten)]
        range: RangeArgs,
        /// Requests to show, 1–100
        #[arg(long, value_name = "N", default_value_t = 25, value_parser = clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    /// Packs, purchases, auto top-up, and buying credits
    #[command(subcommand)]
    Billing(BillingCommand),
    /// Print shell completions: bash, zsh, fish, powershell or elvish
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Serve the scrape, site, account, and login tools to an AI agent over MCP (stdio)
    Mcp,
    /// Print, install or remove the agent skill that teaches AI agents to use crawl
    #[command(subcommand)]
    Skill(SkillCommand),
    /// Set up AI agents: install the skill and print the MCP lines for each client
    Setup {
        /// Install into this project's .agents folder instead of your home folder
        #[arg(long)]
        project: bool,
    },
    /// Check the install, PATH, key and connection
    Doctor,
    /// Check for updates and upgrade crawl through the same channel it was installed with
    #[command(visible_alias = "update")]
    Upgrade {
        /// Check for a newer version without installing
        #[arg(long)]
        check: bool,
        /// Reinstall even if already on the latest version
        #[arg(long, conflicts_with = "check")]
        force: bool,
    },
    /// Help on a command, or a topic: exit-codes, environment, formats, agents
    Help {
        #[arg(value_name = "COMMAND|TOPIC")]
        topic: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SkillCommand {
    /// Print the skill
    Show,
    /// Write the skill and link it into every agent folder found
    Install {
        /// Into this project's .agents folder instead of your home folder
        #[arg(long)]
        project: bool,
    },
    /// Remove the skill and the links to it
    Uninstall {
        /// From this project's .agents folder instead of your home folder
        #[arg(long)]
        project: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum KeysCommand {
    /// Every key of the account, active and revoked
    List,
    /// Make a new scrape key; it is shown once
    Create {
        #[arg(long)]
        name: String,
        #[arg(short, long, default_value = "")]
        description: String,
    },
    /// Revoke a key by its id or a unique start of its prefix: crawl keys revoke ck_AbCd123 --yes
    Revoke {
        /// The key's id, or the start of the prefix `crawl keys list` shows
        #[arg(value_name = "ID_OR_PREFIX")]
        key: String,
        /// Revoke without asking
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum BillingCommand {
    /// Credit packs on sale
    Packs,
    /// Purchases, newest first
    Purchases,
    /// The automatic top-up and its saved card
    AutoTopUp,
    /// Open a Stripe checkout for a pack
    Buy {
        pack_id: String,
        /// Print the link instead of opening the browser
        #[arg(long)]
        no_browser: bool,
    },
}

/// The command line as clap reads it, except that a reading flag given before a command word is
/// refused rather than dropped: the global flags alone go anywhere, and may repeat.
pub fn parse_from<I, T>(argv: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut command = Cli::command();
    let matches = command.try_get_matches_from_mut(argv)?;
    let stray = command
        .get_arguments()
        .find(|arg| {
            !arg.is_global_set()
                && matches.value_source(arg.get_id().as_str()) == Some(ValueSource::CommandLine)
        })
        .map(ToString::to_string);
    if let Some((name, _)) = matches.subcommand()
        && let Some(stray) = stray
    {
        return Err(command.error(
            ErrorKind::ArgumentConflict,
            format!("'{stray}' cannot be used with `crawl {name}`"),
        ));
    }
    Cli::from_arg_matches(&matches)
}

/// A host name has a dot or a scheme, and `localhost:8080` a colon; anything else is a word.
pub fn looks_like_url(token: &str) -> bool {
    token.contains('.') || token.contains(':')
}

/// A word that is no address, refused before anything is sent.
pub fn not_a_url(word: &str) -> Problem {
    Problem::usage(format!(
        "`{word}` is not a URL. Pass a full URL or domain (e.g. `crawl example.com`)."
    ))
}

/// The file `-o` names; `-o -` is stdout, as `-i -` is stdin.
pub fn output_file(output: Option<&Path>) -> Option<&Path> {
    output.filter(|path| *path != Path::new("-"))
}

/// The command a mistyped word was most likely meant to be.
pub fn suggestion(word: &str) -> Option<String> {
    let cli = <Cli as clap::CommandFactory>::command();
    cli.get_subcommands()
        .map(|command| command.get_name())
        .map(|name| (distance(word, name), name))
        .filter(|(distance, _)| *distance <= 2)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, name)| name.to_owned())
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, left) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, right) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(left != *right))
                .min(row[j] + 1)
                .min(above + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grammar_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn urls_are_read_and_a_command_word_runs_its_command() {
        let read = parse_from(["crawl", "a.com", "b.com", "-f", "json", "-t", "45s"]).unwrap();
        assert_eq!(read.urls, ["a.com", "b.com"]);
        assert_eq!(
            (read.read.page.format, read.read.page.timeout),
            (Some(Format::Json), Some(45_000))
        );

        let scrape = parse_from(["crawl", "scrape", "example.com", "--json"]).unwrap();
        assert!(
            matches!(scrape.command, Some(Command::Scrape { ref urls, .. }) if urls == &["example.com"])
        );
        assert!(scrape.global.json);

        let site = parse_from([
            "crawl",
            "site",
            "e.com",
            "--include",
            "/a/**",
            "--include",
            "/b/*",
        ])
        .unwrap();
        assert!(
            matches!(site.command, Some(Command::Site(SiteArgs { max_pages: 25, max_depth: 2, ref include, .. })) if include.len() == 2)
        );
    }

    fn parse(line: &str) -> Result<Cli, clap::Error> {
        parse_from(std::iter::once("crawl").chain(line.split_whitespace()))
    }

    #[test]
    fn global_flags_go_before_or_after_a_command_or_a_url_and_may_repeat() {
        for line in [
            "--json account",
            "account --json",
            "--json account --json",
            "-q -q --no-color billing packs --no-color",
            "--no-color keys list --json --json",
            "-q site example.com -o d/",
        ] {
            let cli = parse(line).unwrap_or_else(|error| panic!("{line}: {error}"));
            assert!(cli.command.is_some() && cli.urls.is_empty(), "{line}");
        }
        for line in [
            "--json example.com",
            "example.com --json",
            "--json example.com --json -q -q",
        ] {
            let cli = parse(line).unwrap_or_else(|error| panic!("{line}: {error}"));
            assert_eq!(
                (cli.urls, cli.global.json),
                (vec!["example.com".to_owned()], true)
            );
        }
    }

    #[test]
    fn a_reading_flag_is_refused_with_a_command_wherever_it_stands() {
        for line in [
            "-f json account",
            "account -f json",
            "-o x.md keys list",
            "-i urls.txt account",
            "--links doctor",
            "--max-credits 5 account",
            "--json --links site e.com",
        ] {
            let refused = parse(line).map(|_| ()).unwrap_err();
            assert_eq!(refused.exit_code(), 2, "{line}");
        }
        let told = parse("-f json account").map(|_| ()).unwrap_err();
        assert!(
            told.to_string()
                .contains("cannot be used with `crawl account`"),
            "{told}"
        );
    }

    #[test]
    fn bad_values_are_usage_errors() {
        for line in [
            "example.com -t 2m",
            "a.com --concurrency 0",
            "a.com --max-credits 0",
            "site a.com --max-credits 0",
            "usage --days 0",
            "usage --from 2026-01-01",
            "requests --limit 101",
            "scrape",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn a_word_without_a_dot_is_not_a_url() {
        assert!(looks_like_url("example.com"));
        assert!(looks_like_url("https://x"));
        assert!(looks_like_url("localhost:8080"));
        assert!(!looks_like_url("logn"));
        assert_eq!(output_file(Some(Path::new("-"))), None);
        assert_eq!(output_file(Some(Path::new("p"))), Some(Path::new("p")));
        assert_eq!(suggestion("logn").as_deref(), Some("login"));
        assert_eq!(suggestion("acount").as_deref(), Some("account"));
        assert_eq!(suggestion("banana"), None);
    }

    #[test]
    fn schema_flag_loads_valid_json_implies_json_and_refuses_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("product.json");
        std::fs::write(
            &good,
            r#"{"type":"object","properties":{"title":{"type":"string"}}}"#,
        )
        .unwrap();

        let (fmt, val) = load_schema(&PageArgs {
            format: None,
            timeout: None,
            schema: Some(good.clone()),
        })
        .unwrap();
        assert_eq!(fmt, Some(Format::Json));
        assert!(val.unwrap().is_object());

        let md_err = load_schema(&PageArgs {
            format: Some(Format::Markdown),
            timeout: None,
            schema: Some(good),
        })
        .unwrap_err();
        assert_eq!(md_err.exit(), crate::codes::Exit::Usage);

        let arr = dir.path().join("arr.json");
        std::fs::write(&arr, "[1,2,3]").unwrap();
        let arr_err = load_schema(&PageArgs {
            schema: Some(arr),
            ..PageArgs::default()
        })
        .unwrap_err();
        assert_eq!(arr_err.exit(), crate::codes::Exit::Usage);

        let big = dir.path().join("big.json");
        std::fs::write(&big, format!("{{\"a\":\"{}\"}}", "x".repeat(17 * 1024))).unwrap();
        let big_err = load_schema(&PageArgs {
            schema: Some(big),
            ..PageArgs::default()
        })
        .unwrap_err();
        assert_eq!(big_err.exit(), crate::codes::Exit::Usage);

        // Pretty-printed > 16 KiB on disk whose compact JSON is < 16 KiB is accepted.
        let pretty = dir.path().join("pretty.json");
        let padded = format!(
            "{{\n  \"type\": \"object\",\n  \"properties\": {{\n    \"title\": {{\"type\": \"string\"}}\n  }}\n}}{}",
            " ".repeat(17 * 1024)
        );
        std::fs::write(&pretty, padded).unwrap();
        let (p_fmt, p_val) = load_schema(&PageArgs {
            schema: Some(pretty),
            ..PageArgs::default()
        })
        .unwrap();
        assert_eq!(p_fmt, Some(Format::Json));
        assert!(p_val.unwrap().is_object());
    }
}
