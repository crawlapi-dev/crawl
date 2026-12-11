//! Many pages through `/v1/scrape`, for a list of URLs and for a site crawl alike: paced to the
//! account, capped in credits, resumable from the folder's journal, stopped cleanly by Ctrl-C.
//!
//! Over 400 lines with reason: the event loop, settle/fail accounting and unit test share `Engine`'s
//! internal state with no seam between them.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::task::JoinSet;

use crate::api::{Client, MAX_RETRY_AFTER_S, RATE_LIMITED_ATTEMPTS, Retries, Scrape};
use crate::codes::{self, Exit};
use crate::journal::{Journal, Record, Status};
use crate::output;
use crate::pace::{Budget, Pace};
use crate::paths::{self, Paths};
use crate::problem::{Cost, Problem};
use crate::progress::Progress;
use crate::report;
use crate::tally::{Stop, Tally, exit_of, progress_line, summary};
use crate::wire::Format;

/// A 5xx is sent again inside the call; a 429 comes back here, so its slot is free while it waits.
const PACED: Retries = Retries {
    server_errors: true,
    rate_limited: false,
};
const DRAIN_IDLE_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct Job {
    pub url: String,
    pub typed: String,
    pub depth: u32,
}

pub enum Next {
    Job(Job),
    /// A line that cannot be read as a page, or the list itself unreadable: failed, never sent.
    Failed(Job, Problem),
    /// Nothing to start until a page in flight answers.
    Wait,
    Done,
}

pub trait Source {
    fn next(&mut self) -> impl std::future::Future<Output = Next>;
    /// A page that was read, now or by an earlier run, with its final URL and the links it holds.
    fn reached(&mut self, job: &Job, final_url: Option<&str>, links: &[String]);
    /// The links of a read page worth keeping in the journal for a resumed run.
    fn kept_links(&self, _links: &[String]) -> Option<Vec<String>> {
        None
    }
    /// Short note explaining why the source ended (e.g. `site exhausted` vs `hit --max-pages 45`).
    fn finish_note(&self) -> Option<String> {
        None
    }
}

pub struct Run {
    pub client: Arc<Client>,
    pub format: Format,
    pub timeout_ms: Option<u32>,
    pub schema: Option<Arc<Value>>,
    pub dir: Option<PathBuf>,
    pub journal: Option<Journal>,
    pub json: bool,
    pub quiet: bool,
    pub pace: Pace,
    pub budget: Budget,
    pub remaining: Option<u64>,
    pub progress: Progress,
}

struct Done {
    job: Job,
    file: Option<PathBuf>,
    /// The file was given a hash of its URL because another URL held its path.
    renamed: bool,
    ms: u64,
    scrape: Scrape,
    written: Result<(), Problem>,
}

struct Engine {
    run: Run,
    journal: Option<Journal>,
    paths: Paths,
    tally: Tally,
    waiting: VecDeque<Job>,
    attempts: HashMap<String, u32>,
    stop: Option<Stop>,
}

pub async fn run<S: Source>(run: Run, source: &mut S) -> Exit {
    let started = Instant::now();
    let mut engine = Engine::new(run);
    engine.drive(source).await;
    if engine.stop == Some(Stop::Budget) {
        engine.drain(source).await;
    }
    engine.run.progress.finish();
    if let Some(journal) = engine.journal.take()
        && let Err(problem) = journal.close().await
    {
        report::failure("write the journal", &problem);
    }
    let note = match engine.stop {
        Some(Stop::Budget) => Some("stopped at --max-credits".to_owned()),
        Some(Stop::Credits) => Some("out of credits".to_owned()),
        Some(Stop::Auth) => Some("stopped on auth error".to_owned()),
        Some(Stop::Interrupted) => Some("interrupted".to_owned()),
        None => source.finish_note(),
    };
    engine.settled_balance().await;
    summary(
        &engine.run,
        &engine.tally,
        started,
        engine.stop,
        note.as_deref(),
    );
    exit_of(engine.stop, &engine.tally)
}

impl Engine {
    fn new(mut run: Run) -> Engine {
        let journal = run.journal.take();
        let mut paths = Paths::default();
        for record in journal.iter().flat_map(Journal::past) {
            if let Some(file) = &record.file {
                paths.reserve(&record.url, file);
            }
        }
        Engine {
            run,
            journal,
            paths,
            tally: Tally::default(),
            waiting: VecDeque::new(),
            attempts: HashMap::new(),
            stop: None,
        }
    }

