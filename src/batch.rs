//! Several URLs, from the command line or a file or stdin, read line by line so a list of any
//! length costs the same memory; and the start every run of many pages shares.

use std::collections::{HashSet, VecDeque};
use std::io::BufRead;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::mpsc;

use crate::args::{self, PageArgs, ReadArgs, SpendArgs};
use crate::codes::Exit;
use crate::engine::{self, Job, Next, Run, Source};
use crate::journal::Journal;
use crate::output;
use crate::pace::{Budget, Pace};
use crate::problem::Problem;
use crate::progress::{self, Progress};
use crate::scrape;
use crate::session::Session;

/// The limits of a new account, used when the account cannot be read before the run.
const FALLBACK_PER_MINUTE: u32 = 100;
const FALLBACK_AT_ONCE: u32 = 5;
const MAX_LINE_BYTES: usize = 8 * 1024;
const QUEUED_LINES: usize = 64;

pub type Reader = Box<dyn BufRead + Send>;

/// The URLs given on the command line, then the lines of a reader, named `source` in a failure to
/// read it. The reader is read on its own thread: a slow stdin never holds back finished pages or
/// Ctrl-C, and a read in progress never keeps the process from exiting.
pub struct Lines {
    given: VecDeque<String>,
    lines: Option<mpsc::Receiver<std::io::Result<String>>>,
    source: String,
    seen: HashSet<String>,
}

impl Lines {
    pub fn new(given: Vec<String>, reader: Option<(Reader, String)>) -> Lines {
        let (lines, source) = match reader {
            Some((reader, source)) => {
                let (sender, receiver) = mpsc::channel(QUEUED_LINES);
                std::thread::spawn(move || read_lines(reader, &sender));
                (Some(receiver), source)
            }
            None => (None, String::new()),
        };
        Lines {
            given: given.into(),
            lines,
            source,
            seen: HashSet::new(),
        }
    }

    async fn next_text(&mut self) -> Option<std::io::Result<String>> {
        match self.given.pop_front() {
            Some(text) => Some(Ok(text)),
            None => self.lines.as_mut()?.recv().await,
        }
    }
}

/// Each line in turn, then a read error as the last word: the run fails rather than ends as
/// though the list were done.
fn read_lines(mut reader: Reader, sender: &mpsc::Sender<std::io::Result<String>>) {
    let mut number = 0;
    loop {
        number += 1;
        let line = match bounded_line(&mut reader) {
            Ok(Some(Some(text))) => Ok(text),
            Ok(Some(None)) => {
                let note = format!("line {number} is longer than 8 KiB; skipped");
                output::note(output::WARN, "!", &note);
                continue;
            }
            Ok(None) => return,
            Err(error) => Err(error),
        };
        let failed = line.is_err();
        if sender.blocking_send(line).is_err() || failed {
            return;
        }
    }
}

impl Source for Lines {
    async fn next(&mut self) -> Next {
        while let Some(text) = self.next_text().await {
            let text = match text {
                Ok(text) => text,
                Err(error) => {
                    let problem = Problem::usage(format!(
                        "Cannot read the URLs from {}: {error}",
                        self.source
                    ));
                    return Next::Failed(named(&self.source), problem);
                }
            };
            let typed = text.trim_start_matches('\u{feff}').trim();
            if typed.is_empty() || typed.starts_with('#') {
                continue;
            }
            if !args::looks_like_url(typed) {
                if self.seen.insert(typed.to_owned()) {
                    return Next::Failed(named(typed), args::not_a_url(typed));
                }
                continue;
            }
            let url = scrape::normalize(typed);
            if self.seen.insert(url.clone()) {
                return Next::Job(Job {
                    url,
                    typed: typed.to_owned(),
                    depth: 0,
                });
            }
        }
        Next::Done
    }

    fn reached(&mut self, _job: &Job, _final_url: Option<&str>, _links: &[String]) {}
}

/// A line, or the input itself, failed by name before any request.
fn named(text: &str) -> Job {
    Job {
        url: text.to_owned(),
        typed: text.to_owned(),
        depth: 0,
    }
}

