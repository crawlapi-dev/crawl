//! `crawl site <url>`: the start page, then the pages it links to on the same host, breadth
//! first, through `/v1/scrape` and its `data.links` only. The start page is always read;
//! `--include` and `--exclude` narrow the rest by path.

use std::collections::{HashSet, VecDeque};

use url::Url;

use crate::args::{self, SiteArgs};
use crate::batch;
use crate::codes::Exit;
use crate::engine::{self, Job, Next, Source};
use crate::glob::{self, Glob};
use crate::problem::Problem;
use crate::session::Session;
use crate::{report, scrape};

const MAX_LINK_BYTES: usize = 2_048;

pub struct Site {
    scheme: String,
    host: String,
    /// The start's port when it is not its scheme's default.
    port: Option<u16>,
    frontier: VecDeque<Job>,
    seen: HashSet<String>,
    scheduled: u32,
    max_pages: u32,
    max_depth: u32,
    include: Vec<Glob>,
    exclude: Vec<Glob>,
}

/// One address per page: no fragment, no trailing slash but the root's, no credentials.
pub fn canonical(url: &str) -> Option<Url> {
    let mut parsed = Url::parse(url).ok()?;
    let credentials = !parsed.username().is_empty() || parsed.password().is_some();
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() || credentials {
        return None;
    }
    parsed.set_fragment(None);
    let path = parsed.path().to_owned();
    if path.len() > 1 && path.ends_with('/') {
        parsed.set_path(path.trim_end_matches('/'));
    }
    Some(parsed)
}

impl Site {
    /// A crawl from `seed`, or nothing when it is no web address: a word like `docs` is refused
    /// here, before it could be sent as `https://docs`.
    pub fn new(seed: &str, args: &SiteArgs) -> Option<Site> {
        if !args::looks_like_url(seed.trim()) {
            return None;
        }
        let start = canonical(&scrape::normalize(seed))?;
        let mut site = Site {
            scheme: start.scheme().to_owned(),
            host: start.host_str()?.to_owned(),
            port: start.port(),
            frontier: VecDeque::new(),
            seen: HashSet::new(),
            scheduled: 0,
            max_pages: args.max_pages,
            max_depth: args.max_depth,
            include: args
                .include
                .iter()
                .map(|pattern| Glob::new(pattern))
                .collect(),
            exclude: args
                .exclude
                .iter()
                .map(|pattern| Glob::new(pattern))
                .collect(),
        };
        site.seen.insert(start.to_string());
        site.frontier.push_back(Job {
            url: start.to_string(),
            typed: seed.to_owned(),
            depth: 0,
        });
        Some(site)
    }

    /// A link to the start's origin, or nothing. On the default web ports a link on the host's
    /// other web scheme is read in the start's; a start on its own port keeps to that port and
    /// scheme, so another service on the same host is never read.
    fn on_site(&self, link: &str) -> Option<Url> {
        if link.len() > MAX_LINK_BYTES {
            return None;
        }
        let mut url = canonical(link)?;
        if url.host_str() != Some(self.host.as_str()) || url.port() != self.port {
            return None;
        }
        if url.scheme() != self.scheme {
            if self.port.is_some() {
                return None;
            }
            url.set_scheme(&self.scheme).ok()?;
        }
        Some(url)
    }

    /// How many links found on the site wait unread because the page cap was reached.
    pub fn queued_past_cap(&self) -> Option<usize> {
        (self.scheduled >= self.max_pages && !self.frontier.is_empty())
            .then_some(self.frontier.len())
    }

    pub fn queued_len(&self) -> usize {
        self.frontier.len()
    }
}

impl Source for Site {
    async fn next(&mut self) -> Next {
        if self.scheduled >= self.max_pages {
            return Next::Done;
        }
        match self.frontier.pop_front() {
            Some(job) => {
                self.scheduled += 1;
                Next::Job(job)
            }
            None => Next::Wait,
        }
    }

    fn reached(&mut self, job: &Job, final_url: Option<&str>, links: &[String]) {
        if let Some(landed) = final_url.and_then(|url| self.on_site(url)) {
            let address = landed.to_string();
            if address != job.url {
                self.seen.insert(address.clone());
                self.frontier.retain(|queued| queued.url != address);
            }
        }
        if job.depth >= self.max_depth {
            return;
        }
        let max_tracked = (self.max_pages as usize)
            .saturating_mul(20)
            .clamp(200, 2_000);
        for link in links {
            if self.seen.len() >= max_tracked {
                break;
            }
            let Some(url) = self.on_site(link) else {
                continue;
            };
            if !glob::kept(url.path(), &self.include, &self.exclude) {
                continue;
            }
            let address = url.to_string();
            if self.seen.insert(address.clone()) {
                self.frontier.push_back(Job {
                    typed: address.clone(),
                    url: address,
                    depth: job.depth + 1,
                });
            }
        }
    }

