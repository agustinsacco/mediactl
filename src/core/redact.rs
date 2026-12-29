//! Removes secrets from everything that mediactl prints.
//!
//! It works on string values before serialization, never on serialized JSON, so it can't break the structure.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use base64::Engine as _;
use base64::engine::general_purpose::{GeneralPurpose, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use regex::{Captures, Regex, RegexBuilder};
use serde_json::Value;

use super::output::{line, printable};

pub const MASK: &str = "<redacted>";

/// A shorter secret would hide ordinary words, so it is only hidden by field name and as a whole value.
pub const STRONG_SECRET_CHARS: usize = 6;

/// Words that mediactl itself prints. The app types, service names and error kinds are added at run time.
const OWN_WORDS: &[&str] = &[
    "mediactl",
    "api_key",
    "token",
    "username",
    "password",
    "admin_password",
];

/// The invariant behind each `expect` in this file: the pattern is a constant, and a test uses it.
const CONSTANT_PATTERN: &str = "a constant pattern compiles";

/// Field names that hold a secret, whatever app they come from.
static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(.*api[-_ ]?keys?|.*passw(or)?d.*|pass|.*pass[-_]?(key|phrase)s?|.*(token|secret)s?([-_ ]?(key|value)s?)?|.*cookie.*|authorization|.*credentials?|.*session[-_]?ids?|.*(access|auth|private|rss)[-_]?keys?|torrent[-_]?pass)$",
    )
    .expect(CONSTANT_PATTERN)
});

const PARAMETER: &str = r"(?:[\w.-]*(?:api[-_]?key|passw(?:or)?d|pass[-_]?key|token|secret(?:[-_]?key)?|access[-_]?key|auth[-_]?key|rss[-_]?key|torrent[-_]?pass|session[-_]?id)|\bpass)";

/// `name=value` in a URL or a command line. Any length counts.
static PARAMETER_EQUALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r#"(?i)({PARAMETER}(?:=|%3D))([^\s&"'<>{{}}]+)"#)).expect(CONSTANT_PATTERN)
});

/// `name: value` and `name = "value"` in a log line. Short values are ordinary words.
static PARAMETER_ASSIGNED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)({PARAMETER}["']?\s*[:=]\s*["']?)([^\s&"'<>{{}},]{{8,}})"#
    ))
    .expect(CONSTANT_PATTERN)
});

static AUTHORIZATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(authorization["']?\s*[:=]\s*["']?(?:(?:basic|bearer|digest)\s+)?)([^\s"'<>]{4,})"#,
    )
    .expect(CONSTANT_PATTERN)
});

static COOKIE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(cookie\s*:\s*)([^\r\n<]+)").expect(CONSTANT_PATTERN));

static URL_LOGIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(://)([^/\s@"'<>]+)@"#).expect(CONSTANT_PATTERN));

/// The path of an announce link: many private trackers put the passkey of the user before or behind `announce`. The link
/// can stand alone, or percent-encoded in a magnet link. The host stays, and so does a path that is only `/announce`.
static ANNOUNCE_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)((?:://|%3A%2F%2F)(?:{MASK}|%3A|[^\s/%"'<>?&])+(?:/|%2F))(?:{MASK}|[^\s"'<>?&])+?((?:/|%2F)(?:announce|scrape)\b)"#
    ))
    .expect(CONSTANT_PATTERN)
});
static ANNOUNCE_BEHIND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r#"(?i)((?:://|%3A%2F%2F)(?:{MASK}|[^\s"'<>?&])+(?:/|%2F)(?:announce|scrape)(?:\.php)?)(?:(/|%2F|%3F)(?:{MASK}|[^\s"'<>&])+|(\?)(?:{MASK}|[^\s"'<>])+)"#
    ))
    .expect(CONSTANT_PATTERN)
});

#[must_use]
pub fn is_secret_name(name: &str) -> bool {
    SECRET_NAME.is_match(name)
}

/// A clone knows the same secrets, also the ones that are added later.
#[derive(Clone, Default)]
pub struct Redactor {
    state: Arc<RwLock<State>>,
}

