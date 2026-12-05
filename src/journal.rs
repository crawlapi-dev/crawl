//! `<folder>/.crawl-journal.jsonl`: one line per finished page, so rerunning the same command
//! reads only what is left. One writer, one line a write, synced every 100 lines and at the end;
//! a lock file keeps a second run out of the folder. Neither file is opened through a symlink.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::codes::{self, Exit};
use crate::files::{io_problem, open_no_symlink};
use crate::problem::Problem;
use crate::wire::Format;

pub const FILE_NAME: &str = ".crawl-journal.jsonl";
pub const LOCK_NAME: &str = ".crawl-journal.lock";
const VERSION: u8 = 1;
const SYNC_EVERY: usize = 100;
const QUEUE: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub v: u8,
    pub url: String,
    pub format: Format,
    pub status: Status,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<u64>,
    pub ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_url: Option<String>,
    /// The page's links a site crawl follows, so a resumed crawl still reaches past it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Failed,
}

impl Record {
    pub fn new(url: &str, format: Format, status: Status, ms: u64) -> Record {
        Record {
            v: VERSION,
            url: url.to_owned(),
            format,
            status,
            file: None,
            credits: None,
            ms,
            request_id: None,
            code: None,
            message: None,
            retryable: None,
            at: jiff::Timestamp::now()
                .round(jiff::Unit::Second)
                .unwrap_or_default()
                .to_string(),
            final_url: None,
            links: None,
        }
    }
}

pub struct Journal {
    dir: PathBuf,
    past: HashMap<String, Record>,
    sender: mpsc::Sender<Record>,
    writer: JoinHandle<std::io::Result<()>>,
    _lock: File,
}

impl Journal {
    pub fn open(dir: &Path) -> Result<Journal, Problem> {
        std::fs::create_dir_all(dir).map_err(|error| io_problem(dir, &error))?;
        let lock_path = dir.join(LOCK_NAME);
        let lock = open_no_symlink(
            &lock_path,
            OpenOptions::new().create(true).truncate(false).write(true),
        )
        .map_err(|error| io_problem(&lock_path, &error))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(Problem::usage(format!(
                    "Another crawl is writing into {}; wait for it or use another folder.",
                    dir.display()
                )));
            }
            Err(TryLockError::Error(error)) => return Err(io_problem(&lock_path, &error)),
        }
        let path = dir.join(FILE_NAME);
        let (past, cut) = read_past(&path).map_err(|error| io_problem(&path, &error))?;
        let mut file = open_no_symlink(&path, OpenOptions::new().create(true).append(true))
            .map_err(|error| io_problem(&path, &error))?;
        if cut {
            file.write_all(b"\n")
                .map_err(|error| io_problem(&path, &error))?;
        }
        let (sender, receiver) = mpsc::channel(QUEUE);
        let writer = tokio::task::spawn_blocking(move || write_all(file, receiver));
        Ok(Journal {
            dir: dir.to_owned(),
            past,
            sender,
            writer,
            _lock: lock,
        })
    }

    /// The earlier record that makes this page not worth reading again: read in this format with
    /// its file still there, or failed for good.
    pub fn done_before(&self, url: &str, format: Format) -> Option<&Record> {
        let record = self.past.get(url)?;
        let read = record.status == Status::Ok
            && record.format == format
            && record
                .file
                .as_deref()
                .is_some_and(|file| self.dir.join(file).is_file());
        let final_failure = record.status == Status::Failed
            && codes::exit_for(
                record.code.as_deref().unwrap_or_default(),
                record.retryable.unwrap_or(true),
            ) == Exit::Final;
        (read || final_failure).then_some(record)
    }

    pub fn past(&self) -> impl Iterator<Item = &Record> {
        self.past.values()
    }

    pub fn file_of(&self, url: &str) -> Option<&str> {
        self.past.get(url)?.file.as_deref()
    }

    pub async fn write(&self, record: Record) {
        let _ = self.sender.send(record).await;
    }

    /// Every line handed over is on disk and synced when this returns.
    pub async fn close(self) -> Result<(), Problem> {
        drop(self.sender);
        let path = self.dir.join(FILE_NAME);
        match self.writer.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(io_problem(&path, &error)),
            Err(_) => Err(Problem::local(
                codes::CLI_ERROR,
                "the journal writer stopped",
            )),
        }
    }
}

/// The last line of each URL wins; a line cut off by a crash is skipped, even mid-character.
/// Also whether the file ends inside that cut line, so the next record starts on its own.
fn read_past(path: &Path) -> std::io::Result<(HashMap<String, Record>, bool)> {
    let mut past = HashMap::new();
    let file = match open_no_symlink(path, OpenOptions::new().read(true)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((past, false)),
        Err(error) => return Err(error),
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut cut = false;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok((past, cut));
        }
        cut = line.last() != Some(&b'\n');
        if let Ok(record) = serde_json::from_str::<Record>(&String::from_utf8_lossy(&line)) {
            past.insert(record.url.clone(), record);
        }
    }
}