    fn kept_links(&self, links: &[String]) -> Option<Vec<String>> {
        Some(
            links
                .iter()
                .filter_map(|link| self.on_site(link))
                .map(String::from)
                .collect(),
        )
    }

    fn finish_note(&self) -> Option<String> {
        Some(match self.queued_past_cap() {
            Some(queued) => format!(
                "hit --max-pages {} ({queued} more links queued)",
                self.max_pages
            ),
            None => "site exhausted".to_owned(),
        })
    }
}

pub async fn run(session: &Session, args: &SiteArgs) -> Exit {
    let action = format!("crawl {}", report::shown_url(&args.url));
    let Some(mut site) = Site::new(&args.url, args) else {
        let problem = Problem::usage(format!(
            "`{}` is not an http(s) address to start from.",
            args.url
        ));
        return session.fail(Some(&args.url), &action, &problem);
    };
    let total = Some(u64::from(args.max_pages));
    let output = args.output.as_deref();
    let run = match batch::start(session, &args.page, output, &args.spend, total, "site").await {
        Ok(run) => run,
        Err(problem) => return session.fail(Some(&args.url), &action, &problem),
    };
    engine::run(run, &mut site).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(extra: &[&str]) -> Site {
        starting("https://e.com/docs/", extra)
    }

    fn starting(url: &str, extra: &[&str]) -> Site {
        let mut argv = vec!["crawl", "site", url];
        argv.extend_from_slice(extra);
        let cli = crate::args::parse_from(argv).unwrap();
        let Some(crate::args::Command::Site(args)) = cli.command else {
            unreachable!()
        };
        Site::new(&args.url, &args).unwrap()
    }

    async fn order(site: &mut Site, links: &[(&str, &[&str])]) -> Vec<(String, u32)> {
        let mut read = Vec::new();
        while let Next::Job(job) = site.next().await {
            let found: Vec<String> = links
                .iter()
                .find(|(url, _)| *url == job.url)
                .map(|(_, found)| found.iter().map(|link| (*link).to_owned()).collect())
                .unwrap_or_default();
            site.reached(&job, None, &found);
            read.push((job.url, job.depth));
        }
        read
    }

    #[test]
    fn an_address_has_one_form() {
        let form = |url: &str| canonical(url).map(String::from);
        assert_eq!(
            form("https://E.com/a/#top").as_deref(),
            Some("https://e.com/a")
        );
        assert_eq!(
            form("https://e.com:443/").as_deref(),
            Some("https://e.com/")
        );
        assert_eq!(
            form("https://e.com/a?b=1#c").as_deref(),
            Some("https://e.com/a?b=1")
        );
        assert_eq!(form("mailto:a@e.com"), None);
        assert_eq!(form("https://user:pass@e.com/"), None);
    }

    #[test]
    fn a_word_is_no_place_to_start_a_crawl() {
        let args = || match crate::args::parse_from(["crawl", "site", "e.com"])
            .unwrap()
            .command
        {
            Some(crate::args::Command::Site(args)) => args,
            _ => unreachable!(),
        };

        assert!(Site::new("not-a-url", &args()).is_none());
        assert!(Site::new("  ", &args()).is_none());
        assert!(Site::new("e.com", &args()).is_some());
    }

    #[tokio::test]
    async fn the_crawl_goes_breadth_first_on_its_host_within_its_depth() {
        let mut crawl = site(&["--max-depth", "1"]);
        let links: &[(&str, &[&str])] = &[
            (
                "https://e.com/docs",
                &[
                    "https://e.com/a",
                    "http://e.com/b/",
                    "https://other.com/x",
                    "https://e.com/docs#x",
                    "https://e.com/a",
                ],
            ),
            ("https://e.com/a", &["https://e.com/deep"]),
        ];

        let read = order(&mut crawl, links).await;

        assert_eq!(
            read,
            [
                ("https://e.com/docs".to_owned(), 0),
                ("https://e.com/a".to_owned(), 1),
                ("https://e.com/b".to_owned(), 1),
            ]
        );
    }

    #[tokio::test]
    async fn the_page_cap_and_the_path_globs_hold() {
        let mut capped = site(&["--max-pages", "2"]);
        let mut narrowed = site(&["--include", "/docs/**", "--exclude", "/docs/old/**"]);
        let links: &[(&str, &[&str])] = &[(
            "https://e.com/docs",
            &[
                "https://e.com/docs/a",
                "https://e.com/docs/old/b",
                "https://e.com/blog",
                "https://e.com/docs/c",
            ],
        )];

        let first_two = order(&mut capped, links).await;
        let kept = order(&mut narrowed, links).await;

        assert_eq!(first_two.len(), 2);
        assert_eq!(
            capped.finish_note().as_deref(),
            Some("hit --max-pages 2 (3 more links queued)")
        );
        let kept: Vec<String> = kept.into_iter().map(|(url, _)| url).collect();
        assert_eq!(
            kept,
            [
                "https://e.com/docs",
                "https://e.com/docs/a",
                "https://e.com/docs/c"
            ]
        );
    }

    #[test]
    fn a_crawl_keeps_to_its_origin_and_its_port() {
        let kept = |site: &Site, link: &str| site.on_site(link).map(String::from);
        let web = starting("https://e.com/", &[]);
        let local = starting("http://127.0.0.1:19000/", &[]);

        assert_eq!(
            kept(&web, "http://e.com/b").as_deref(),
            Some("https://e.com/b")
        );
        assert_eq!(
            kept(&web, "https://e.com:443/c").as_deref(),
            Some("https://e.com/c")
        );
        assert_eq!(kept(&web, "http://e.com:8080/"), None);
        assert_eq!(kept(&web, "http://e.com:443/"), None);
        assert_eq!(
            kept(&local, "http://127.0.0.1:19000/a").as_deref(),
            Some("http://127.0.0.1:19000/a")
        );
        assert_eq!(kept(&local, "http://127.0.0.1:19002/a"), None);
        assert_eq!(kept(&local, "http://127.0.0.1/a"), None);
        assert_eq!(kept(&local, "https://127.0.0.1:19000/a"), None);
    }

    #[test]
    fn only_on_site_links_are_kept_for_a_resumed_crawl() {
        let crawl = site(&[]);
        let links = ["https://e.com/a/".to_owned(), "https://x.com/".to_owned()];

        assert_eq!(
            crawl.kept_links(&links),
            Some(vec!["https://e.com/a".to_owned()])
        );
    }

    #[tokio::test]
    async fn redirected_pages_are_remembered_before_queueing_their_links() {
        let mut crawl = starting("https://docs.e.com", &["--max-depth", "1"]);
        let Next::Job(seed) = crawl.next().await else {
            panic!("expected seed job");
        };
        assert_eq!(seed.url, "https://docs.e.com/");

        crawl.reached(
            &seed,
            Some("https://docs.e.com/introduction/"),
            &[
                "https://docs.e.com/introduction".to_owned(),
                "https://docs.e.com/quickstart".to_owned(),
            ],
        );

        let Next::Job(second) = crawl.next().await else {
            panic!("expected second job");
        };
        assert_eq!(second.url, "https://docs.e.com/quickstart");
        assert!(matches!(crawl.next().await, Next::Wait));
    }

    #[tokio::test]
    async fn redirecting_to_an_already_queued_url_drops_the_duplicate_from_frontier() {
        let mut crawl = starting("https://docs.e.com/", &["--max-depth", "1"]);
        let Next::Job(seed) = crawl.next().await else {
            panic!("expected seed");
        };
        crawl.reached(
            &seed,
            None,
            &[
                "https://docs.e.com/old".to_owned(),
                "https://docs.e.com/new".to_owned(),
                "https://docs.e.com/other".to_owned(),
            ],
        );

        let Next::Job(old) = crawl.next().await else {
            panic!("expected /old");
        };
        assert_eq!(old.url, "https://docs.e.com/old");
        crawl.reached(&old, Some("https://docs.e.com/new"), &[]);

        let Next::Job(next) = crawl.next().await else {
            panic!("expected /other");
        };
        assert_eq!(next.url, "https://docs.e.com/other");
        assert!(matches!(crawl.next().await, Next::Wait));
    }

    #[tokio::test]
    async fn cross_host_redirect_does_not_widen_crawl_scope() {
        let mut crawl = starting("https://docs.e.com/", &["--max-depth", "1"]);
        let Next::Job(seed) = crawl.next().await else {
            panic!("expected seed");
        };
        crawl.reached(
            &seed,
            Some("https://other.e.com/welcome"),
            &[
                "https://other.e.com/guide".to_owned(),
                "https://docs.e.com/guide".to_owned(),
            ],
        );

        let Next::Job(next) = crawl.next().await else {
            panic!("expected same-host guide");
        };
        assert_eq!(next.url, "https://docs.e.com/guide");
        assert!(matches!(crawl.next().await, Next::Wait));
    }
}