#[derive(Default)]
struct State {
    long: BTreeSet<String>,
    short: BTreeSet<String>,
    own_words: BTreeSet<String>,
    own_paths: BTreeSet<String>,
    long_pattern: Option<Pattern>,
    /// Matches a whole text only.
    short_pattern: Option<Pattern>,
    own_pattern: Option<Pattern>,
}

enum Pattern {
    Words(Regex),
    /// The words did not compile. Hiding everything is the only safe answer.
    Everything,
}

impl Redactor {
    #[must_use]
    pub fn new() -> Self {
        let redactor = Self::default();
        redactor.keep_words(OWN_WORDS);
        redactor
    }

    /// Hides `secret` from now on, in each form in which it can appear.
    pub fn add(&self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        // By the length of each form: control characters are not shown, so a long secret can have a short form.
        let is_strong =
            |form: &String| secret.chars().count().min(form.chars().count()) >= STRONG_SECRET_CHARS;
        let (long, short): (Vec<_>, Vec<_>) = forms(secret).into_iter().partition(is_strong);
        state.short.extend(short);
        state.short_pattern = pattern(&state.short, any_encoding, "^(?:", ")$");
        state.long.extend(long);
        state.long_pattern = pattern(&state.long, any_encoding, "", "");
    }

    /// Words of mediactl's own that stay readable, even when a secret is equal to one of them.
    pub fn keep_words<'w>(
        &self,
        words: impl IntoIterator<Item = &'w (impl AsRef<str> + ?Sized + 'w)>,
    ) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state
            .own_words
            .extend(words.into_iter().map(|word| word.as_ref().to_owned()));
        state.own_pattern = pattern(&state.own_words, regex::escape, "", "");
    }

    /// A path that mediactl's own messages name. After a word such as `api_key:` it says where the secret is, and is not
    /// the secret itself.
    pub fn keep_path(&self, path: &Path) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.own_paths.insert(path.display().to_string());
    }

    /// Whether `text`, a JSON document, holds a registered secret. `config export` aborts on it.
    ///
    /// Long secrets are found anywhere. As a whole string value, a short secret counts too, and so does one that is
    /// equal to a word of mediactl's own.
    #[must_use]
    pub fn finds_secret(&self, text: &str) -> bool {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        let document = serde_json::from_str(text).unwrap_or_else(|_| Value::from(text));
        state.hide_long(text) != text || state.has_secret_value(&document)
    }

    #[must_use]
    pub fn text(&self, text: &str) -> String {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        state.hide_parameters(&state.hide_short(&state.hide_long(text)))
    }

    /// Hides secrets in the string values. Keys stay as they are.
    #[must_use]
    pub fn value(&self, value: &Value) -> Value {
        self.redact(value, false)
    }

    /// For an answer that an app gave: there, a key can be a secret too.
    #[must_use]
    pub fn remote_value(&self, value: &Value) -> Value {
        match value {
            Value::Object(fields) => {
                let renamed = fields
                    .iter()
                    .map(|(key, item)| {
                        let shown = if is_secret_name(key) {
                            key.clone()
                        } else {
                            self.text(key)
                        };
                        (shown, self.remote_value(item))
                    })
                    .collect();
                self.value(&Value::Object(renamed))
            }
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.remote_value(item)).collect())
            }
            other => self.value(other),
        }
    }

    fn redact(&self, value: &Value, below_secret_name: bool) -> Value {
        match value {
            Value::String(text) if below_secret_name && !text.is_empty() => MASK.into(),
            Value::Number(_) if below_secret_name => MASK.into(),
            Value::String(text) => self.text(text).into(),
            Value::Array(items) => items
                .iter()
                .map(|item| self.redact(item, below_secret_name))
                .collect(),
            Value::Object(fields) => {
                // Radarr and Sonarr describe settings as {"name": "apiKey", "value": "..."}.
                let names_secret = ["name", "id", "key"].iter().any(|key| {
                    fields
                        .get(*key)
                        .and_then(Value::as_str)
                        .is_some_and(is_secret_name)
                });
                fields
                    .iter()
                    .map(|(key, item)| {
                        let secret = below_secret_name
                            || is_secret_name(key)
                            || (names_secret && key == "value");
                        (key.clone(), self.redact(item, secret))
                    })
                    .collect()
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        }
    }
}

