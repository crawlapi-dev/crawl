//! The two streams: stdout carries only the answer, stderr everything else. Page text is made
//! harmless on a terminal and left byte for byte in a pipe; a key never reaches either.

use std::io::{IsTerminal, Write};
use std::sync::RwLock;

use anstyle::{AnsiColor, Style};
use secrecy::{ExposeSecret, SecretString};

pub const OK: Style = AnsiColor::Green.on_default();
pub const BAD: Style = AnsiColor::Red.on_default();
pub const WARN: Style = AnsiColor::Yellow.on_default();
pub const DIM: Style = Style::new().dimmed();

const TOKEN_PREFIXES: [(&str, &str); 4] = [
    ("ck_", "ck_••••"),
    ("cor_", "cor_••••"),
    ("co_", "co_••••"),
    ("oas_", "oas_••••"),
];
const MIN_KEY_TAIL: usize = 20;
pub const REDACTED: &str = "ck_••••";

static SECRET: RwLock<Option<SecretString>> = RwLock::new(None);

fn redacted_label(secret: &str) -> &'static str {
    for (prefix, label) in TOKEN_PREFIXES {
        if secret.starts_with(prefix) {
            return label;
        }
    }
    REDACTED
}

/// The key in use, scrubbed from every line the tool prints even when it is not `ck_`-shaped.
pub fn remember_secret(key: &SecretString) {
    if let Ok(mut slot) = SECRET.write() {
        *slot = Some(key.clone());
    }
}

pub fn init_color(no_color_flag: bool, env: &dyn Fn(&str) -> Option<String>) {
    let set = |name: &str| env(name).is_some_and(|value| !value.is_empty());
    let choice = if no_color_flag || set("NO_COLOR") {
        anstream::ColorChoice::Never
    } else if env("FORCE_COLOR").is_some_and(|value| !value.is_empty() && value != "0") {
        anstream::ColorChoice::Always
    } else {
        anstream::ColorChoice::Auto
    };
    choice.write_global();
}

pub fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

pub fn stderr_is_tty() -> bool {
    std::io::stderr().is_terminal()
}

/// The text without the key in use, should anything echo it; the rest stays byte for byte.
pub fn without_secret(text: &str) -> std::borrow::Cow<'_, str> {
    if let Ok(slot) = SECRET.read()
        && let Some(secret) = slot.as_ref().map(ExposeSecret::expose_secret)
        && !secret.is_empty()
        && text.contains(secret)
    {
        return text.replace(secret, redacted_label(secret)).into();
    }
    text.into()
}

/// Like `without_secret`, also scrubbing a per-request secret (for concurrent multi-tenant servers).
pub fn without_extra_secret<'a>(text: &'a str, extra: Option<&str>) -> std::borrow::Cow<'a, str> {
    let base = without_secret(text);
    if let Some(secret) = extra
        && !secret.is_empty()
        && base.contains(secret)
    {
        return base.replace(secret, redacted_label(secret)).into();
    }
    base
}

