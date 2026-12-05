//! Where a page is written under `-o <folder>`: `<host>/<path>.md`, built only from cleaned
//! parts of the URL, never outside the folder, and never on another URL's file.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};
use url::Url;

use crate::problem::Problem;
use crate::{codes, files};

const MAX_SEGMENT_BYTES: usize = 120;
const HASH_HEX: usize = 8;
const RESERVED: [&str; 22] = [
    "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
    "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
];

fn clean(segment: &str) -> String {
    let mut cleaned: String = segment
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || "._=&-".contains(ch) {
                ch
            } else {
                '_'
            }
        })
        .take(MAX_SEGMENT_BYTES)
        .collect();
    if cleaned.chars().all(|ch| ch == '.') {
        cleaned = cleaned.replace('.', "_");
    }
    let (stem, rest) = cleaned.split_once('.').unwrap_or((&cleaned, ""));
    if RESERVED.contains(&stem.to_ascii_lowercase().as_str()) {
        let dot = if rest.is_empty() { "" } else { "." };
        cleaned = format!("{stem}_{dot}{rest}");
    }
    cleaned
}

/// `https://example.com/blog/post/` → `example.com/blog/post/index.md`; the query rides on the
/// last segment after `__`.
pub fn relative_for(url: &str, extension: &str) -> Option<PathBuf> {
    let parsed = Url::parse(url).ok()?;
    let host = match parsed.port() {
        Some(port) => format!("{}_{port}", parsed.host_str()?),
        None => parsed.host_str()?.to_owned(),
    };
    let mut segments: Vec<String> = parsed
        .path_segments()
        .map(|parts| {
            parts
                .map(|part| {
                    percent_encoding::percent_decode_str(part)
                        .decode_utf8_lossy()
                        .into_owned()
                })
                .collect()
        })
        .unwrap_or_default();
    if segments.last().is_none_or(String::is_empty) {
        segments.pop();
        segments.push("index".to_owned());
    }
    let query: Vec<String> = parsed
        .query_pairs()
        .map(|(key, value)| {
            if value.is_empty() {
                key.into_owned()
            } else {
                format!("{key}={value}")
            }
        })
        .collect();
    if !query.is_empty() {
        let last = segments.pop().unwrap_or_default();
        segments.push(format!("{last}__{}", query.join("&")));
    }
    let mut path = PathBuf::from(clean(&host));
    let count = segments.len();
    for (index, segment) in segments.iter().enumerate() {
        let mut cleaned = clean(segment);
        if cleaned.is_empty() {
            cleaned.push('_');
        }
        if index + 1 == count {
            cleaned = format!("{cleaned}.{extension}");
        }
        path.push(cleaned);
    }
    path.components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then_some(path)
}

/// The files of one run, so two URLs never share one. Paths are compared without case, since
/// macOS and Windows keep `Foo.md` and `foo.md` in one file.
#[derive(Debug, Default)]
pub struct Paths {
    taken: HashMap<String, String>,
}

fn key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

impl Paths {
    /// The file for `url`: the one an earlier run gave it if it holds this format, else its own
    /// path, with a hash of the URL added when another URL already holds that path, and whether
    /// it was.
    pub fn claim(
        &mut self,
        url: &str,
        extension: &str,
        earlier: Option<&str>,
    ) -> Option<(PathBuf, bool)> {
        let wanted = match earlier.map(PathBuf::from) {
            Some(path)
                if path.extension().is_some_and(|ext| ext == extension)
                    && path
                        .components()
                        .all(|part| matches!(part, Component::Normal(_))) =>
            {
                path
            }
            _ => relative_for(url, extension)?,
        };
        let renamed = self
            .taken
            .get(&key(&wanted))
            .is_some_and(|owner| owner != url);
        let path = if renamed {
            with_hash(&wanted, url)
        } else {
            wanted
        };
        self.taken.insert(key(&path), url.to_owned());
        Some((path, renamed))
    }

    /// An earlier run's file, so a new URL cannot take it.
    pub fn reserve(&mut self, url: &str, file: &str) {
        self.taken.insert(key(Path::new(file)), url.to_owned());
    }
}