impl State {
    fn hide_long(&self, text: &str) -> String {
        let pattern = match &self.long_pattern {
            None => return text.to_owned(),
            Some(Pattern::Everything) => return MASK.to_owned(),
            Some(Pattern::Words(pattern)) => pattern,
        };
        if !pattern.is_match(text) {
            return text.to_owned();
        }
        let own = self.own_word_spans(text);
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut position = 0;
        while let Some(found) = pattern.find_at(text, position) {
            if own
                .iter()
                .any(|span| span.0 <= found.start() && found.end() <= span.1)
            {
                // Another secret may start inside this word, so continue one character later.
                position = next_boundary(text, found.start());
                continue;
            }
            out.push_str(&text[copied..found.start()]);
            out.push_str(MASK);
            copied = found.end();
            position = found.end();
        }
        out.push_str(&text[copied..]);
        out
    }

    fn own_word_spans(&self, text: &str) -> Vec<(usize, usize)> {
        let Some(Pattern::Words(pattern)) = &self.own_pattern else {
            return Vec::new();
        };
        let word = |character: char| character.is_alphanumeric() || matches!(character, '-' | '_');
        pattern
            .find_iter(text)
            .filter(|found| {
                !text[..found.start()].ends_with(word) && !text[found.end()..].starts_with(word)
            })
            .map(|found| (found.start(), found.end()))
            .collect()
    }

    fn hide_short(&self, text: &str) -> String {
        if self.short.is_empty() {
            return text.to_owned();
        }
        let hidden = |value: &str| {
            is_match(self.short_pattern.as_ref(), value) && !self.own_words.contains(value)
        };
        if hidden(text) {
            return MASK.to_owned();
        }
        // The facts of a text result: `key=value`.
        text.split_inclusive(char::is_whitespace)
            .map(|part| {
                let word = part.trim_end();
                match word.split_once('=') {
                    Some((key, value)) if hidden(value) => {
                        format!("{key}={MASK}{}", &part[word.len()..])
                    }
                    _ => part.to_owned(),
                }
            })
            .collect()
    }

    fn has_secret_value(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => {
                is_match(self.short_pattern.as_ref(), text)
                    || match &self.long_pattern {
                        None => false,
                        Some(Pattern::Everything) => true,
                        Some(Pattern::Words(pattern)) => pattern
                            .find(text)
                            .is_some_and(|found| found.len() == text.len()),
                    }
            }
            Value::Array(items) => items.iter().any(|item| self.has_secret_value(item)),
            Value::Object(fields) => fields.values().any(|item| self.has_secret_value(item)),
            _ => false,
        }
    }

    fn hide_parameters(&self, text: &str) -> String {
        let hide = |captures: &Captures<'_>| {
            let value = &captures[2];
            // A reference says where a secret is. It is not the secret.
            if value.starts_with("env:")
                || value.starts_with("file:")
                || self.own_paths.contains(value)
            {
                captures[0].to_owned()
            } else {
                format!("{}{MASK}", &captures[1])
            }
        };
        let text = URL_LOGIN.replace_all(text, format!("${{1}}{MASK}@"));
        let text = PARAMETER_EQUALS.replace_all(&text, hide);
        let text = PARAMETER_ASSIGNED.replace_all(&text, hide);
        let text = AUTHORIZATION.replace_all(&text, hide);
        let text = ANNOUNCE_BEHIND.replace_all(&text, format!("${{1}}${{2}}${{3}}{MASK}"));
        let text = ANNOUNCE_BEFORE.replace_all(&text, format!("${{1}}{MASK}${{2}}"));
        COOKIE.replace_all(&text, hide).into_owned()
    }
}

fn next_boundary(text: &str, position: usize) -> usize {
    position + text[position..].chars().next().map_or(1, char::len_utf8)
}

fn is_match(pattern: Option<&Pattern>, text: &str) -> bool {
    match pattern {
        None => false,
        Some(Pattern::Everything) => true,
        Some(Pattern::Words(pattern)) => pattern.is_match(text),
    }
}