fn redact_prefix(text: &str, prefix: &str, replacement: &str) -> String {
    if !text.contains(prefix) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(prefix) {
        out.push_str(&rest[..at]);
        let tail = &rest[at + prefix.len()..];
        let length = tail
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            .count();
        let boundary = out
            .chars()
            .next_back()
            .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'));
        if length >= MIN_KEY_TAIL && boundary {
            out.push_str(replacement);
            rest = &tail[length..];
        } else {
            out.push_str(prefix);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// For lines the tool writes itself: the key in use and anything shaped like a key or OAuth token removed.
pub fn redact(text: &str) -> String {
    redact_with_secret(text, None)
}

pub fn redact_with_secret(text: &str, extra: Option<&str>) -> String {
    let mut current = without_extra_secret(text, extra).into_owned();
    for (prefix, replacement) in TOKEN_PREFIXES {
        if current.contains(prefix) {
            current = redact_prefix(&current, prefix, replacement);
        }
    }
    current
}

/// What a terminal would act on, removed: C0 controls but newline and tab, escape sequences
/// (titles, OSC 52 clipboard writes, OSC 8 links), bidi controls and invisible characters. A C1
/// control goes alone, never what follows it: in real pages a lone one is mojibake (`â€\u{9d}`),
/// not the start of a sequence. The joiners stay, since Persian words and emoji need them. Page
/// text handed to a terminal or to a model passes it.
pub fn sanitize_control(text: &str) -> String {
    sanitize_control_cow(text).into_owned()
}

pub(crate) fn sanitize_control_cow(text: &str) -> std::borrow::Cow<'_, str> {
    if !needs_sanitize(text) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.next() {
                Some('[') => skip_csi(&mut chars),
                Some(']' | 'P' | 'X' | '^' | '_') => skip_string(&mut chars),
                _ => {}
            },
            '\n' | '\t' => out.push(ch),
            '\u{0}'..='\u{1f}' | '\u{7f}'..='\u{9f}' => {}
            '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
            | '\u{e0000}'..='\u{e007f}'
            | '\u{e0100}'..='\u{e01ef}' => {}
            _ => out.push(ch),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn needs_sanitize(text: &str) -> bool {
    let mut has_suspect_utf8 = false;
    for &byte in text.as_bytes() {
        if byte < 0x20 {
            if byte != b'\n' && byte != b'\t' {
                return true;
            }
        } else if byte == 0x7f {
            return true;
        } else if matches!(byte, 0xc2 | 0xcd | 0xd8 | 0xe1 | 0xe2 | 0xef | 0xf3) {
            has_suspect_utf8 = true;
        }
    }
    if !has_suspect_utf8 {
        return false;
    }
    text.chars().any(|ch| {
        matches!(
            ch,
            '\u{80}'..='\u{9f}'
                | '\u{00ad}'
                | '\u{034f}'
                | '\u{061c}'
                | '\u{180e}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
                | '\u{e0000}'..='\u{e007f}'
                | '\u{e0100}'..='\u{e01ef}'
        )
    })
}

/// A control sequence's parameter and intermediate bytes, then its final byte if one follows.
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars
        .next_if(|next| ('\u{20}'..='\u{3f}').contains(next))
        .is_some()
    {}
    chars.next_if(|next| ('\u{40}'..='\u{7e}').contains(next));
}

/// A command string up to its terminator: BEL, ST, or ESC \.
fn skip_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(next) = chars.next() {
        if next == '\u{7}' || next == '\u{9c}' {
            break;
        }
        if next == '\u{1b}' && chars.next_if_eq(&'\\').is_some() {
            break;
        }
    }
}

/// Writes the answer: sanitized on a terminal, raw in a pipe, never with the key in use. A
/// reader that closed the pipe (`crawl url | head`) ends the run quietly with exit 0.
pub fn answer(text: &str) {
    let text = &without_secret(text);
    let mut stdout = std::io::stdout().lock();
    let written = if stdout.is_terminal() {
        stdout.write_all(sanitize_control(text).as_bytes())
    } else {
        stdout.write_all(text.as_bytes())
    };
    finish(written.and_then(|()| stdout.flush()));
}

pub fn answer_line(text: &str) {
    let mut line = String::with_capacity(text.len() + 1);
    line.push_str(text);
    line.push('\n');
    answer(&line);
}

/// One JSON document: pretty for a person, one line for a program.
pub fn json(value: &serde_json::Value) {
    let text = if stdout_is_tty() {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .expect("a JSON value always serializes");
    answer_line(&text);
}

/// One line of JSON Lines, whatever stdout is, flushed at once.
pub fn json_line(value: &serde_json::Value) {
    answer_line(&serde_json::to_string(value).expect("a JSON value always serializes"));
}

fn finish(written: std::io::Result<()>) {
    if let Err(error) = written {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("crawl: cannot write the answer: {error}");
        std::process::exit(1);
    }
}

/// Text for stderr: redacted always, and made harmless when stderr is a terminal, since it
/// carries URLs and messages a page or a list of URLs chose. Controls go before the key's scrub,
/// so none can split a key past it.
pub fn for_stderr(text: &str, tty: bool) -> String {
    if tty {
        redact(&sanitize_control(text))
    } else {
        redact(text)
    }
}

/// A line for stderr, in a colour when stderr shows them.
pub fn note(style: Style, mark: &str, text: &str) {
    anstream::eprintln!(
        "{style}{mark}{style:#} {}",
        for_stderr(text, stderr_is_tty())
    );
}

/// A plain line for stderr.
pub fn say(text: &str) {
    eprintln!("{}", for_stderr(text, stderr_is_tty()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_or_a_long_piece_of_one_is_never_printed() {
        let key = format!("ck_{}", "A1b2_-".repeat(7) + "x");
        let text = format!(
            "bad key {key}, and ck_short stays, then ck_{}.",
            "z".repeat(20)
        );

        let shown = redact(&text);

        assert_eq!(shown, "bad key ck_••••, and ck_short stays, then ck_••••.");
        assert!(!shown.contains(&key));
        assert_eq!(
            redact("deck_aaaaaaaaaaaaaaaaaaaaaaaa"),
            "deck_aaaaaaaaaaaaaaaaaaaaaaaa"
        );
        let oauth = format!("co_{}", "A1b2_-".repeat(7) + "x");
        let refresh = format!("cor_{}", "B2c3_-".repeat(7) + "y");
        let client_secret = format!("oas_{}", "C3d4_-".repeat(7) + "z");
        let oauth_text = format!(
            "tok {oauth} ref {refresh} sec {client_secret} and co_short deco_{} oas_short doas_{}",
            "z".repeat(25),
            "w".repeat(25)
        );
        let oauth_shown = redact(&oauth_text);
        assert!(!oauth_shown.contains(&oauth), "{oauth_shown}");
        assert!(!oauth_shown.contains(&refresh), "{oauth_shown}");
        assert!(!oauth_shown.contains(&client_secret), "{oauth_shown}");
        assert!(
            oauth_shown.contains("tok co_•••• ref cor_•••• sec oas_•••• and co_short deco_"),
            "{oauth_shown}"
        );
        assert!(oauth_shown.contains("oas_short doas_"), "{oauth_shown}");
        assert_eq!(
            without_extra_secret(&format!("echo {oauth}"), Some(&oauth)),
            "echo co_••••"
        );
        assert_eq!(
            without_extra_secret(&format!("echo {client_secret}"), Some(&client_secret)),
            "echo oas_••••"
        );
    }

    #[test]
    fn a_page_cannot_drive_the_terminal() {
        let hostile = concat!(
            "title\u{1b}]0;pwned\u{7}",
            "clip\u{1b}]52;c;ZXZpbA==\u{1b}\\",
            "link\u{1b}]8;;https://evil\u{1b}\\here\u{1b}]8;;\u{1b}\\",
            "\u{1b}[31mred\u{1b}[0m",
            "\u{9b}\u{7}\u{8}bell",
            "a\u{202e}b\u{200b}c\u{feff}\u{2066}d\u{200e}",
            "e\u{061c}f\u{2060}g\u{2064}h\u{200f}",
            "\tkeep\nlines\r",
        );

        assert_eq!(
            sanitize_control(hostile),
            "titlecliplinkhereredbellabcdefgh\tkeep\nlines"
        );
    }

    #[test]
    fn a_lone_c1_character_goes_alone_and_the_text_after_it_stays() {
        for (page, shown) in [
            ("He said â€\u{9d}hello", "He said â€hello"),
            ("Ð\u{90}nna Karenina", "Ðnna Karenina"),
            ("Ð\u{9b}10 items", "Ð10 items"),
            ("\u{90}a\u{98}b\u{9e}c\u{9f}d\u{9c}e", "abcde"),
        ] {
            assert_eq!(sanitize_control(page), shown, "{page:?}");
        }
    }

    #[test]
    fn invisible_characters_and_unicode_tags_are_stripped() {
        let smuggled = "hi\u{00ad}\u{034f}\u{180e}\u{e0001}\u{e0041}\u{e007f}\u{e0100}there";
        assert_eq!(sanitize_control(smuggled), "hithere");
    }

    #[test]
    fn joiners_stay_so_words_and_emoji_keep_their_shape() {
        let text = "می‌خواهم — 👨‍👩‍👧‍👦";

        assert_eq!(sanitize_control(text), text);
    }

    #[test]
    fn a_hostile_url_reaches_a_terminal_stderr_harmless_and_a_pipe_as_it_was() {
        let url = "e.com/\u{1b}]0;PWNED\u{7}x\u{1b}]52;c;ZXZpbA==\u{7}y\u{202e}z";

        let shown = for_stderr(url, true);
        let piped = for_stderr(url, false);

        assert_eq!(shown, "e.com/xyz");
        assert!(!shown.contains('\u{1b}'));
        assert_eq!(piped, url);
    }

    #[test]
    fn ordinary_text_passes_unchanged() {
        let text = "# Título\n\n- naïve café — 東京 🚀\n\tcode\n";
        assert_eq!(sanitize_control(text), text);
    }
}
