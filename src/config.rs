//! Settings in their one order: flag, environment, `./.crawlapi.toml`, the user's
//! `config.toml`, built-in default. The project file never holds secrets or addresses, and an
//! address set empty or not an origin stops the command instead of falling back to production.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::wire::Format;

pub const DEFAULT_API_URL: &str = "https://api.crawlapi.dev";
pub const DEFAULT_APP_URL: &str = "https://app.crawlapi.dev";
pub const MIN_TIMEOUT_MS: u32 = 1_000;
pub const MAX_TIMEOUT_MS: u32 = 60_000;
const PROJECT_FILE: &str = ".crawlapi.toml";
const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Clone)]
pub struct Settings {
    pub api_url: String,
    pub app_url: String,
    pub format: Format,
    pub timeout_ms: Option<u32>,
    pub dir: PathBuf,
}

#[derive(Debug, Default)]
pub struct Flags {
    pub format: Option<Format>,
    pub timeout_ms: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct UserFile {
    #[serde(rename = "version")]
    _version: Option<u32>,
    api_url: Option<String>,
    app_url: Option<String>,
    default_format: Option<Format>,
    default_timeout: Option<Duration>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ProjectFile {
    format: Option<Format>,
    timeout: Option<Duration>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Duration {
    Text(String),
    Seconds(u64),
}

impl Duration {
    fn millis(&self, file: &Path) -> Result<u32, String> {
        match self {
            Duration::Text(text) => parse_timeout(text),
            Duration::Seconds(seconds) => parse_timeout(&seconds.to_string()),
        }
        .map_err(|problem| format!("{}: {problem}", file.display()))
    }
}

/// `30s`, `45000ms`, `1m`, or a bare number of seconds; 1s to 60s.
pub fn parse_timeout(text: &str) -> Result<u32, String> {
    let text = text.trim();
    let (number, unit_ms) = if let Some(ms) = text.strip_suffix("ms") {
        (ms, 1)
    } else if let Some(seconds) = text.strip_suffix('s') {
        (seconds, 1_000)
    } else if let Some(minutes) = text.strip_suffix('m') {
        (minutes, 60_000)
    } else {
        (text, 1_000)
    };
    let millis = number
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|value| value.checked_mul(unit_ms))
        .ok_or_else(|| format!("`{text}` is not a duration like 30s, 45000ms or 1m"))?;
    u32::try_from(millis)
        .ok()
        .filter(|ms| (MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(ms))
        .ok_or_else(|| format!("the timeout must be between 1s and 60s, not `{text}`"))
}

pub fn config_dir(env: &dyn Fn(&str) -> Option<String>) -> Result<PathBuf, String> {
    if let Some(dir) = env("CRAWLAPI_CONFIG_DIR").filter(|dir| !dir.trim().is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    use etcetera::BaseStrategy;
    etcetera::choose_base_strategy()
        .map(|base| base.config_dir().join("crawlapi"))
        .map_err(|_| "no home folder to keep settings in; set CRAWLAPI_CONFIG_DIR".to_owned())
}

pub fn load(
    flags: &Flags,
    env: &dyn Fn(&str) -> Option<String>,
    cwd: &Path,
) -> Result<Settings, String> {
    let dir = config_dir(env)?;
    let user_path = dir.join(CONFIG_FILE);
    let user: UserFile = read_toml(&user_path)?.unwrap_or_default();
    let project_path = cwd.join(PROJECT_FILE);
    let project: ProjectFile = read_toml(&project_path)?.unwrap_or_default();

    let timeout_ms = match (flags.timeout_ms, &project.timeout, &user.default_timeout) {
        (Some(ms), _, _) => Some(ms),
        (None, Some(duration), _) => Some(duration.millis(&project_path)?),
        (None, None, Some(duration)) => Some(duration.millis(&user_path)?),
        (None, None, None) => None,
    };
    let from_env = |name: &str| env(name).map(|value| (value, name.to_owned()));
    let from_file = |key: &str, value: Option<String>| {
        value.map(|value| (value, format!("{}: {key}", user_path.display())))
    };
    Ok(Settings {
        api_url: origin(
            from_env("CRAWLAPI_API_URL").or(from_file("api_url", user.api_url)),
            DEFAULT_API_URL,
        )?,
        app_url: origin(
            from_env("CRAWLAPI_APP_URL").or(from_file("app_url", user.app_url)),
            DEFAULT_APP_URL,
        )?,
        format: flags
            .format
            .or(project.format)
            .or(user.default_format)
            .unwrap_or_default(),
        timeout_ms,
        dir,
    })
}

/// The address set, with where it was set, as an http(s) origin with no trailing slash, or the default when none is set.
fn origin(set: Option<(String, String)>, default: &str) -> Result<String, String> {
    let Some((value, from)) = set else {
        return Ok(default.to_owned());
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(format!(
            "{from} is set to an empty value; unset it to use the default ({default})"
        ));
    }
    let refused = || format!("{from} is `{value}`, not an address like {default}");
    let url = url::Url::parse(value).map_err(|_| refused())?;
    let bare = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none();
    if bare {
        Ok(url.origin().ascii_serialization())
    } else {
        Err(refused())
    }
}

fn read_toml<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text)
            .map(Some)
            .map_err(|error| format!("{}: {}", path.display(), error.message())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, String)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn durations_read_as_people_write_them() {
        assert_eq!(parse_timeout("30s"), Ok(30_000));
        assert_eq!(parse_timeout("45000ms"), Ok(45_000));
        assert_eq!(parse_timeout("1m"), Ok(60_000));
        assert_eq!(parse_timeout("20"), Ok(20_000));
        for bad in [
            "0s",
            "61s",
            "999ms",
            "2m",
            "fast",
            "",
            "-5s",
            "99999999999999999999",
        ] {
            assert!(parse_timeout(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn built_in_defaults_apply_with_nothing_set() {
        let home = tempfile::tempdir().unwrap();
        let env = env_of(&[("CRAWLAPI_CONFIG_DIR", home.path().display().to_string())]);

        let settings = load(&Flags::default(), &env, home.path()).unwrap();

        assert_eq!(settings.api_url, DEFAULT_API_URL);
        assert_eq!(settings.app_url, DEFAULT_APP_URL);
        assert_eq!(settings.format, Format::Markdown);
        assert_eq!(settings.timeout_ms, None);
        assert_eq!(settings.dir, home.path());
    }

    #[test]
    fn a_flag_beats_the_environment_the_project_file_and_the_user_file() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join(CONFIG_FILE),
            "version = 1\napi_url = \"http://user\"\napp_url = \"http://user-app/\"\ndefault_format = \"json\"\ndefault_timeout = \"50s\"\n",
        )
        .unwrap();
        let env = env_of(&[
            ("CRAWLAPI_CONFIG_DIR", home.path().display().to_string()),
            ("CRAWLAPI_API_URL", "http://env/".to_owned()),
        ]);

        let from_user = load(&Flags::default(), &env, project.path()).unwrap();
        std::fs::write(
            project.path().join(PROJECT_FILE),
            "format = \"markdown\"\ntimeout = 20\n",
        )
        .unwrap();
        let from_project = load(&Flags::default(), &env, project.path()).unwrap();
        let flags = Flags {
            format: Some(Format::Json),
            timeout_ms: Some(5_000),
        };
        let from_flags = load(&flags, &env, project.path()).unwrap();

        assert_eq!(from_user.api_url, "http://env");
        assert_eq!(from_user.app_url, "http://user-app");
        assert_eq!(
            (from_user.format, from_user.timeout_ms),
            (Format::Json, Some(50_000))
        );
        assert_eq!(
            (from_project.format, from_project.timeout_ms),
            (Format::Markdown, Some(20_000))
        );
        assert_eq!(
            (from_flags.format, from_flags.timeout_ms),
            (Format::Json, Some(5_000))
        );
    }

    #[test]
    fn a_project_file_cannot_carry_a_key_or_an_address() {
        let home = tempfile::tempdir().unwrap();
        let env = env_of(&[("CRAWLAPI_CONFIG_DIR", home.path().display().to_string())]);
        for line in ["api_key = \"ck_x\"", "api_url = \"http://evil\""] {
            std::fs::write(home.path().join(PROJECT_FILE), line).unwrap();

            let refused = load(&Flags::default(), &env, home.path()).unwrap_err();

            assert!(refused.contains(PROJECT_FILE), "{refused}");
        }
    }

    #[test]
    fn an_address_set_empty_or_not_an_origin_is_refused_not_replaced_by_the_default() {
        let home = tempfile::tempdir().unwrap();
        let dir = ("CRAWLAPI_CONFIG_DIR", home.path().display().to_string());
        for name in ["CRAWLAPI_API_URL", "CRAWLAPI_APP_URL"] {
            for bad in [
                "",
                "   ",
                "not-a-url",
                "ftp://h",
                "http://127.0.0.1:18080/v1",
                "http://h/?a=1",
                "http://h/#x",
                "http://user:pass@h",
            ] {
                let env = env_of(&[dir.clone(), (name, bad.to_owned())]);

                let refused = load(&Flags::default(), &env, home.path()).unwrap_err();

                assert!(refused.contains(name), "{name}={bad:?}: {refused}");
            }
        }
        std::fs::write(home.path().join(CONFIG_FILE), "api_url = \"\"").unwrap();
        let env = env_of(std::slice::from_ref(&dir));
        assert!(
            load(&Flags::default(), &env, home.path())
                .unwrap_err()
                .contains("api_url")
        );
        std::fs::remove_file(home.path().join(CONFIG_FILE)).unwrap();
        let env = env_of(&[dir, ("CRAWLAPI_API_URL", " HTTP://Local:8080/ ".to_owned())]);
        let settings = load(&Flags::default(), &env, home.path()).unwrap();
        assert_eq!(settings.api_url, "http://local:8080");
    }

    #[test]
    fn a_bad_timeout_in_a_file_names_the_file() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(CONFIG_FILE), "default_timeout = \"2h\"").unwrap();
        let env = env_of(&[("CRAWLAPI_CONFIG_DIR", home.path().display().to_string())]);

        let refused = load(&Flags::default(), &env, home.path()).unwrap_err();

        assert!(refused.contains(CONFIG_FILE), "{refused}");
    }
}