/// Any of the words. Longest first, so a secret that starts with another one is hidden completely.
fn pattern(
    words: &BTreeSet<String>,
    write: fn(&str) -> String,
    before: &str,
    after: &str,
) -> Option<Pattern> {
    if words.is_empty() {
        return None;
    }
    let mut sorted: Vec<&String> = words.iter().collect();
    sorted.sort_by_key(|word| std::cmp::Reverse(word.len()));
    let written: Vec<String> = sorted.iter().map(|word| write(word)).collect();
    let pattern = RegexBuilder::new(&format!("{before}{}{after}", written.join("|")))
        .size_limit(256 << 20)
        .build()
        .map_or(Pattern::Everything, Pattern::Words);
    Some(pattern)
}

/// Matches the text with each character either as it is or percent-encoded. Every encoder keeps other characters.
fn any_encoding(text: &str) -> String {
    let digit = |value: u8| {
        let digit = char::from_digit(value.into(), 16).unwrap_or_default();
        if digit.is_ascii_digit() {
            digit.to_string()
        } else {
            format!("[{digit}{}]", digit.to_ascii_uppercase())
        }
    };
    text.chars().fold(String::new(), |mut out, character| {
        let raw = character.to_string();
        let encoded = raw.bytes().fold(String::new(), |encoded, byte| {
            encoded + "%" + &digit(byte >> 4) + &digit(byte & 15)
        });
        let plus = if character == ' ' { r"|\+" } else { "" };
        // Writing to a String can't fail.
        let _ = write!(out, "(?:{}|{encoded}{plus})", regex::escape(&raw));
        out
    })
}

/// Every way in which an app, a URL or a log can write the same secret. `any_encoding` adds the percent-encoded ones.
fn forms(secret: &str) -> BTreeSet<String> {
    let mut forms = BTreeSet::from([secret.to_owned()]);
    // As text output shows it.
    forms.extend(
        [printable(secret), line(secret)]
            .into_iter()
            .filter(|shown| !shown.is_empty()),
    );
    for engine in [&URL_SAFE_NO_PAD, &STANDARD_NO_PAD] {
        forms.insert(engine.encode(secret));
        // A part of a short secret would be a few letters, which any text can have.
        if secret.chars().count() >= STRONG_SECRET_CHARS {
            forms.extend(inside_base64(secret, engine));
        }
    }
    forms.extend(json_forms(secret));
    forms.insert(
        secret
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;"),
    );
    forms
}

/// The secret inside a longer Base64 text, such as `user:password`. Base64 writes 3 bytes as 4 characters, so there are
/// three ways, by the number of bytes before it. The characters at the two edges also hold bits of the other text, so
/// they are left out: at least 7 characters stay.
fn inside_base64(secret: &str, engine: &GeneralPurpose) -> [String; 3] {
    [0, 1, 2].map(|before| {
        let bytes = [&[0; 2][..before], secret.as_bytes()].concat();
        let written = engine.encode(&bytes);
        written[(before * 8).div_ceil(6)..bytes.len() * 8 / 6].to_owned()
    })
}