    async fn drive<S: Source>(&mut self, source: &mut S) {
        let mut tasks: JoinSet<Done> = JoinSet::new();
        let mut pending: Option<Job> = None;
        let mut idle = false;
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        loop {
            let wanted =
                self.stop.is_none() && pending.is_none() && tasks.len() < self.run.pace.limit();
            if self.stop.is_some() {
                if let Some(job) = pending.take() {
                    self.waiting.push_front(job);
                }
                if tasks.is_empty() {
                    return;
                }
            } else if wanted && let Some(job) = self.waiting.pop_front() {
                if !self.skipped(source, &job) {
                    pending = Some(job);
                }
                continue;
            }
            let now = Instant::now();
            let mut ready_at = None;
            if let Some(job) = pending.take() {
                if !self.run.budget.allows(tasks.len()) {
                    pending = Some(job);
                    if tasks.is_empty() {
                        self.stop = Some(Stop::Budget);
                        continue;
                    }
                } else if let Some(at) = self.run.pace.ready_at(now) {
                    pending = Some(job);
                    ready_at = Some(at);
                } else {
                    self.launch(&mut tasks, job, now).await;
                    continue;
                }
            }
            let pull = wanted && !idle;
            if tasks.is_empty() && pending.is_none() && !pull {
                return;
            }
            tokio::select! {
                _ = &mut ctrl_c => {
                    self.stop = Some(Stop::Interrupted);
                    self.settle_finished(source, &mut tasks).await;
                    tasks.abort_all();
                    tokio::spawn(async {
                        let _ = tokio::signal::ctrl_c().await;
                        std::process::exit(Exit::Interrupted as i32);
                    });
                    return;
                }
                Some(joined) = tasks.join_next(), if !tasks.is_empty() => {
                    idle = false;
                    let Ok(done) = joined else { continue };
                    if let Some(halt) = self.settle(source, done).await {
                        if halt == Stop::Auth {
                            tasks.abort_all();
                        }
                        self.stop = self.stop.or(Some(halt));
                    }
                }
                next = source.next(), if pull => match next {
                    Next::Job(job) => {
                        if !self.skipped(source, &job) {
                            pending = Some(job);
                        }
                    }
                    Next::Failed(job, problem) => self.fail(&job, &problem, 0).await,
                    Next::Wait | Next::Done => idle = true,
                },
                _ = sleep_until(ready_at), if ready_at.is_some() => {}
            }
        }
    }

    /// Each answer's balance counts what pages still in flight held; once none is, the account's
    /// own balance is exact. Asked only after several pages, never after Ctrl-C or a refused key;
    /// Ctrl-C while it is asked keeps the last balance seen.
    async fn settled_balance(&mut self) {
        let several = self.tally.ok > 0 && self.tally.ok + self.tally.failed > 1;
        if !several || matches!(self.stop, Some(Stop::Interrupted | Stop::Auth)) {
            return;
        }
        let balance = tokio::select! {
            balance = self.run.client.balance() => balance,
            _ = tokio::signal::ctrl_c() => None,
        };
        if balance.is_some() {
            self.run.remaining = balance;
        }
    }

    /// Pages that answered before Ctrl-C, kept and journaled so a rerun never pays for them again.
    async fn settle_finished<S: Source>(&mut self, source: &mut S, tasks: &mut JoinSet<Done>) {
        while let Some(joined) = tasks.try_join_next() {
            if let Ok(done) = joined {
                self.settle(source, done).await;
            }
        }
    }

    /// Read or lost for good by an earlier run into this folder: counted, followed, not read.
    fn skipped<S: Source>(&mut self, source: &mut S, job: &Job) -> bool {
        let Some(record) = self
            .journal
            .as_ref()
            .and_then(|j| j.done_before(&job.url, self.run.format))
        else {
            return false;
        };
        let links = record.links.clone().unwrap_or_default();
        match record.status {
            Status::Ok => self.tally.skipped_ok += 1,
            Status::Failed => self.tally.skipped_failed += 1,
        }
        source.reached(job, record.final_url.as_deref(), &links);
        self.run.progress.advance(progress_line(&self.tally));
        true
    }

    async fn launch(&mut self, tasks: &mut JoinSet<Done>, job: Job, now: Instant) {
        let mut target = None;
        if let Some(dir) = &self.run.dir {
            let earlier = self.journal.as_ref().and_then(|j| j.file_of(&job.url));
            let extension = self.run.format.extension();
            let Some((file, renamed)) = self.paths.claim(&job.url, extension, earlier) else {
                let problem = Problem::usage(format!("`{}` cannot be saved as a file", job.typed));
                self.fail(&job, &problem, 0).await;
                return;
            };
            target = Some(Target {
                dir: dir.clone(),
                file,
                renamed,
            });
        }
        self.run.pace.take(now);
        let run = &self.run;
        let client = Arc::clone(&run.client);
        let schema = run.schema.clone();
        tasks.spawn(fetch(
            client,
            run.format,
            run.timeout_ms,
            schema,
            job,
            target,
        ));
    }