/// One line without its newline, `Some(None)` for a line over the bound (skipped whole), `None`
/// at the end.
fn bounded_line<R: BufRead + ?Sized>(reader: &mut R) -> std::io::Result<Option<Option<String>>> {
    let mut line = Vec::new();
    let mut too_long = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok((!line.is_empty() || too_long).then(|| finish(line, too_long)));
        }
        let (used, ended) = match chunk.iter().position(|byte| *byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (chunk.len(), false),
        };
        if !too_long {
            line.extend_from_slice(&chunk[..used]);
            if line.len() > MAX_LINE_BYTES {
                too_long = true;
                line.clear();
            }
        }
        reader.consume(used);
        if ended {
            return Ok(Some(finish(line, too_long)));
        }
    }
}

fn finish(line: Vec<u8>, too_long: bool) -> Option<String> {
    (!too_long).then(|| {
        String::from_utf8_lossy(&line)
            .trim_end_matches(['\n', '\r'])
            .to_owned()
    })
}

pub async fn run(session: &Session, urls: Vec<String>, read: &ReadArgs) -> Exit {
    let action = "read several pages";
    if read.links {
        let problem = Problem::usage("--links reads one page; give one URL.");
        return session.fail(None, action, &problem);
    }
    let reader = match read.input.as_deref().map(open).transpose() {
        Ok(reader) => reader,
        Err(problem) => return session.fail(None, action, &problem),
    };
    let total = read.input.is_none().then_some(urls.len() as u64);
    let output = read.output.as_deref();
    let run = match start(session, &read.page, output, &read.spend, total, "batch").await {
        Ok(run) => run,
        Err(problem) => return session.fail(None, action, &problem),
    };
    engine::run(run, &mut Lines::new(urls, reader)).await
}

/// stdin for `-`, else the file, refused before the run when it cannot be read or is a folder.
fn open(input: &str) -> Result<(Reader, String), Problem> {
    if input == "-" {
        let stdin: Reader = Box::new(std::io::BufReader::new(std::io::stdin()));
        return Ok((stdin, "stdin".to_owned()));
    }
    let cannot = |error: std::io::Error| Problem::usage(format!("cannot read {input}: {error}"));
    let file = std::fs::File::open(input).map_err(cannot)?;
    if file.metadata().map_err(cannot)?.is_dir() {
        return Err(Problem::usage(format!(
            "{input} is a directory; -i needs a file"
        )));
    }
    Ok((Box::new(std::io::BufReader::new(file)), input.to_owned()))
}

