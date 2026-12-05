//! Where the key lives: `CRAWLAPI_API_KEY` first, then `credentials.toml` in the config folder,
//! readable by its owner only and never written through a symlink.

use std::fs;
use std::path::{Path, PathBuf};

use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::problem::Problem;
use crate::{codes, files};

pub const ENV_KEY: &str = "CRAWLAPI_API_KEY";
const FILE_NAME: &str = "credentials.toml";
const PENDING_FILE_NAME: &str = "pending-login.toml";
pub const KEY_TAIL_CHARS: usize = 43;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    Env,
    File(PathBuf),
}

impl std::fmt::Display for KeySource {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeySource::Env => out.write_str(ENV_KEY),
            KeySource::File(path) => write!(out, "{}", path.display()),
        }
    }
}

#[derive(Debug)]
pub struct StoredKey {
    pub key: SecretString,
    pub source: KeySource,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    api_key: SecretString,
}

#[derive(Serialize)]
struct Written<'a> {
    api_key: &'a str,
}

#[derive(Debug, Clone)]
pub struct PendingLogin {
    pub device_code: SecretString,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: String,
    pub app_url: String,
    pub expires_at_s: u64,
    pub interval_s: u64,
    pub next_poll_at_s: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingRecord {
    device_code: SecretString,
    user_code: String,
    verification_uri: String,
    verification_uri_complete: String,
    app_url: String,
    expires_at_s: u64,
    interval_s: u64,
    next_poll_at_s: u64,
}

#[derive(Serialize)]
struct WrittenPending<'a> {
    device_code: &'a str,
    user_code: &'a str,
    verification_uri: &'a str,
    verification_uri_complete: &'a str,
    app_url: &'a str,
    expires_at_s: u64,
    interval_s: u64,
    next_poll_at_s: u64,
}