fn json_forms(secret: &str) -> Vec<String> {
    let quoted = Value::from(secret).to_string();
    let inner = &quoted[1..quoted.len() - 1];
    let escape = |also: &str, upper: bool| {
        inner.chars().fold(String::new(), |mut out, character| {
            if character.is_ascii() && !also.contains(character) {
                out.push(character);
            } else {
                for unit in character.encode_utf16(&mut [0; 2]) {
                    // Writing to a String can't fail.
                    let _ = if upper {
                        write!(out, "\\u{unit:04X}")
                    } else {
                        write!(out, "\\u{unit:04x}")
                    };
                }
            }
            out
        })
    };
    vec![
        inner.to_owned(),
        inner.replace('/', "\\/"),
        escape("", false),
        escape("", true),
        // System.Text.Json, which Radarr and Sonarr use.
        escape("+<>&'`", true).replace("\\\"", "\\u0022"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn with(secrets: &[&str]) -> Redactor {
        let redactor = Redactor::new();
        for secret in secrets {
            redactor.add(secret);
        }
        redactor
    }

    #[test]
    fn a_short_visible_form_is_hidden_only_as_a_whole_value() {
        let redactor = with(&["x\u{1}\u{1}\u{1}\u{1}\u{1}"]);
        assert_eq!(redactor.text("six boxes"), "six boxes");
        assert_eq!(redactor.value(&json!(["x", "box"])), json!([MASK, "box"]));
    }

    #[test]
    fn hides_known_values_secret_fields_and_named_pairs() {
        let redactor = with(&["s3cret+value/1"]);
        assert_eq!(
            redactor.text("a s3cret+value/1 b s3cret%2Bvalue%2F1 c s3cret%2bvalue%2f1"),
            "a <redacted> b <redacted> c <redacted>"
        );
        let data = json!({
            "apiKey": "x",
            "nested": [{"name": "password", "value": "y"}, {"name": "host", "value": "z"}],
            "items": [{"id": "cookieheader", "value": "z"}, {"key": "passkey", "value": 123_456}],
            "harmless": "has s3cret+value/1",
            "enabled": true,
            "token": "",
            "secret": {"inner": ["deep", 7, null]}
        });
        assert_eq!(
            redactor.value(&data),
            json!({
                "apiKey": MASK,
                "nested": [{"name": "password", "value": MASK}, {"name": "host", "value": "z"}],
                "items": [{"id": "cookieheader", "value": MASK}, {"key": "passkey", "value": MASK}],
                "harmless": "has <redacted>",
                "enabled": true,
                "token": "",
                "secret": {"inner": [MASK, MASK, null]}
            })
        );
    }

    #[test]
    fn hides_secret_parameters_that_it_does_not_know() {
        let redactor = with(&[]);
        for (text, expected) in [
            (
                "GET /api?apikey=ab12&t=caps",
                "GET /api?apikey=<redacted>&t=caps",
            ),
            (
                "url=http%3A%2F%2Fh%3Fpasskey%3Dabcdef",
                "url=http%3A%2F%2Fh%3Fpasskey%3D<redacted>",
            ),
            (
                "X-Plex-Token: abcdefgh1234 end",
                "X-Plex-Token: <redacted> end",
            ),
            (r#"{"apiKey": "0123456789"}"#, r#"{"apiKey": "<redacted>"}"#),
            (
                "Authorization: Basic dXNlcjpwYXNz",
                "Authorization: Basic <redacted>",
            ),
            ("Set-Cookie: Jackett=abc; path=/", "Set-Cookie: <redacted>"),
            (
                "http://user:pw@example.com/x",
                "http://<redacted>@example.com/x",
            ),
        ] {
            assert_eq!(redactor.text(text), expected);
        }
        for harmless in [
            "--secret-ref radarr.api_key=env:RADARR_API_KEY",
            "api_key = { env = \"RADARR_API_KEY\" }",
            "Run: mediactl secret set radarr.api_key",
            "token: none",
        ] {
            assert_eq!(redactor.text(harmless), harmless);
        }
    }

    #[test]
    fn a_secret_equal_to_an_own_word_does_not_break_the_result() {
        let redactor = with(&["transmission", "radarr-4"]);
        redactor.keep_words(&["transmission", "radarr-4k"]);
        let data = json!({
            "service": "transmission",
            "url": "http://transmission:9091/transmission/rpc",
            "other": "radarr-4k",
            "password": "transmission",
            "basic": "xtransmissionx"
        });
        assert_eq!(
            redactor.value(&data),
            json!({
                "service": "transmission",
                "url": "http://transmission:9091/transmission/rpc",
                "other": "radarr-4k",
                "password": MASK,
                "basic": "x<redacted>x"
            })
        );
    }

    #[test]
    fn a_short_secret_is_hidden_as_a_whole_value_only() {
        let redactor = with(&["dog"]);
        assert_eq!(
            redactor.value(&json!({"note": "dog", "title": "Hot dog", "pass": "dog"})),
            json!({"note": MASK, "title": "Hot dog", "pass": MASK})
        );
        assert_eq!(
            redactor.text("x  name=dog  n=1\n"),
            "x  name=<redacted>  n=1\n"
        );
    }

    #[test]
    fn a_secret_in_a_key_of_an_app_answer_is_hidden() {
        let redactor = with(&["abcdef123"]);
        assert_eq!(
            redactor.remote_value(&json!({"abcdef123": {"password": "x"}, "ok": 1})),
            json!({MASK: {"password": MASK}, "ok": 1})
        );
    }

    #[test]
    fn a_secret_inside_a_longer_base64_text_is_hidden() {
        let secret = "k3y+with/\u{e4}?>-0123456789";
        let redactor = with(&[secret]);
        for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
            for before in ["", "x", "xx", "admin:", "someone:", "me:"] {
                for after in ["", ".", "..", " and more"] {
                    let text = engine.encode(format!("{before}{secret}{after}"));
                    let shown = redactor.text(&text);
                    let left = shown.replace(MASK, "").len();
                    // Two characters at each edge hold bits of both.
                    let others = (before.len() + after.len()) * 4 / 3 + 4;
                    assert!(shown.contains(MASK) && left <= others, "{text}: {shown}");
                }
            }
        }
    }

    #[test]
    fn a_part_of_a_base64_text_never_hides_harmless_text() {
        // Shorter than 6 characters: only as a whole value, as always.
        let redactor = with(&["dog"]);
        for harmless in ["ZG9n and more", "xZG9nx", "RvZ", "Rv"] {
            assert_eq!(redactor.text(harmless), harmless);
        }
        for secret in ["123456", "secret", "\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}\u{e4}"] {
            for engine in [&STANDARD_NO_PAD, &URL_SAFE_NO_PAD] {
                let parts = inside_base64(secret, engine);
                assert!(parts.iter().all(|part| part.len() >= 7), "{parts:?}");
            }
        }
    }

    #[test]
    fn the_passkey_in_an_announce_link_is_hidden() {
        let redactor = with(&[]);
        for (text, expected) in [
            (
                "Tracker https://t.example:443/abc123/announce failed",
                "Tracker https://t.example:443/<redacted>/announce failed",
            ),
            (
                "http://t.example/x/abc123/announce.php?a=1&b=2 end",
                "http://t.example/<redacted>/announce.php?<redacted> end",
            ),
            (
                "udp://t.example:6969/announce/abc123",
                "udp://t.example:6969/announce/<redacted>",
            ),
            (
                "magnet:?xt=urn:btih:aa&tr=http%3A%2F%2Ft.example%3A80%2Fabc123%2Fannounce&tr=http://o.example/abc123/announce",
                "magnet:?xt=urn:btih:aa&tr=http%3A%2F%2Ft.example%3A80%2F<redacted>%2Fannounce&tr=http://o.example/<redacted>/announce",
            ),
        ] {
            assert_eq!(redactor.text(text), expected);
            assert_eq!(redactor.text(expected), expected);
        }
        // A secret that is known, or that has a name, was hidden before.
        assert_eq!(
            with(&["key-0123456789"])
                .text("http://t.example/key-0123456789/announce?passkey=ab&x=1"),
            "http://t.example/<redacted>/announce?<redacted>"
        );
        for harmless in [
            "udp://t.example:1337/announce",
            "http://jackett:9117/api/v2.0/indexers/one/results 400",
            "https://news.example/announcements/12",
            "They announce it at http://t.example/a/b",
        ] {
            assert_eq!(redactor.text(harmless), harmless);
        }
    }

    #[test]
    fn a_longer_secret_wins_over_its_beginning() {
        assert_eq!(with(&["abcdef", "abcdefghij"]).text("abcdefghij"), MASK);
    }

    fn shape(value: &Value) -> Value {
        match value {
            Value::Array(items) => items.iter().map(shape).collect(),
            Value::Object(fields) => fields
                .iter()
                .map(|(key, item)| (key.clone(), shape(item)))
                .collect(),
            _ => Value::Null,
        }
    }

    #[test]
    fn common_secret_field_names_are_known() {
        for name in [
            "secretKey",
            "secret_key",
            "apiKeys",
            "api-keys",
            "tokens",
            "authTokens",
            "accessKey",
            "access_keys",
            "credentials",
            "credential",
            "secrets",
            "passwords",
            "passkeys",
            "sessionIds",
            "tokenValue",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "name",
            "key",
            "keys",
            "secretary",
            "tokenizer",
            "monkey",
            "local_keys",
            "hint",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn a_partly_encoded_secret_is_hidden() {
        let redactor = with(&["a+b/c@d1", "p\u{e4}ss w%rd"]);
        for text in [
            "a+b%2Fc@d1",
            "a%2bb/c%40d1",
            "%61+b%2fc@d%31",
            "p%C3%a4ss+w%25rd",
            "p\u{e4}ss%20w%rd",
            "p\u{e4}ss w%25rd",
        ] {
            assert_eq!(redactor.text(&format!("x {text} y")), "x <redacted> y");
        }
    }

    #[test]
    fn a_secret_without_its_invisible_characters_is_hidden() {
        assert_eq!(with(&["abc\u{7}def-1\n2"]).text("abcdef-1 2"), MASK);
    }

    #[test]
    fn finds_a_secret_that_is_a_whole_value() {
        let redactor = with(&["dog", "transmission", "long-secret"]);
        redactor.keep_words(&["transmission", "dog"]);
        for text in [
            r#"{"note": "dog"}"#,
            r#"[["transmission"]]"#,
            r#"{"a": "x long-secret y"}"#,
            "long-secret",
            "dog",
        ] {
            assert!(redactor.finds_secret(text), "{text}");
        }
        for text in [
            r#"{"dog": "Hot dog"}"#,
            r#"{"url": "http://transmission:9091/"}"#,
            "{}",
        ] {
            assert!(!redactor.finds_secret(text), "{text}");
        }
    }

    #[test]
    fn a_path_of_mediactl_is_not_a_secret() {
        let redactor = with(&[]);
        redactor.keep_path(Path::new("/run/secrets/radarr"));
        let own = "radarr.api_key: /run/secrets/radarr can't be read";
        assert_eq!(redactor.text(own), own);
        assert_eq!(
            redactor.text("api_key: /run/secrets/other"),
            "api_key: <redacted>"
        );
    }

    proptest! {
        #[test]
        fn no_mix_of_encodings_gets_through(
            secret in "[ -~\u{e4}\u{1f600}]{6,30}",
            choices in proptest::collection::vec(0_u8..3, 120),
        ) {
            let redactor = Redactor::new();
            redactor.add(&secret);
            prop_assume!(!OWN_WORDS.iter().any(|word| word.contains(&secret)));
            let mut choices = choices.into_iter();
            let mixed = secret.chars().fold(String::new(), |mut out, character| {
                match choices.next().unwrap() {
                    0 => out.push(character),
                    choice => {
                        for byte in character.to_string().bytes() {
                            let _ = if choice == 1 { write!(out, "%{byte:02x}") } else { write!(out, "%{byte:02X}") };
                        }
                    }
                }
                out
            });
            let shown = redactor.text(&format!("<{mixed}>"));
            prop_assert!(!shown.contains(&mixed), "{mixed:?} in {shown:?}");
        }

        #[test]
        fn no_form_of_a_secret_gets_through(secret in ".{6,40}", before in ".{0,8}", after in ".{0,8}") {
            let redactor = Redactor::new();
            redactor.add(&secret);
            prop_assume!(!OWN_WORDS.iter().any(|word| word.contains(&secret)));
            prop_assume!(!MASK.contains(&secret));
            for form in forms(&secret) {
                if form.chars().count() < STRONG_SECRET_CHARS {
                    prop_assert_eq!(redactor.value(&json!([form])), json!([MASK]));
                    continue;
                }
                let text = format!("{before}{form}{after}");
                prop_assert!(!redactor.text(&text).contains(&form), "{form:?} in {text:?}");
                let value = redactor.value(&json!({"a": [text]}));
                prop_assert!(!value["a"][0].as_str().unwrap().contains(&form));
            }
        }

        #[test]
        fn the_structure_never_changes(secret in "[a-z\"\\\\{}:,]{1,8}", key in "[a-z\"]{1,6}", text in ".{0,20}") {
            let redactor = Redactor::new();
            redactor.add(&secret);
            let value = json!({key: [text, {"value": secret, "name": "x"}], "n": 1, "b": null});
            prop_assert_eq!(shape(&redactor.value(&value)), shape(&value));
        }
    }
}
