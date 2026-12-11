use std::process::ExitCode;

use clap::CommandFactory;
use clap::error::ErrorKind;

use crawlapi::api::Backoff;
use crawlapi::args::{self, Cli, Command, ReadArgs};
use crawlapi::auth::login;
use crawlapi::codes::Exit;
use crawlapi::problem::Problem;
use crawlapi::session::{self, Session};
use crawlapi::{
    account, agent, batch, billing, doctor, help, keys, mcp, output, report, scrape, setup, site,
    skill, upgrade, usage,
};

fn main() -> ExitCode {
    let agent = agent::detect();
    let cli = match args::parse_from(std::env::args_os()) {
        Ok(cli) => cli,
        Err(error) => return refused(&error, agent.is_some()).into(),
    };
    output::init_color(cli.global.no_color, &session::env);
    init_logging();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the runtime starts");
    let session = Session {
        global: cli.global.clone(),
        agent,
        cwd: std::env::current_dir().unwrap_or_default(),
        backoff: Backoff::PRODUCTION,
    };
    runtime.block_on(run(session, cli)).into()
}

async fn run(session: Session, cli: Cli) -> Exit {
    let session = match cli.command {
        Some(Command::Mcp) => return mcp::run(session).await,
        _ => &session,
    };
    match cli.command {
        Some(Command::Scrape { urls, read }) => read_pages(session, urls, &read).await,
        Some(Command::Site(args)) => site::run(session, &args).await,
        Some(Command::Login {
            key_stdin,
            no_browser,
            no_wait,
        }) => login::login(session, key_stdin, no_browser, no_wait).await,
        Some(Command::Logout) => login::logout(session).await,
        Some(Command::Account) => account::run(session).await,
        Some(Command::Keys(command)) => keys::run(session, &command).await,
        Some(Command::Usage { range, by_domain }) => usage::usage(session, &range, by_domain).await,
        Some(Command::Requests { range, limit }) => usage::requests(session, &range, limit).await,
        Some(Command::Billing(command)) => billing::run(session, &command).await,
        Some(Command::Completions { shell }) => {
            clap_complete::generate(shell, &mut Cli::command(), "crawl", &mut std::io::stdout());
            Exit::Ok
        }
        Some(Command::Mcp) => unreachable!("served above"),
        Some(Command::Skill(command)) => skill::run(session, &command),
        Some(Command::Setup { project }) => setup::run(session, project),
        Some(Command::Doctor) => doctor::run(session).await,
        Some(Command::Upgrade { check, force }) => upgrade::run(session, check, force).await,
        Some(Command::Help { topic }) => help::run(session, &topic),
        None if cli.urls.is_empty() && cli.read.input.is_none() => {
            let _ = Cli::command().print_help();
            Exit::Ok
        }
        None => read_pages(session, cli.urls, &cli.read).await,
    }
}

async fn read_pages(session: &Session, urls: Vec<String>, read: &ReadArgs) -> Exit {
    if let Some((index, word)) = urls
        .iter()
        .enumerate()
        .find(|(_, url)| !args::looks_like_url(url))
    {
        let rest = urls.get(1..).unwrap_or_default().join(" ");
        let problem = if index > 0 {
            args::not_a_url(word)
        } else {
            let hint = if matches!(word.as_str(), "crawl" | "get" | "fetch" | "read")
                && !rest.is_empty()
            {
                format!("Run: `crawl {rest}`")
            } else if let Some(command) = args::suggestion(word) {
                if rest.is_empty() {
                    format!("Did you mean: `crawl {command}`")
                } else {
                    format!("Did you mean: `crawl {command} {rest}`")
                }
            } else {
                "Run `crawl --help` for commands.".to_owned()
            };
            Problem::usage(format!("`{word}` is neither a command nor a URL. {hint}"))
        };
        let action = format!("read {}", report::shown_url(word));
        return session.fail(Some(word), &action, &problem);
    }
    match urls.as_slice() {
        [url] if read.input.is_none() => scrape::run(session, url, read).await,
        _ => batch::run(session, urls, read).await,
    }
}

/// A wrong command line: clap's own message on stderr, and for an agent, in place of its usage
/// line, the help of the deepest command it named (the whole help when it named none), so it
/// fixes the command in one turn.
fn refused(error: &clap::Error, agent: bool) -> Exit {
    if matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
    ) {
        let _ = error.print();
        return Exit::Ok;
    }
    if !agent {
        let _ = error.print();
        return Exit::Usage;
    }
    let rendered = error.render().to_string();
    let end = ["\nUsage:", "\nFor more information"]
        .iter()
        .filter_map(|marker| rendered.find(marker))
        .min()
        .unwrap_or(rendered.len());
    eprintln!("{}\n", rendered[..end].trim_end());
    let mut root = Cli::command();
    root.build();
    let mut target = &mut root;
    let mut named = false;
    for word in std::env::args()
        .skip(1)
        .filter(|word| !word.starts_with('-'))
    {
        if target.find_subcommand(&word).is_none() {
            break;
        }
        target = target
            .find_subcommand_mut(&word)
            .expect("subcommand checked above");
        named = true;
    }
    let mut stderr = std::io::stderr();
    let _ = if named {
        target.write_help(&mut stderr)
    } else {
        root.write_long_help(&mut stderr)
    };
    Exit::Usage
}

fn init_logging() {
    let Some(filter) = session::env("CRAWLAPI_LOG").filter(|level| !level.is_empty()) else {
        return;
    };
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_writer(std::io::stderr)
        .without_time()
        .init();
}