fn write_all(file: File, mut receiver: mpsc::Receiver<Record>) -> std::io::Result<()> {
    let mut writer = BufWriter::new(file);
    let mut line = Vec::with_capacity(512);
    let mut unsynced = 0;
    while let Some(record) = receiver.blocking_recv() {
        line.clear();
        serde_json::to_writer(&mut line, &record).expect("a record always serializes");
        line.push(b'\n');
        writer.write_all(&line)?;
        unsynced += 1;
        if unsynced >= SYNC_EVERY {
            writer.flush()?;
            writer.get_ref().sync_data()?;
            unsynced = 0;
        }
    }
    writer.flush()?;
    writer.get_ref().sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(url: &str, file: &str) -> Record {
        let mut record = Record::new(url, Format::Markdown, Status::Ok, 10);
        record.file = Some(file.to_owned());
        record
    }

    fn failed(url: &str, code: &str, retryable: bool) -> Record {
        let mut record = Record::new(url, Format::Markdown, Status::Failed, 10);
        record.code = Some(code.to_owned());
        record.retryable = Some(retryable);
        record
    }

    #[tokio::test]
    async fn a_rerun_skips_what_is_read_or_lost_for_good_and_retries_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("e.com")).unwrap();
        std::fs::write(dir.path().join("e.com/a.md"), "a").unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        journal.write(ok("https://e.com/a", "e.com/a.md")).await;
        journal
            .write(ok("https://e.com/gone", "e.com/gone.md"))
            .await;
        journal
            .write(failed("https://e.com/404", "NOT_FOUND", false))
            .await;
        journal
            .write(failed("https://e.com/blocked", "BLOCKED", true))
            .await;
        journal
            .write(failed("https://e.com/later", "TIMEOUT", true))
            .await;
        journal.close().await.unwrap();

        let again = Journal::open(dir.path()).unwrap();

        assert!(
            again
                .done_before("https://e.com/a", Format::Markdown)
                .is_some()
        );
        assert!(again.done_before("https://e.com/a", Format::Json).is_none());
        assert!(
            again
                .done_before("https://e.com/gone", Format::Markdown)
                .is_none()
        );
        assert!(
            again
                .done_before("https://e.com/404", Format::Markdown)
                .is_some()
        );
        assert!(
            again
                .done_before("https://e.com/blocked", Format::Markdown)
                .is_none()
        );
        assert!(
            again
                .done_before("https://e.com/later", Format::Markdown)
                .is_none()
        );
        assert!(
            again
                .done_before("https://e.com/new", Format::Markdown)
                .is_none()
        );
        assert_eq!(again.file_of("https://e.com/a"), Some("e.com/a.md"));
    }

    #[tokio::test]
    async fn a_line_cut_off_by_a_crash_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let line = serde_json::to_string(&failed("https://e.com/x", "NOT_FOUND", false)).unwrap();
        std::fs::write(
            dir.path().join(FILE_NAME),
            format!("{line}\n{{\"v\":1,\"url\":\"https://e."),
        )
        .unwrap();

        let journal = Journal::open(dir.path()).unwrap();

        assert_eq!(journal.past().count(), 1);
    }

    #[tokio::test]
    async fn a_resume_after_a_cut_mid_character_writes_its_records_on_their_own_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("e.com")).unwrap();
        std::fs::write(dir.path().join("e.com/new.md"), "n").unwrap();
        let line = serde_json::to_string(&failed("https://e.com/x", "NOT_FOUND", false)).unwrap();
        let mut bytes = format!("{line}\n{{\"v\":1,\"url\":\"https://e.com/caf\u{e9}").into_bytes();
        bytes.pop();
        std::fs::write(dir.path().join(FILE_NAME), &bytes).unwrap();

        let first = Journal::open(dir.path()).unwrap();
        first.write(ok("https://e.com/new", "e.com/new.md")).await;
        first.close().await.unwrap();
        let second = Journal::open(dir.path()).unwrap();

        assert!(
            second
                .done_before("https://e.com/new", Format::Markdown)
                .is_some()
        );
        assert_eq!(second.past().count(), 2);
        let written = std::fs::read(dir.path().join(FILE_NAME)).unwrap();
        let last = written.split(|byte| *byte == b'\n').rev().nth(1).unwrap();
        assert!(serde_json::from_slice::<Record>(last).is_ok());
        second.close().await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_journal_or_lock_planted_as_a_symlink_is_refused_and_its_target_untouched() {
        for name in [FILE_NAME, LOCK_NAME] {
            let dir = tempfile::tempdir().unwrap();
            let victim = dir.path().join("victim");
            std::fs::write(&victim, "keep").unwrap();
            std::os::unix::fs::symlink(&victim, dir.path().join(name)).unwrap();

            let refused = Journal::open(dir.path()).err().unwrap();

            assert_eq!(refused.exit(), Exit::Usage, "{name}");
            assert!(refused.message.contains("symlink"), "{}", refused.message);
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        }
    }

    #[tokio::test]
    async fn a_second_run_into_the_same_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let first = Journal::open(dir.path()).unwrap();

        let second = Journal::open(dir.path()).err().unwrap();

        assert_eq!(second.exit(), Exit::Usage);
        first.close().await.unwrap();
        assert!(Journal::open(dir.path()).is_ok());
    }
}