pub fn path_in(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

pub fn pending_path_in(dir: &Path) -> PathBuf {
    dir.join(PENDING_FILE_NAME)
}

/// `^ck_[A-Za-z0-9_-]{43}$`, the shape `auth/keys.py` (`KEY_SHAPE`) mints.
pub fn key_shape_valid(key: &str) -> bool {
    key.strip_prefix("ck_").is_some_and(|tail| {
        tail.len() == KEY_TAIL_CHARS
            && tail
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

pub fn lookup(dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<StoredKey, Problem> {
    if let Some(key) = env(ENV_KEY)
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
    {
        return Ok(StoredKey {
            key: SecretString::from(key),
            source: KeySource::Env,
        });
    }
    let path = path_in(dir);
    match read(&path)? {
        Some(key) => Ok(StoredKey {
            key,
            source: KeySource::File(path),
        }),
        None => Err(Problem::local(
            codes::NO_API_KEY,
            format!("No API key: run `crawl login`, or set {ENV_KEY}."),
        )),
    }
}

fn read_private(path: &Path) -> Result<Option<Zeroizing<String>>, Problem> {
    let unreadable = |error: std::io::Error| refused(path, &format!(": {error}"));
    let mut file = match files::open_no_symlink(path, fs::OpenOptions::new().read(true)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(error)),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().map_err(unreadable)?.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(refused(
                path,
                &format!(
                    " can be read by other users; run `chmod 600 {}`",
                    path.display()
                ),
            ));
        }
    }
    let mut text = Zeroizing::new(String::new());
    std::io::Read::read_to_string(&mut file, &mut text).map_err(unreadable)?;
    Ok(Some(text))
}

/// The saved key, read from the file itself (never through a symlink) and only when no one else
/// can read it; a file that cannot be used is a refused key, not a bug.
pub fn read(path: &Path) -> Result<Option<SecretString>, Problem> {
    let Some(text) = read_private(path)? else {
        return Ok(None);
    };
    let credentials: Credentials =
        toml::from_str(&text).map_err(|_| refused(path, " is not `api_key = \"ck_…\"`"))?;
    Ok(Some(credentials.api_key))
}

/// Written whole, 0600 from its first byte, in a folder only its owner can enter.
pub fn save(dir: &Path, key: &SecretString) -> Result<PathBuf, Problem> {
    let path = path_in(dir);
    create_private_dir(dir)?;
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(refused(
            &path,
            " is a symlink; refusing to write a key through it",
        ));
    }
    let text = Zeroizing::new(
        toml::to_string(&Written {
            api_key: key.expose_secret(),
        })
        .expect("a string always serializes"),
    );
    files::write_atomic(&path, text.as_bytes(), files::PRIVATE)
        .map_err(|error| files::io_problem(&path, &error))?;
    Ok(path)
}

pub fn delete(dir: &Path) -> Result<bool, Problem> {
    let path = path_in(dir);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(files::io_problem(&path, &error)),
    }
}

pub fn read_pending(dir: &Path) -> Result<Option<PendingLogin>, Problem> {
    let path = pending_path_in(dir);
    let Some(text) = read_private(&path)? else {
        return Ok(None);
    };
    let Ok(record) = toml::from_str::<PendingRecord>(&text) else {
        let _ = fs::remove_file(&path);
        return Ok(None);
    };
    Ok(Some(PendingLogin {
        device_code: record.device_code,
        user_code: record.user_code,
        verification_uri: record.verification_uri,
        verification_uri_complete: record.verification_uri_complete,
        app_url: record.app_url,
        expires_at_s: record.expires_at_s,
        interval_s: record.interval_s,
        next_poll_at_s: record.next_poll_at_s,
    }))
}

pub fn save_pending(dir: &Path, pending: &PendingLogin) -> Result<PathBuf, Problem> {
    let path = pending_path_in(dir);
    create_private_dir(dir)?;
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(refused(
            &path,
            " is a symlink; refusing to write pending sign-in state through it",
        ));
    }
    let text = Zeroizing::new(
        toml::to_string(&WrittenPending {
            device_code: pending.device_code.expose_secret(),
            user_code: &pending.user_code,
            verification_uri: &pending.verification_uri,
            verification_uri_complete: &pending.verification_uri_complete,
            app_url: &pending.app_url,
            expires_at_s: pending.expires_at_s,
            interval_s: pending.interval_s,
            next_poll_at_s: pending.next_poll_at_s,
        })
        .expect("pending login always serializes"),
    );
    files::write_atomic(&path, text.as_bytes(), files::PRIVATE)
        .map_err(|error| files::io_problem(&path, &error))?;
    Ok(path)
}

pub fn delete_pending(dir: &Path) {
    let _ = fs::remove_file(pending_path_in(dir));
}

fn create_private_dir(dir: &Path) -> Result<(), Problem> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .map_err(|error| files::io_problem(dir, &error))
}

