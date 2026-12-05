//! What every command starts from: the global flags, the agent reading, and the environment.

use std::path::PathBuf;

use crate::api::{Backoff, Client};
use crate::args::{Global, PageArgs};
use crate::auth::store::{self, KeySource, StoredKey};
use crate::codes::Exit;
use crate::config::{self, Flags, Settings};
use crate::output;
use crate::problem::Problem;
use crate::report;

pub struct Session {
    pub global: Global,
    pub agent: Option<String>,
    pub cwd: PathBuf,
    pub backoff: Backoff,
}

pub fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

impl Session {
    pub fn settings(&self, page: &PageArgs) -> Result<Settings, Problem> {
        let flags = Flags {
            format: page.format,
            timeout_ms: page.timeout,
        };
        config::load(&flags, &env, &self.cwd).map_err(Problem::usage)
    }

    pub fn key(&self, settings: &Settings) -> Result<StoredKey, Problem> {
        let stored = store::lookup(&settings.dir, &env)?;
        output::remember_secret(&stored.key);
        Ok(stored)
    }

    /// A client carrying the key in use.
    pub fn client_for_mode(&self, settings: &Settings, mode: &str) -> Result<Client, Problem> {
        let stored = self.key(settings)?;
        Client::keyed_with_mode(
            settings,
            stored,
            Some(mode),
            self.agent.as_deref(),
            self.backoff,
        )
    }

    /// For the account commands: their settings, the client, and where its key came from.
    pub fn account_client(&self) -> Result<(Settings, Client, KeySource), Problem> {
        let settings = self.settings(&PageArgs::default())?;
        let stored = self.key(&settings)?;
        let source = stored.source.clone();
        let client = Client::keyed(&settings, stored, self.agent.as_deref(), self.backoff)?;
        Ok((settings, client, source))
    }

    pub fn may_open_browser(&self, no_browser: bool) -> bool {
        !no_browser && !self.global.json && self.agent.is_none() && !headless(&env)
    }

    /// The failure on stdout as JSON with `--json`, else told on stderr; its exit code.
    pub fn fail(&self, url: Option<&str>, action: &str, problem: &Problem) -> Exit {
        if self.global.json {
            output::json(&problem.document(url));
        } else {
            report::failure(action, problem);
        }
        problem.exit()
    }
}

/// Over SSH, in CI, or on a Linux box without a display, a browser would open nowhere useful.
pub fn headless(env: &dyn Fn(&str) -> Option<String>) -> bool {
    let set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    set("SSH_CONNECTION")
        || set("SSH_TTY")
        || set("CI")
        || (cfg!(target_os = "linux") && !set("DISPLAY") && !set("WAYLAND_DISPLAY"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_or_automated_session_opens_no_browser() {
        let with = |name: &'static str| move |asked: &str| (asked == name).then(|| "1".to_owned());
        for name in ["SSH_CONNECTION", "SSH_TTY", "CI"] {
            assert!(headless(&with(name)), "{name}");
        }
        let desktop = |asked: &str| (asked == "DISPLAY").then(|| ":0".to_owned());
        assert!(!headless(&desktop));
    }
}