fn with_hash(path: &Path, url: &str) -> PathBuf {
    let digest = Sha256::digest(url.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = match path.extension() {
        Some(extension) => format!(
            "{stem}-{}.{}",
            &hex[..HASH_HEX],
            extension.to_string_lossy()
        ),
        None => format!("{stem}-{}", &hex[..HASH_HEX]),
    };
    path.with_file_name(name)
}

/// The file's place under the folder, refused if it could leave it.
pub fn inside(dir: &Path, relative: &Path) -> Option<PathBuf> {
    relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        .then(|| dir.join(relative))
        .filter(|joined| joined.starts_with(dir))
}

/// The page's text in its file under the folder, written whole or not at all.
pub fn save(dir: &Path, relative: &Path, text: &str) -> Result<(), Problem> {
    let target = inside(dir, relative)
        .ok_or_else(|| Problem::local(codes::CLI_ERROR, "a page path left the output folder"))?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|error| files::io_problem(parent, &error))?;
    }
    files::write_atomic_fast(&target, text.as_bytes(), files::SHARED)
        .map_err(|error| files::io_problem(&target, &error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(url: &str) -> String {
        relative_for(url, "md")
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    #[test]
    fn urls_become_the_documented_files() {
        assert_eq!(path("https://example.com/"), "example.com/index.md");
        assert_eq!(path("https://example.com"), "example.com/index.md");
        assert_eq!(
            path("https://example.com/blog/post"),
            "example.com/blog/post.md"
        );
        assert_eq!(
            path("https://example.com/blog/post/"),
            "example.com/blog/post/index.md"
        );
        assert_eq!(
            path("https://example.com/s?q=a b&p=2"),
            "example.com/s__q=a_b&p=2.md"
        );
        assert_eq!(path("http://Example.COM:8080/a"), "example.com_8080/a.md");
        assert_eq!(
            relative_for("https://e.com/p", "json").unwrap(),
            PathBuf::from("e.com/p.json")
        );
    }

    #[test]
    fn hostile_parts_are_cleaned_and_never_climb_out() {
        assert_eq!(
            path("https://e.com/a/%2e%2e/%2e%2e/etc/passwd"),
            "e.com/etc/passwd.md"
        );
        assert_eq!(path("https://e.com/..%2f..%2fx"), "e.com/.._.._x.md");
        assert_eq!(
            path("https://e.com/a%00b/<script>"),
            "e.com/a_b/_script_.md"
        );
        assert_eq!(path("https://e.com/CON"), "e.com/CON_.md");
        assert_eq!(path("https://e.com/nul.txt"), "e.com/nul_.txt.md");
        assert_eq!(path("https://e.com//x"), "e.com/_/x.md");
        let long = path(&format!("https://e.com/{}", "a".repeat(500)));
        assert_eq!(long.len(), "e.com/".len() + 120 + ".md".len());
    }

    #[test]
    fn two_urls_on_one_path_get_apart_and_a_url_keeps_its_file() {
        let mut paths = Paths::default();

        let first = paths.claim("https://e.com/a?x=1", "md", None).unwrap();
        let again = paths.claim("https://e.com/a?x=1", "md", None).unwrap();
        let other = paths.claim("https://e.com/a?x=1#frag", "md", None).unwrap();
        let other_again = paths.claim("https://e.com/a?x=1#frag", "md", None).unwrap();
        paths.reserve("https://e.com/old", "e.com/b.md");
        let taken = paths.claim("https://E.com/b", "md", None).unwrap();
        let kept = paths
            .claim("https://e.com/c", "md", Some("e.com/c-earlier.md"))
            .unwrap();

        assert_eq!(first, again);
        assert!(!first.1);
        assert_ne!(first.0, other.0);
        assert!(other.0.to_string_lossy().starts_with("e.com/a__x=1-"));
        assert_eq!(other, other_again);
        assert!(other.1);
        assert_ne!(taken.0, PathBuf::from("e.com/b.md"));
        assert_eq!(kept, (PathBuf::from("e.com/c-earlier.md"), false));
    }

    #[test]
    fn an_earlier_file_of_another_format_is_left_alone() {
        let mut paths = Paths::default();
        paths.reserve("https://e.com/a", "e.com/a.md");

        let (json, _) = paths
            .claim("https://e.com/a", "json", Some("e.com/a.md"))
            .unwrap();
        let (markdown, _) = paths
            .claim("https://e.com/b", "md", Some("e.com/b.json"))
            .unwrap();

        assert_eq!(json, PathBuf::from("e.com/a.json"));
        assert_eq!(markdown, PathBuf::from("e.com/b.md"));
    }

    #[test]
    fn paths_differing_only_in_case_never_share_a_file() {
        let mut paths = Paths::default();

        let (upper, upper_renamed) = paths.claim("https://e.com/Foo", "md", None).unwrap();
        let (lower, lower_renamed) = paths.claim("https://e.com/foo", "md", None).unwrap();

        assert_eq!(upper, PathBuf::from("e.com/Foo.md"));
        assert_ne!(key(&upper), key(&lower));
        assert!(lower.to_string_lossy().starts_with("e.com/foo-"));
        assert_eq!((upper_renamed, lower_renamed), (false, true));
    }

    #[test]
    fn a_path_outside_the_folder_is_refused() {
        let dir = Path::new("/out");
        assert_eq!(
            inside(dir, Path::new("e.com/a.md")),
            Some(PathBuf::from("/out/e.com/a.md"))
        );
        assert_eq!(inside(dir, Path::new("../x.md")), None);
        assert_eq!(inside(dir, Path::new("/etc/x.md")), None);
    }
}
