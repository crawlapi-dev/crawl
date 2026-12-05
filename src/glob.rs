//! `--include` and `--exclude` patterns on a URL's path: `*` is any run inside one segment,
//! `**` any run across segments, `?` one character but `/`. Matched in linear passes, never by
//! backtracking.

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Char(char),
    One,
    Segment,
    Any,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    tokens: Vec<Token>,
}

impl Glob {
    pub fn new(pattern: &str) -> Glob {
        let mut tokens = Vec::new();
        let mut chars = pattern.chars().peekable();
        while let Some(ch) = chars.next() {
            tokens.push(match ch {
                '*' if chars.peek() == Some(&'*') => {
                    chars.next();
                    Token::Any
                }
                '*' => Token::Segment,
                '?' => Token::One,
                other => Token::Char(other),
            });
        }
        Glob { tokens }
    }

    /// `/docs/**` also matches `/docs` itself: a crawl keeps no trailing slash.
    pub fn matches(&self, text: &str) -> bool {
        let folder = match self.tokens.as_slice() {
            [rest @ .., Token::Char('/'), Token::Any] => Some(rest),
            _ => None,
        };
        if text.is_ascii() {
            let bytes = text.as_bytes();
            return run_ascii(&self.tokens, bytes)
                || folder.is_some_and(|rest| run_ascii(rest, bytes));
        }
        let chars: Vec<char> = text.chars().collect();
        run(&self.tokens, &chars) || folder.is_some_and(|rest| run(rest, &chars))
    }
}

fn run_ascii(tokens: &[Token], text: &[u8]) -> bool {
    let mut reachable = vec![false; text.len() + 1];
    let mut next = vec![false; text.len() + 1];
    reachable[0] = true;
    for token in tokens {
        next.fill(false);
        match token {
            Token::Char(want) if want.is_ascii() => {
                let want = *want as u8;
                for j in 0..text.len() {
                    next[j + 1] = reachable[j] && text[j] == want;
                }
            }
            Token::Char(_) => {}
            Token::One => {
                for j in 0..text.len() {
                    next[j + 1] = reachable[j] && text[j] != b'/';
                }
            }
            Token::Segment | Token::Any => {
                let crosses = *token == Token::Any;
                next[0] = reachable[0];
                for j in 0..text.len() {
                    let extends = next[j] && (crosses || text[j] != b'/');
                    next[j + 1] = reachable[j + 1] || extends;
                }
            }
        }
        std::mem::swap(&mut reachable, &mut next);
    }
    reachable[text.len()]
}

fn run(tokens: &[Token], text: &[char]) -> bool {
    // reachable[j]: the pattern so far can end having consumed text[..j]
    let mut reachable = vec![false; text.len() + 1];
    let mut next = vec![false; text.len() + 1];
    reachable[0] = true;
    for token in tokens {
        next.fill(false);
        match token {
            Token::Char(want) => {
                for j in 0..text.len() {
                    next[j + 1] = reachable[j] && text[j] == *want;
                }
            }
            Token::One => {
                for j in 0..text.len() {
                    next[j + 1] = reachable[j] && text[j] != '/';
                }
            }
            Token::Segment | Token::Any => {
                let crosses = *token == Token::Any;
                next[0] = reachable[0];
                for j in 0..text.len() {
                    let extends = next[j] && (crosses || text[j] != '/');
                    next[j + 1] = reachable[j + 1] || extends;
                }
            }
        }
        std::mem::swap(&mut reachable, &mut next);
    }
    reachable[text.len()]
}

/// A path is kept when it matches an include (or there are none) and no exclude.
pub fn kept(path: &str, include: &[Glob], exclude: &[Glob]) -> bool {
    (include.is_empty() || include.iter().any(|glob| glob.matches(path)))
        && !exclude.iter().any(|glob| glob.matches(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_star_stays_in_its_segment_and_two_cross_them() {
        assert!(Glob::new("/blog/*").matches("/blog/post"));
        assert!(!Glob::new("/blog/*").matches("/blog/2026/post"));
        assert!(Glob::new("/blog/**").matches("/blog/2026/post"));
        assert!(Glob::new("/blog/**").matches("/blog/"));
        assert!(Glob::new("/blog/**").matches("/blog"));
        assert!(!Glob::new("/blog/**").matches("/blogger"));
        assert!(Glob::new("**.pdf").matches("/files/a/b.pdf"));
        assert!(!Glob::new("*.pdf").matches("/files/b.pdf"));
        assert!(Glob::new("/docs/?").matches("/docs/a"));
        assert!(!Glob::new("/docs/?").matches("/docs/ab"));
        assert!(Glob::new("/a/**/z").matches("/a/b/c/z"));
        assert!(!Glob::new("/a").matches("/ab"));
    }

    #[test]
    fn a_hostile_pattern_on_a_long_path_answers_at_once() {
        let pattern = Glob::new(&"*a".repeat(200));
        let path = "a".repeat(5_000) + "b";
        let started = std::time::Instant::now();

        assert!(!pattern.matches(&path));
        assert!(started.elapsed().as_millis() < 1_000);
    }

    #[test]
    fn includes_narrow_and_excludes_win() {
        let include = [Glob::new("/blog/**")];
        let exclude = [Glob::new("/blog/tag/**")];

        assert!(kept("/blog/post", &include, &exclude));
        assert!(!kept("/blog/tag/rust", &include, &exclude));
        assert!(!kept("/about", &include, &exclude));
        assert!(kept("/about", &[], &exclude));
    }
}
