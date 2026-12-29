//! The two output formats: text for people, JSON for programs.

use std::fmt::Write as _;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Value, json};
use url::Url;

use super::error::Error;
use super::redact::{MASK, Redactor};

static LINK: LazyLock<Regex> = LazyLock::new(|| {
    // A link goes on behind a hidden secret. Invariant: the pattern is a constant, and a test uses it.
    Regex::new(&format!(
        r#"(?i)(?:magnet:|[a-z][a-z0-9+.-]*://)(?:{MASK}|[^\s"'<>])*"#
    ))
    .expect("a constant pattern compiles")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
}

/// What a command returns. The command never prints by itself.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub data: Value,
    pub text: String,
    /// 0, or one of the outcomes that are not errors, such as `EXIT_PROBLEMS_FOUND`.
    pub exit: u8,
    /// For a command that changed only some of its items: the result is printed, then this error, which sets the exit.
    pub error: Option<Error>,
}

impl Outcome {
    pub fn new(data: Value, text: impl Into<String>) -> Self {
        Self {
            data,
            text: text.into(),
            exit: 0,
            error: None,
        }
    }

    /// For a command that has printed all its results with `Runtime::emit`.
    #[must_use]
    pub fn nothing() -> Self {
        Self::new(Value::Null, "")
    }

    #[must_use]
    pub fn is_nothing(&self) -> bool {
        self.data.is_null() && self.text.is_empty()
    }

    #[must_use]
    pub fn with_exit(mut self, exit: u8) -> Self {
        self.exit = exit;
        self
    }

    #[must_use]
    pub fn with_error(mut self, error: Error) -> Self {
        self.error = Some(error);
        self
    }

    #[must_use]
    pub fn render(&self, format: Format, pretty: bool, redactor: &Redactor) -> String {
        match format {
            Format::Json => {
                let data = redactor.value(&self.data);
                format!("{}\n", json_text(&data, pretty))
            }
            Format::Text => format!("{}\n", shown_text(&self.text, redactor).trim_end()),
        }
    }
}

/// The shape of every list. `total` counts the matches before the limit.
#[must_use]
pub fn list(items: Vec<Value>, total: usize) -> Value {
    let truncated = items.len() < total;
    json!({ "items": Value::Array(items), "total": total, "truncated": truncated })
}

#[must_use]
pub fn render_error(error: &Error, format: Format, redactor: &Redactor) -> String {
    let hint = error.hint.as_deref();
    match format {
        Format::Json => {
            let message = redactor.text(&error.message);
            let hint = hint.map(|hint| redactor.text(hint));
            // The kind is mediactl's own word, so only the texts go through the redactor.
            let kind = error.kind.as_str();
            let data = json!({ "error": { "kind": kind, "message": message, "hint": hint } });
            format!("{}\n", json_text(&data, false))
        }
        Format::Text => {
            let shown = |text: &str| redactor.text(&line(text));
            let hint = hint.map(|hint| format!("\n  {}", shown(hint)));
            format!(
                "mediactl: {}{}\n",
                shown(&error.message),
                hint.unwrap_or_default()
            )
        }
    }
}

/// JSON leaves DEL, C1, bidirectional and invisible characters as they are. A terminal would act on them, or hide them.
fn json_text(data: &Value, pretty: bool) -> String {
    let text = if pretty {
        format!("{data:#}")
    } else {
        data.to_string()
    };
    if !text.contains(is_unsafe) {
        return text;
    }
    text.chars()
        .fold(String::with_capacity(text.len()), |mut out, character| {
            if is_unsafe(character) && character != '\n' {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    // Writing to a String can't fail.
                    let _ = write!(out, "\\u{unit:04x}");
                }
            } else {
                out.push(character);
            }
            out
        })
}