fn refused(path: &Path, why: &str) -> Problem {
    Problem::local("UNAUTHORIZED", format!("{}{why}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SecretString {
        SecretString::from(format!("ck_{}", "a".repeat(43)))
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn a_key_is_ck_and_43_url_safe_characters() {
        assert!(key_shape_valid(&format!(
            "ck_{}",
            "Ab9_-".repeat(8) + "xyz"
        )));
        assert!(!key_shape_valid(&format!("ck_{}", "a".repeat(42))));
        assert!(!key_shape_valid(&format!("ck_{}", "a".repeat(44))));
        assert!(!key_shape_valid(&format!("ck_{}+", "a".repeat(42))));
        assert!(!key_shape_valid(&format!("sk_{}", "a".repeat(43))));
    }

    #[test]
    fn the_environment_wins_over_the_file() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &key()).unwrap();
        let env = |name: &str| (name == ENV_KEY).then(|| " ck_from_env ".to_owned());

        let found = lookup(dir.path(), &env).unwrap();

        assert_eq!(found.source, KeySource::Env);
        assert_eq!(found.key.expose_secret(), "ck_from_env");
        let blank = |name: &str| (name == ENV_KEY).then(|| "  ".to_owned());
        let file = lookup(dir.path(), &blank).unwrap();
        assert_eq!(file.source, KeySource::File(path_in(dir.path())));
    }

    #[test]
    fn no_key_anywhere_is_no_api_key() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            lookup(dir.path(), &no_env).unwrap_err().code,
            codes::NO_API_KEY
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_key_is_private_from_its_first_byte_and_reads_back() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("crawlapi");

        let path = save(&dir, &key()).unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&path)), (0o700, 0o600));
        assert_eq!(
            lookup(&dir, &no_env).unwrap().key.expose_secret(),
            key().expose_secret()
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        save(&dir, &SecretString::from(format!("ck_{}", "b".repeat(43)))).unwrap();
        assert!(read(&path).unwrap().unwrap().expose_secret().ends_with('b'));
    }

    #[cfg(unix)]
    #[test]
    fn a_file_others_can_read_is_refused_with_the_chmod_to_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = save(dir.path(), &key()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let refused = lookup(dir.path(), &no_env).unwrap_err();

        assert!(
            refused
                .message
                .contains(&format!("chmod 600 {}", path.display()))
        );
        assert_eq!(refused.exit(), crate::codes::Exit::Auth);
        fs::write(&path, "not toml").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            lookup(dir.path(), &no_env).unwrap_err().exit(),
            crate::codes::Exit::Auth
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_neither_read_nor_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("elsewhere.toml");
        fs::write(&elsewhere, "api_key = \"ck_x\"").unwrap();
        std::os::unix::fs::symlink(&elsewhere, path_in(dir.path())).unwrap();

        let read_refused = lookup(dir.path(), &no_env).unwrap_err();
        let write_refused = save(dir.path(), &key()).unwrap_err();

        assert!(read_refused.message.contains("symlink"));
        assert!(write_refused.message.contains("symlink"));
        assert_eq!(read_refused.exit(), crate::codes::Exit::Auth);
        assert_eq!(write_refused.exit(), crate::codes::Exit::Auth);
        assert_eq!(
            fs::read_to_string(&elsewhere).unwrap(),
            "api_key = \"ck_x\""
        );
    }

    #[test]
    fn delete_removes_the_file_and_says_whether_there_was_one() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), &key()).unwrap();

        assert!(delete(dir.path()).unwrap());
        assert!(!delete(dir.path()).unwrap());
        assert!(!path_in(dir.path()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn pending_login_is_private_refuses_symlinks_and_loose_modes_and_recovers_corrupt() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let pending = PendingLogin {
            device_code: SecretString::from("d".repeat(43)),
            user_code: "WDJB-MJHT".into(),
            verification_uri: "https://app.crawlapi.dev/cli".into(),
            verification_uri_complete: "https://app.crawlapi.dev/cli?code=WDJB-MJHT".into(),
            app_url: "https://app.crawlapi.dev".into(),
            expires_at_s: 9_999_999_999,
            interval_s: 5,
            next_poll_at_s: 0,
        };

        let path = save_pending(dir.path(), &pending).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let back = read_pending(dir.path()).unwrap().unwrap();
        assert_eq!(back.user_code, "WDJB-MJHT");
        assert_eq!(back.device_code.expose_secret(), "d".repeat(43));

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            read_pending(dir.path())
                .unwrap_err()
                .message
                .contains("chmod 600")
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, "corrupt = [").unwrap();
        assert!(read_pending(dir.path()).unwrap().is_none());
        assert!(!path.exists());

        let elsewhere = dir.path().join("elsewhere.toml");
        fs::write(&elsewhere, "x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        assert!(
            save_pending(dir.path(), &pending)
                .unwrap_err()
                .message
                .contains("symlink")
        );
        assert!(
            read_pending(dir.path())
                .unwrap_err()
                .message
                .contains("symlink")
        );
    }
}