    async fn settle<S: Source>(&mut self, source: &mut S, done: Done) -> Option<Stop> {
        let now = Instant::now();
        self.run.pace.sync(&done.scrape.quota, now);
        let page = match done.scrape.result {
            Ok(page) => page,
            Err(problem) if problem.code == "RATE_LIMITED" => {
                let default_wait = self.run.client.backoff().rate_limited_default;
                let wait = problem.retry_after_s.map_or(default_wait, |seconds| {
                    Duration::from_secs(seconds.min(MAX_RETRY_AFTER_S))
                });
                self.run.pace.rate_limited(now, wait);
                let tries = self.attempts.entry(done.job.url.clone()).or_insert(1);
                *tries += 1;
                if *tries <= RATE_LIMITED_ATTEMPTS {
                    self.waiting.push_back(done.job);
                } else {
                    self.fail(&done.job, &problem, done.ms).await;
                }
                return None;
            }
            Err(problem) => {
                self.fail(&done.job, &problem, done.ms).await;
                return match problem.exit() {
                    Exit::Auth => Some(Stop::Auth),
                    Exit::Credits => Some(Stop::Credits),
                    _ => None,
                };
            }
        };
        let usage = &page.scraped.usage;
        self.run.budget.spent += usage.credits;
        self.run.remaining = Some(usage.remaining);
        if let Err(problem) = done.written {
            let problem = problem.billed(usage, page.request_id.clone());
            self.fail(&done.job, &problem, done.ms).await;
            return None;
        }
        self.run.pace.succeeded();
        self.tally.ok += 1;
        if done.renamed {
            self.tally.renamed += 1;
        }
        if page.scraped.data.metadata.login_required {
            self.tally.walls += 1;
        }
        let links = &page.scraped.data.links;
        let final_url = page.scraped.data.metadata.final_url.as_deref();
        if let Some(journal) = &self.journal {
            let mut record = Record::new(&done.job.url, self.run.format, Status::Ok, done.ms);
            record.file = done
                .file
                .as_ref()
                .map(|file| file.to_string_lossy().into_owned());
            record.credits = Some(usage.credits);
            record.request_id = page.request_id.clone();
            record.final_url = final_url.map(str::to_owned);
            record.links = source.kept_links(links);
            journal.write(record).await;
        }
        if self.run.json {
            output::answer_line(&page.json_line_with_url(&done.job.typed));
        } else if page.scraped.data.metadata.login_required && !self.run.quiet {
            self.run
                .progress
                .suspend(|| report::login_wall(&done.job.url));
        }
        if self.stop.is_none() {
            source.reached(&done.job, final_url, links);
        }
        self.run.progress.advance(progress_line(&self.tally));
        None
    }

    async fn fail(&mut self, job: &Job, problem: &Problem, ms: u64) {
        self.tally.failed += 1;
        self.tally.classes.push(problem.exit());
        if let Some(journal) = &self.journal {
            let mut record = Record::new(&job.url, self.run.format, Status::Failed, ms);
            record.code = Some(problem.code.clone());
            record.message = Some(output::redact(&problem.message));
            record.retryable = Some(problem.retryable);
            record.request_id = problem.request_id.clone();
            record.credits = problem.credits();
            journal.write(record).await;
        }
        if self.run.json {
            output::json_line(&problem.document(Some(&job.typed)));
        } else {
            let charged = match &problem.cost {
                Cost::Charged(usage) => format!(" · charged {}", report::credits(usage.credits)),
                Cost::Unknown => " · cost unknown".to_owned(),
                Cost::None | Cost::Zero => String::new(),
            };
            let retry = if problem.retryable {
                if self.journal.is_some() {
                    " · retryable (rerun to retry)"
                } else {
                    " · retryable"
                }
            } else {
                ""
            };
            let line = format!(
                "{} — {}: {}{charged}{retry}",
                report::shown_url(&job.url),
                problem.code,
                problem.message
            );
            self.run
                .progress
                .suspend(|| output::note(output::BAD, "✗", &line));
        }
        self.run.progress.advance(progress_line(&self.tally));
    }

