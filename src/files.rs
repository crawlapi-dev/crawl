//! The tool's files: written whole or not at all (a new temporary file beside it, synced, then
//! renamed), opened never through a symlink, and a folder proved writable before a page is paid for.

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::problem::Problem;

pub const PRIVATE: u32 = 0o600;
pub const SHARED: u32 = 0o644;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let temp = temp_beside(path);
    let written = write_new(&temp, bytes, mode, true).and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Atomic create + write + rename without `sync_all`, for ephemeral spill files and batch output
/// files whose durability is tracked by the journal.
pub fn write_atomic_fast(path: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    let temp = temp_beside(path);
    let written = write_new(&temp, bytes, mode, false).and_then(|()| fs::rename(&temp, path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

pub fn write_atomic_fast_chunks<'a>(
    path: &Path,
    chunks: impl IntoIterator<Item = &'a [u8]>,
    mode: u32,
) -> std::io::Result<usize> {
    let temp = temp_beside(path);
    let written = write_new_chunks(&temp, chunks, mode).and_then(|total| {
        fs::rename(&temp, path)?;
        Ok(total)
    });
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Directories newly created by `prepare`, deepest first, so a failed scrape leaves no empty
/// folders behind.
#[derive(Debug, Default)]
pub struct Prepared {
    created: Vec<PathBuf>,
}

impl Prepared {
    pub fn cleanup(self) {
        for dir in self.created {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// Makes the folder `path` goes in and proves a file can be written there.
pub fn prepare(path: &Path) -> std::io::Result<Prepared> {
    let parent = parent_of(path);
    let mut created = Vec::new();
    let mut cursor = Some(parent);
    while let Some(dir) = cursor {
        if dir.as_os_str().is_empty() || dir == Path::new(".") || dir.exists() {
            break;
        }
        created.push(dir.to_path_buf());
        cursor = dir.parent();
    }
    fs::create_dir_all(parent)?;
    let prepared = Prepared { created };
    let probe = temp_beside(path);
    if let Err(error) =
        write_new(&probe, b"", PRIVATE, false).and_then(|()| fs::remove_file(&probe))
    {
        let _ = fs::remove_file(&probe);
        prepared.cleanup();
        return Err(error);
    }
    Ok(prepared)
}

/// Opens `path` itself, never a symlink in its place: refused when one is there, and on Unix by
/// `O_NOFOLLOW` at the open, so a link planted in between is refused too.
pub fn open_no_symlink(path: &Path, options: &mut OpenOptions) -> std::io::Result<File> {
    let refusal = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "is a symlink; refusing to open through it",
        )
    };
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(refusal());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path).map_err(|error| {
        #[cfg(unix)]
        if error.raw_os_error() == Some(libc::ELOOP) {
            return refusal();
        }
        error
    })
}

/// A file or folder of the caller's that cannot be used: the command or its place is wrong, not
/// the tool.
pub fn io_problem(path: &Path, error: &std::io::Error) -> Problem {
    Problem::usage(format!("{}: {error}", path.display()))
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn temp_beside(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    parent_of(path).join(format!(".{name}.{}.tmp", unique_suffix()))
}

fn open_new(path: &Path, mode: u32) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    // create_new is O_CREAT|O_EXCL: it refuses any existing path, a planted symlink included.
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options.open(path)
}

fn write_new(path: &Path, bytes: &[u8], mode: u32, sync: bool) -> std::io::Result<()> {
    let mut file = open_new(path, mode)?;
    file.write_all(bytes)?;
    if sync {
        file.sync_all()?;
    }
    Ok(())
}

fn write_new_chunks<'a>(
    path: &Path,
    chunks: impl IntoIterator<Item = &'a [u8]>,
    mode: u32,
) -> std::io::Result<usize> {
    let file = open_new(path, mode)?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    let mut total = 0usize;
    for chunk in chunks {
        writer.write_all(chunk)?;
        total += chunk.len();
    }
    writer.flush()?;
    Ok(total)
}

fn unique_suffix() -> String {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{seq}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_replaces_the_file_and_leaves_no_temporary_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("page.md");
        fs::write(&path, "old").unwrap();

        write_atomic(&path, b"new", SHARED).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn prepare_makes_the_folder_and_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/page.md");

        let prepared = prepare(&path).unwrap();

        assert!(dir.path().join("a/b").is_dir());
        assert_eq!(fs::read_dir(dir.path().join("a/b")).unwrap().count(), 0);
        prepared.cleanup();
        assert!(!dir.path().join("a").exists());
        assert!(dir.path().is_dir());
        fs::write(dir.path().join("file"), "x").unwrap();
        assert!(prepare(&dir.path().join("file/page.md")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_is_never_opened_through() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let refused = open_no_symlink(&link, OpenOptions::new().append(true).create(true));

        assert!(refused.unwrap_err().to_string().contains("symlink"));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        assert!(open_no_symlink(&victim, OpenOptions::new().read(true)).is_ok());
        let problem = io_problem(&link, &std::io::Error::other("x"));
        assert_eq!(problem.exit(), crate::codes::Exit::Usage);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_never_readable_by_others() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");

        write_atomic(&path, b"x", PRIVATE).unwrap();

        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
