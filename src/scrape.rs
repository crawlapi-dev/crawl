//! One page: read it, then print it, write it, or list its links, and say what it cost. A file
//! to write is made ready before the page is asked for, so a page is never paid for and lost.

use std::path::Path;
use std::time::Instant;

use serde_json::json;

use crate::api::{self, Page};
use crate::args::{self, ReadArgs};
use crate::codes::Exit;
use crate::files;
use crate::output;
use crate::problem::{Problem, with_url};
use crate::progress::{self, Progress};
use crate::report;
use crate::session::Session;
use crate::wire::Format;

/// `example.com` means `https://example.com`; anything with a scheme is sent as typed.
pub fn normalize(url: &str) -> String {
    let url = url.trim();
    if has_scheme(url) {
        url.to_owned()
    } else {
        format!("https://{url}")
    }
}

/// RFC 3986: `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )` before the first `://`, so a `://`
/// further on, in a query, is not one.
fn has_scheme(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.starts_with(|ch: char| ch.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || "+-.".contains(ch))
    })
}

pub async fn run(session: &Session, typed: &str, read: &ReadArgs) -> Exit {
    let url = normalize(typed);
    let action = format!("read {}", report::shown_url(&url));
    let (resolved_format, schema) = match args::load_schema(&read.page) {
        Ok(loaded) => loaded,
        Err(problem) => return session.fail(Some(typed), &action, &problem),
    };
    let page_args = args::PageArgs {
        format: resolved_format,
        timeout: read.page.timeout,
        schema: None,
    };
    let settings = match session.settings(&page_args) {
        Ok(settings) => settings,
        Err(problem) => return session.fail(Some(typed), &action, &problem),
    };
    let client = match session.client_for_mode(&settings, "page") {
        Ok(client) => client,
        Err(problem) => return session.fail(Some(typed), &action, &problem),
    };
    let file = args::output_file(read.output.as_deref()).filter(|_| !session.global.json);
    let prepared = match file.map(ready).transpose() {
        Ok(prepared) => prepared,
        Err(problem) => return session.fail(Some(typed), &action, &problem),
    };
    let shown = progress::wanted(session.global.quiet, session.agent.is_some());
    let spinner = Progress::spinner(shown, &report::shown_url(&url));
    let started = Instant::now();
    let scrape = client.scrape_with_schema(
        &url,
        settings.format,
        settings.timeout_ms,
        schema.as_ref(),
        api::READ,
    );
    let result = tokio::select! {
        scrape = scrape => scrape.result,
        _ = tokio::signal::ctrl_c() => Err(Problem::interrupted(true)),
    };
    spinner.finish();
    match result {
        Ok(page) => {
            if let Err(problem) = present(
                session,
                typed,
                read,
                file,
                settings.format,
                schema.is_some(),
                &page,
            ) {
                if let Some(prepared) = prepared {
                    prepared.cleanup();
                }
                let problem = problem.billed(&page.scraped.usage, page.request_id.clone());
                return session.fail(Some(typed), &action, &problem);
            }
            if !session.global.quiet {
                notes(session, &url, read.links, file.is_some(), &page, started);
            }
            Exit::Ok
        }
        Err(problem) => {
            if let Some(prepared) = prepared {
                prepared.cleanup();
            }
            session.fail(Some(typed), &action, &problem)
        }
    }
}

fn ready(path: &Path) -> Result<files::Prepared, Problem> {
    if path.is_dir() {
        return Err(Problem::usage(format!(
            "{}: is a folder; one page needs a file path",
            path.display()
        )));
    }
    files::prepare(path).map_err(|error| files::io_problem(path, &error))
}

/// With `--json` the answer on stdout, `--links` making it the links alone; else the page or its
/// links, one a line, to `file` or stdout.
fn present(
    session: &Session,
    typed: &str,
    read: &ReadArgs,
    file: Option<&Path>,
    format: Format,
    has_schema: bool,
    page: &Page,
) -> Result<(), Problem> {
    let data = &page.scraped.data;
    if session.global.json {
        if read.links {
            let mut links = json!({
                "url": typed,
                "success": true,
                "request_id": page.request_id,
                "links": data.links,
                "usage": page.scraped.usage,
            });
            if data.metadata.login_required {
                links["metadata"] = json!({"login_required": true});
            }
            output::json(&links);
        } else if output::stdout_is_tty() {
            output::json(&with_url(Some(typed), page.envelope()));
        } else {
            output::answer_line(&page.json_line_with_url(typed));
        }
        return Ok(());
    }
    if read.links {
        let mut text = data.links.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        return emit(file, &text);
    }
    let pretty = file.is_some() || output::stdout_is_tty();
    emit(file, &data.text_for(format, pretty, has_schema))
}

fn emit(path: Option<&Path>, text: &str) -> Result<(), Problem> {
    match path {
        Some(path) => files::write_atomic(path, text.as_bytes(), files::SHARED)
            .map_err(|error| files::io_problem(path, &error)),
        None => {
            output::answer(text);
            Ok(())
        }
    }
}

/// The receipt when a person watches stderr or stdout carried nothing, the file taking the page.
/// With `--json` a sign-in wall is already `metadata.login_required` on stdout.
fn notes(session: &Session, url: &str, links: bool, to_file: bool, page: &Page, started: Instant) {
    let data = &page.scraped.data;
    let metadata = &data.metadata;
    if metadata.login_required {
        if !session.global.json {
            report::login_wall(url);
        }
    } else if output::stderr_is_tty() || to_file {
        let links = links.then_some(data.links.len());
        report::receipt(url, &page.scraped.usage, started.elapsed(), links);
    }
    if metadata.truncated {
        report::truncated();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_host_gets_https_and_a_scheme_is_kept() {
        assert_eq!(normalize("example.com"), "https://example.com");
        assert_eq!(
            normalize(" example.com/a?b=1 "),
            "https://example.com/a?b=1"
        );
        assert_eq!(normalize("http://example.com"), "http://example.com");
    }

    #[test]
    fn a_scheme_in_the_query_is_not_the_url_scheme() {
        assert_eq!(
            normalize("example.com/go?u=https://x.com"),
            "https://example.com/go?u=https://x.com"
        );
        assert_eq!(normalize("example.com/a://b"), "https://example.com/a://b");
        assert_eq!(normalize("://x.com"), "https://://x.com");
        assert_eq!(normalize("git+ssh://h/r"), "git+ssh://h/r");
        assert_eq!(normalize("HTTPS://E.com"), "HTTPS://E.com");
    }

    #[test]
    fn a_folder_or_an_unwritable_place_for_one_page_is_refused_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), "x").unwrap();

        let folder = ready(dir.path()).unwrap_err();
        let blocked = ready(&dir.path().join("file/page.md")).unwrap_err();
        ready(&dir.path().join("new/deep/page.md")).unwrap();

        assert_eq!((folder.exit(), blocked.exit()), (Exit::Usage, Exit::Usage));
        assert!(folder.message.contains("is a folder"), "{}", folder.message);
        assert!(dir.path().join("new/deep").is_dir());
    }

    #[test]
    fn the_answer_wait_covers_the_page_deadline_under_the_edges_cut() {
        assert_eq!(api::answer_wait(None).as_secs(), 60);
        assert_eq!(api::answer_wait(Some(45_000)).as_secs(), 75);
        assert_eq!(api::answer_wait(Some(60_000)).as_secs(), 90);
    }
}