    /// Every page already queued that the cap kept from starting, named, without blocking on an
    /// open stdin pipe or swallowing Ctrl-C.
    async fn drain<S: Source>(&mut self, source: &mut S) {
        let problem = Problem::local(
            codes::BUDGET_REACHED,
            "Not started: --max-credits leaves no room for another page.",
        );
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        loop {
            let job = match self.waiting.pop_front() {
                Some(job) => job,
                None => {
                    tokio::select! {
                        _ = &mut ctrl_c => {
                            self.stop = Some(Stop::Interrupted);
                            return;
                        }
                        next = source.next() => match next {
                            Next::Job(job) => job,
                            Next::Failed(job, problem) => {
                                self.fail(&job, &problem, 0).await;
                                continue;
                            }
                            Next::Wait | Next::Done => return,
                        },
                        _ = tokio::time::sleep(DRAIN_IDLE_WAIT) => {
                            if !self.run.quiet {
                                output::note(
                                    output::WARN,
                                    "!",
                                    "--max-credits reached; stopped reading remaining input.",
                                );
                            }
                            return;
                        }
                    }
                }
            };
            self.tally.failed += 1;
            self.tally.classes.push(Exit::Credits);
            if self.run.json {
                output::json_line(&problem.document(Some(&job.typed)));
            }
        }
    }
}

/// Where a page is written under `-o <folder>`.
struct Target {
    dir: PathBuf,
    file: PathBuf,
    renamed: bool,
}

async fn fetch(
    client: Arc<Client>,
    format: Format,
    timeout_ms: Option<u32>,
    schema: Option<Arc<Value>>,
    job: Job,
    target: Option<Target>,
) -> Done {
    let started = Instant::now();
    let scrape = client
        .scrape_with_schema(&job.url, format, timeout_ms, schema.as_deref(), PACED)
        .await;
    let ms = started.elapsed().as_millis() as u64;
    let file = target.as_ref().map(|target| target.file.clone());
    let renamed = target.as_ref().is_some_and(|target| target.renamed);
    let written = match (&scrape.result, target) {
        (Ok(page), Some(Target { dir, file, .. })) => {
            let text = page.scraped.data.text_for(format, true, schema.is_some());
            tokio::task::spawn_blocking(move || paths::save(&dir, &file, &text))
                .await
                .unwrap_or_else(|_| {
                    Err(Problem::local(codes::CLI_ERROR, "the file writer stopped"))
                })
        }
        _ => Ok(()),
    };
    Done {
        job,
        file,
        renamed,
        ms,
        scrape,
        written,
    }
}

async fn sleep_until(at: Option<Instant>) {
    if let Some(at) = at {
        tokio::time::sleep_until(at.into()).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::{Backoff, Page};
    use crate::batch::Lines;
    use crate::config::Settings;
    use crate::quota::RateQuota;

    /// A quiet run against an address nothing answers on.
    pub(crate) fn run(journal: Option<Journal>) -> Run {
        let settings = Settings {
            api_url: "http://127.0.0.1:9".into(),
            app_url: "http://127.0.0.1:9".into(),
            format: Format::Markdown,
            timeout_ms: None,
            dir: PathBuf::new(),
        };
        Run {
            client: Arc::new(Client::new(&settings, None, None, Backoff::PRODUCTION).unwrap()),
            format: Format::Markdown,
            timeout_ms: None,
            schema: None,
            dir: None,
            journal,
            json: false,
            quiet: true,
            pace: Pace::new(60, 1, Instant::now()),
            budget: Budget::default(),
            remaining: None,
            progress: Progress::hidden(),
        }
    }

    fn answered(url: &str) -> Done {
        let envelope = serde_json::json!({
            "success": true,
            "request_id": "req_1",
            "data": {"metadata": {}, "links": [], "markdown": "# a\n"},
            "usage": {"credits": 1, "remaining": 5},
        });
        Done {
            job: Job {
                url: url.to_owned(),
                typed: url.to_owned(),
                depth: 0,
            },
            file: None,
            renamed: false,
            ms: 1,
            scrape: Scrape {
                quota: RateQuota::default(),
                result: Ok(Page {
                    scraped: serde_json::from_value(envelope.clone()).unwrap(),
                    request_id: Some("req_1".into()),
                    raw_body: serde_json::to_vec(&envelope).unwrap(),
                }),
            },
            written: Ok(()),
        }
    }

    #[tokio::test]
    async fn a_page_that_answered_before_ctrl_c_is_kept_and_journaled() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::new(run(Some(Journal::open(dir.path()).unwrap())));
        let mut tasks = JoinSet::new();
        let finished = tasks.spawn(async { answered("https://e.com/a") });
        while !finished.is_finished() {
            tokio::task::yield_now().await;
        }

        engine.stop = Some(Stop::Interrupted);
        engine
            .settle_finished(&mut Lines::new(Vec::new(), None), &mut tasks)
            .await;

        assert_eq!((engine.tally.ok, engine.run.budget.spent), (1, 1));
        engine.journal.take().unwrap().close().await.unwrap();
        let again = Journal::open(dir.path()).unwrap();
        assert_eq!(again.past().next().unwrap().credits, Some(1));
        again.close().await.unwrap();
    }
}