/// What a terminal acts on, and what nobody can see: a text for an agent could hide in it. U+200C and U+200D stay,
/// although they are invisible too: Persian and some languages of India need them, and so do many emoji.
fn is_unsafe(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{ad}' | '\u{61c}' | '\u{200b}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}' | '\u{e0000}'..='\u{e007f}'
        )
}

/// Titles and log lines come from strangers. Control characters could rewrite the terminal.
#[must_use]
pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|&character| matches!(character, '\n' | '\t') || !is_unsafe(character))
        .collect()
}

/// Text for a terminal, without secrets. The invisible characters go first, because one of them can split a secret.
#[must_use]
pub fn shown_text(text: &str, redactor: &Redactor) -> String {
    redactor.text(&printable(text))
}

/// How long the words of an app in a message can be.
const MOST_CHARACTERS: usize = 300;

/// The words of an app for a message: one line, and not longer than a message should be. Secrets are hidden before the
/// cut, because half a secret is not recognized. One that mediactl did not read yet can still be in the text, so the cut
/// is between two words.
#[must_use]
pub fn app_words(text: &str, redactor: &Redactor) -> String {
    first_words(&one_line(&shown_text(text, redactor)))
}

/// Names that an app gave, as the choices in a message. They never go into a hint: that is mediactl's own sentence, and
/// an agent follows it. Each name is cut alone, so a long one can't push out the others.
#[must_use]
pub fn app_names<'n>(names: impl IntoIterator<Item = &'n str>, redactor: &Redactor) -> String {
    let names: Vec<String> = names
        .into_iter()
        .map(|name| app_words(name, redactor))
        .collect();
    names.join(", ")
}

/// Like `app_words`, for a text that already went through a redactor that knows the secrets of every service. No secret
/// is left that the cut could halve, so a long word keeps its start.
#[must_use]
pub fn redacted_words(text: &str) -> String {
    one_line(text).chars().take(MOST_CHARACTERS).collect()
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_words(text: &str) -> String {
    let Some((end, next)) = text.char_indices().nth(MOST_CHARACTERS) else {
        return text.to_owned();
    };
    let start = &text[..end];
    let whole = if next == ' ' {
        start
    } else {
        start.rfind(' ').map_or("", |space| &start[..space])
    };
    if whole.is_empty() {
        return format!("(a word of more than {MOST_CHARACTERS} characters)");
    }
    whole.trim_end().to_owned()
}

/// Cuts every link in the words of an app down to its host. The path and the query of a torrent link can hold a passkey,
/// and no pattern can tell which part it is. Secrets are hidden before that: a link ends at a space, and a secret can
/// go on behind it.
#[must_use]
pub fn without_links(text: &str, redactor: &Redactor) -> String {
    // An invisible character could hide the start of a link.
    cut_links(&shown_text(text, redactor))
}

/// `without_links` for a text that is clean and has no secret any more, such as a line of a log.
#[must_use]
pub fn cut_links(text: &str) -> String {
    LINK.replace_all(text, |link: &Captures<'_>| {
        let url = Url::parse(&link[0]).ok();
        match url.as_ref().and_then(|url| Some((url, url.host_str()?))) {
            Some((url, host)) => format!("{}://{host}/...", url.scheme()),
            None => "(link)".to_owned(),
        }
    })
    .into_owned()
}

/// One line for one item, whatever the remote text holds.
#[must_use]
pub fn line(text: &str) -> String {
    printable(&text.replace(['\r', '\n', '\t'], " "))
}

/// Plain columns, two spaces apart. No borders, no colour.
#[must_use]
pub fn columns(rows: &[Vec<String>]) -> String {
    let rows: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| line(cell)).collect())
        .collect();
    let width = |column: usize| {
        rows.iter()
            .filter_map(|row| row.get(column))
            .map(|cell| cell.chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<usize> = (0..rows.iter().map(Vec::len).max().unwrap_or(0))
        .map(width)
        .collect();
    let lines: Vec<String> = rows
        .iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .zip(&widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect();
            cells.join("  ").trim_end().to_owned()
        })
        .collect();
    lines.join("\n")
}