/// What every run of many pages starts from: an answer channel, the key, and the account's own
/// limits for pacing. `-o` is given as typed, `-` for stdout.
pub async fn start(
    session: &Session,
    page: &PageArgs,
    typed_output: Option<&Path>,
    spend: &SpendArgs,
    total: Option<u64>,
    mode: &str,
) -> Result<Run, Problem> {
    let output = args::output_file(typed_output);
    if output.is_none() && !session.global.json {
        return Err(Problem::usage(if typed_output.is_some() {
            "`-o -` prints one page; several pages stream to stdout only with --json."
        } else {
            "Several pages need -o <folder> to write them, or --json to stream them."
        }));
    }
    if output.is_some_and(Path::is_file) {
        return Err(Problem::usage(
            "-o names a file; several pages need a folder.",
        ));
    }
    let (resolved_format, schema) = args::load_schema(page)?;
    let page_args = PageArgs {
        format: resolved_format,
        timeout: page.timeout,
        schema: None,
    };
    let settings = session.settings(&page_args)?;
    let client = session.client_for_mode(&settings, mode)?;
    let journal = output.map(Journal::open).transpose()?;
    let (per_minute, at_once, remaining) = match client.account().await {
        Ok(account) => (
            account.limits.rate_limit_per_min,
            account.limits.max_concurrency,
            Some(account.credits.balance),
        ),
        Err(problem) if problem.exit() == Exit::Auth => return Err(problem),
        Err(_) => (FALLBACK_PER_MINUTE, FALLBACK_AT_ONCE, None),
    };
    let ceiling = spend
        .concurrency
        .map_or(at_once, |wanted| wanted.min(at_once));
    let shown = progress::wanted(session.global.quiet, session.agent.is_some());
    Ok(Run {
        client: Arc::new(client),
        format: settings.format,
        timeout_ms: settings.timeout_ms,
        schema: schema.map(Arc::new),
        dir: output.map(Path::to_owned),
        journal,
        json: session.global.json,
        quiet: session.global.quiet,
        pace: Pace::new(per_minute, ceiling.max(1) as usize, Instant::now()),
        budget: Budget {
            max: spend.max_credits,
            spent: 0,
        },
        remaining,
        progress: Progress::bar(shown, session.global.quiet, total),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn all(lines: &mut Lines) -> Vec<String> {
        let mut urls = Vec::new();
        while let Next::Job(job) = lines.next().await {
            urls.push(job.url);
        }
        urls
    }

    fn reading(input: &[u8]) -> Option<(Reader, String)> {
        Some((
            Box::new(std::io::Cursor::new(input.to_vec())),
            "urls.txt".into(),
        ))
    }

    struct Broken;

    impl std::io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("device gone"))
        }
    }

    #[tokio::test]
    async fn blank_lines_comments_and_repeats_are_skipped() {
        let input = b"a.com\n\n# note\n  https://b.com/x  \r\na.com\nhttps://a.com\nc.com";
        let mut lines = Lines::new(vec!["z.com".into()], reading(input));

        assert_eq!(
            all(&mut lines).await,
            [
                "https://z.com",
                "https://a.com",
                "https://b.com/x",
                "https://c.com"
            ]
        );
    }

    #[tokio::test]
    async fn a_line_over_the_bound_is_skipped_whole() {
        let input = format!("a.com\n{}\nb.com\n", "x".repeat(MAX_LINE_BYTES + 10));
        let reader: Reader = Box::new(std::io::BufReader::with_capacity(
            64,
            std::io::Cursor::new(input.into_bytes()),
        ));
        let mut lines = Lines::new(Vec::new(), Some((reader, "urls.txt".into())));

        assert_eq!(all(&mut lines).await, ["https://a.com", "https://b.com"]);
    }

    #[tokio::test]
    async fn a_byte_order_mark_does_not_spoil_the_first_url() {
        let mut lines = Lines::new(Vec::new(), reading("\u{feff}http://a.com\n".as_bytes()));

        assert_eq!(all(&mut lines).await, ["http://a.com"]);
    }

    #[tokio::test]
    async fn a_line_that_is_no_url_fails_by_itself_and_the_rest_are_read() {
        let mut lines = Lines::new(Vec::new(), reading(b"not-a-url\nnot-a-url\nb.com\n"));

        let Next::Failed(job, problem) = lines.next().await else {
            panic!("the word is refused");
        };
        assert_eq!(
            (job.typed.as_str(), problem.exit()),
            ("not-a-url", Exit::Usage)
        );
        assert!(matches!(lines.next().await, Next::Job(job) if job.url == "https://b.com"));
        assert!(matches!(lines.next().await, Next::Done));
    }

    #[tokio::test]
    async fn a_read_error_fails_the_input_instead_of_ending_the_list() {
        let broken: Reader = Box::new(std::io::BufReader::new(Broken));
        let mut lines = Lines::new(Vec::new(), Some((broken, "stdin".into())));

        let Next::Failed(job, problem) = lines.next().await else {
            panic!("the read error is a failure");
        };
        assert_eq!(job.typed, "stdin");
        assert_eq!(problem.exit(), Exit::Usage);
        assert!(
            problem.message.contains("device gone"),
            "{}",
            problem.message
        );
    }

    #[test]
    fn a_folder_given_to_i_is_refused_before_the_run() {
        let dir = tempfile::tempdir().unwrap();

        let refused = open(dir.path().to_str().unwrap()).err().unwrap();

        assert_eq!(refused.exit(), Exit::Usage);
        assert!(
            refused.message.contains("is a directory"),
            "{}",
            refused.message
        );
    }
}