/// `1500000000` is `1.5GB`. Disks and apps count in powers of 1000.
#[must_use]
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "kB", "MB", "GB", "TB", "PB"];
    let mut unit = 0;
    let mut divisor: u64 = 1;
    while unit + 1 < UNITS.len() && bytes / divisor >= 1000 {
        divisor *= 1000;
        unit += 1;
    }
    let tenths = bytes / (divisor / 10).max(1);
    if unit == 0 {
        format!("{bytes}B")
    } else if tenths.is_multiple_of(10) {
        format!("{}{}", tenths / 10, UNITS[unit])
    } else {
        format!("{}.{}{}", tenths / 10, tenths % 10, UNITS[unit])
    }
}

/// `512` is `8m32s`. Only the two largest units are shown.
#[must_use]
pub fn human_seconds(seconds: u64) -> String {
    let units = [
        (seconds / 86_400, "d"),
        (seconds / 3600 % 24, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ];
    let first = units.iter().position(|(count, _)| *count > 0).unwrap_or(3);
    units[first..]
        .iter()
        .take(2)
        .filter(|(count, _)| *count > 0 || seconds == 0)
        .fold(String::new(), |out, (count, unit)| {
            format!("{out}{count}{unit}")
        })
}

/// `{"free_bytes": 1500}` is `free=1.5kB`. Other facts are `key=value`.
#[must_use]
pub fn fact(key: &str, value: &Value) -> String {
    let text = match value {
        Value::String(text) => line(text),
        other => other.to_string(),
    };
    match (
        value.as_u64(),
        key.strip_suffix("_bytes"),
        key.strip_suffix("_bytes_per_second"),
    ) {
        (Some(bytes), Some(name), _) => format!("{name}={}", human_bytes(bytes)),
        (Some(bytes), _, Some(name)) => format!("{name}={}/s", human_bytes(bytes)),
        _ => format!("{key}={text}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether it has spaces or not, and wherever the cut falls.
    #[test]
    fn a_cut_never_shows_a_part_of_a_secret() {
        for secret in ["s3cret-0123456789", "s3cret  word with\tspaces"] {
            let redactor = Redactor::new();
            redactor.add(secret);
            for before in 250..310 {
                let start = "z ".repeat(before / 2) + if before % 2 == 1 { " " } else { "" };
                let shown = app_words(&format!("{start}{secret} more"), &redactor);
                assert!(
                    shown.starts_with("z z") && !shown.contains("s3c"),
                    "{shown}"
                );
                assert!(!shown.contains("wor") && !shown.contains("spa"), "{shown}");
            }
        }
    }

    /// Nothing recognizes a secret that was not read yet, and then a cut between two words keeps it whole.
    #[test]
    fn a_long_text_is_cut_between_two_words() {
        let app_words = |text: &str| app_words(text, &Redactor::new());
        for before in 285..300 {
            let shown = app_words(&format!(
                "{} s3cret-0123456789 more",
                "x".repeat(before - 1)
            ));
            assert!(!shown.contains("s3c"), "{shown}");
        }
        let words = "word ".repeat(100);
        assert_eq!(app_words(&words), "word ".repeat(60).trim_end());
        assert!(app_words(&"s3cret".repeat(100)).starts_with('('));
    }

    #[test]
    fn a_link_with_a_secret_is_cut_to_its_host() {
        let redactor = Redactor::new();
        redactor.add("my secret words");
        for (text, expected) in [
            (
                "a http://h/x/my secret words/passkey1 b",
                "a http://h/... b",
            ),
            (
                "a http://ann:my secret words@h/passkey1 b",
                "a http://h/... b",
            ),
            ("a http://ann:pw@h/passkey1 b", "a http://h/... b"),
            ("a http://my secret words/passkey1 b", "a (link) b"),
            ("a magnet:?x=my secret words&y=passkey1 b", "a (link) b"),
        ] {
            assert_eq!(without_links(text, &redactor), expected, "{text}");
        }
    }

    #[test]
    fn text_has_no_control_or_direction_characters() {
        assert_eq!(
            printable("Movie\u{1b}[2J\u{7}\u{202e} (2026)\n\tok\r\u{9b}"),
            "Movie[2J (2026)\n\tok"
        );
        assert_eq!(line("a\nup  fake"), "a up  fake");
    }

    #[test]
    fn text_has_nothing_that_nobody_can_see() {
        let hidden = "a\u{ad}\u{200b}\u{2060}\u{2064}\u{feff}\u{e0000}\u{e0041}\u{e007f}b";
        assert_eq!(printable(hidden), "ab");
        for needed in [
            "\u{645}\u{6cc}\u{200c}\u{62e}\u{648}\u{627}\u{647}\u{645}",
            "\u{1f468}\u{200d}\u{1f4bb}",
        ] {
            assert_eq!(printable(needed), needed);
        }
    }

    #[test]
    fn json_escapes_what_a_terminal_would_act_on() {
        let data = json!({"title": "a\u{9b}2J\u{202e}\u{1b}\u{200b}\u{e0041}"});
        for pretty in [false, true] {
            let text = json_text(&data, pretty);
            assert!(!text.replace('\n', "").contains(is_unsafe), "{text:?}");
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), data);
        }
    }

    #[test]
    fn columns_are_aligned_and_never_break_a_line() {
        let rows = [
            vec!["a".into(), "one\ntwo".into()],
            vec!["bbb".into(), "x".into()],
        ];
        assert_eq!(columns(&rows), "a    one two\nbbb  x");
    }

    #[test]
    fn sizes_are_short() {
        for (bytes, expected) in [
            (0, "0B"),
            (999, "999B"),
            (1500, "1.5kB"),
            (2_500_000_000_000, "2.5TB"),
            (3_000_000, "3MB"),
        ] {
            assert_eq!(human_bytes(bytes), expected);
        }
        assert_eq!(fact("free_bytes", &json!(1500)), "free=1.5kB");
        assert_eq!(fact("down_bytes_per_second", &json!(2000)), "down=2kB/s");
        assert_eq!(fact("queued", &json!(3)), "queued=3");
    }

    #[test]
    fn a_link_keeps_only_its_host() {
        for (text, expected) in [
            (
                "Get [http://t.example:80/dl/pass123?key=a] failed",
                "Get [http://t.example/... failed",
            ),
            ("HTTPS://user:pw@t.example/x", "https://t.example/..."),
            ("udp://t.example:6969/abc/announce", "udp://t.example/..."),
            ("magnet:?xt=urn:btih:abc&tr=x", "(link)"),
            ("http\u{200e}://t.example/pass123", "http://t.example/..."),
            ("http://[bad/pass123", "(link)"),
            ("1.0 GB is larger: 1x2", "1.0 GB is larger: 1x2"),
        ] {
            assert_eq!(without_links(text, &Redactor::new()), expected);
        }
    }

    #[test]
    fn durations_are_short() {
        for (seconds, expected) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (512, "8m32s"),
            (3601, "1h"),
            (93_784, "1d2h"),
        ] {
            assert_eq!(human_seconds(seconds), expected);
        }
    }

    #[test]
    fn a_secret_equal_to_an_error_kind_leaves_the_kind() {
        let redactor = Redactor::new();
        redactor.add("unreachable");
        let text = render_error(
            &Error::new(crate::core::error::ErrorKind::Unreachable, "x unreachable"),
            Format::Json,
            &redactor,
        );
        assert_eq!(
            text,
            "{\"error\":{\"hint\":null,\"kind\":\"unreachable\",\"message\":\"x <redacted>\"}}\n"
        );
    }
}
