//! Values of settings as they stand in a file: which ones are secret, and which ones are the same.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Number, Value, json};
use url::Url;

use crate::core::redact::{Redactor, is_secret_name};

/// Names that the redactor does not hide in a result, but that have no place in a public repository.
static PRIVATE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    // Invariant: the pattern is a constant, and a test uses it.
    Regex::new(
        r"(?i)(keys?|web_?hook(_?urls?)?|user(_?name)?|e?mail|pin|topics?|stateless_?urls?)$",
    )
    .expect("a constant pattern compiles")
});

/// Knows no secret, so it finds only what looks like one: a login in a URL, `passkey=...`, a cookie.
static SECRET_SHAPES: LazyLock<Redactor> = LazyLock::new(Redactor::new);

/// Stands in a file where the app has a secret.
#[must_use]
pub fn marker() -> Value {
    json!({ "secret": true })
}

#[must_use]
pub fn is_marker(value: &Value) -> bool {
    value.as_object().is_some_and(|fields| {
        fields.len() == 1 && fields.get("secret").and_then(Value::as_bool) == Some(true)
    })
}

#[must_use]
pub fn holds_marker(value: &Value) -> bool {
    is_marker(value)
        || match value {
            Value::Array(items) => items.iter().any(holds_marker),
            Value::Object(fields) => fields.values().any(holds_marker),
            _ => false,
        }
}

#[must_use]
pub fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    }
}

#[must_use]
pub fn is_private_name(name: &str) -> bool {
    is_secret_name(name) || PRIVATE_NAME.is_match(name)
}

/// Whether the value has to stay out of a file. A switch or an empty value tells nothing.
#[must_use]
pub fn is_private(name: &str, value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(_) => false,
        _ if is_empty(value) => false,
        Value::String(text) => is_private_name(name) || is_private_text(text),
        _ => is_private_name(name),
    }
}

fn is_private_text(text: &str) -> bool {
    SECRET_SHAPES.text(text) != text || addresses(text).any(|url| has_private_part(url, false))
}

fn addresses(text: &str) -> impl Iterator<Item = &str> {
    text.split([' ', '\n', '\r', '\t', ',', ';'])
        .filter(|word| word.contains("://"))
}

/// Trackers and chat services put a key in the path or the query of an address. `any_path`: the address belongs to a
/// connection, where each path can be the key itself.
#[must_use]
pub fn has_private_part(address: &str, any_path: bool) -> bool {
    let Ok(url) = Url::parse(address) else {
        return true;
    };
    let is_token = |part: &str| {
        part.len() >= 16
            && part.contains(|character: char| character.is_ascii_digit())
            && part.contains(|character: char| character.is_ascii_alphabetic())
    };
    !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some_and(|query| !query.is_empty())
        || url.fragment().is_some()
        || (any_path && url.path().len() > 1)
        || url.path().split('/').any(is_token)
}

/// The value for a file: each secret in it, at any depth, is a marker.
#[must_use]
pub fn hidden(name: &str, value: &Value) -> Value {
    if is_private(name, value) {
        return marker();
    }
    match value {
        Value::Array(items) => items.iter().map(|item| hidden(name, item)).collect(),
        Value::Object(fields) => {
            let names_secret = ["name", "id", "key"].iter().any(|key| {
                let text = fields.get(*key).and_then(Value::as_str);
                text.is_some_and(is_private_name)
            });
            let hide = |(key, item): (&String, &Value)| {
                let is_value =
                    names_secret && key == "value" && !is_empty(item) && !item.is_boolean();
                let item = if is_value {
                    marker()
                } else {
                    hidden(key, item)
                };
                (key.clone(), item)
            };
            Value::Object(fields.iter().map(hide).collect())
        }
        other => normal(other),
    }
}

/// `2.0` and `2` are the same setting. Versions of an app differ in how they write it.
#[must_use]
pub fn normal(value: &Value) -> Value {
    const LARGEST_EXACT: f64 = 9_007_199_254_740_992.0;
    match value {
        Value::Number(number) if number.is_f64() => {
            let float = number.as_f64().unwrap_or_default();
            if float.fract() == 0.0 && float.abs() < LARGEST_EXACT {
                // Checked: it has no fraction, and an i64 holds it.
                #[expect(clippy::cast_possible_truncation, reason = "checked in the line above")]
                let whole = float as i64;
                Value::Number(Number::from(whole))
            } else {
                value.clone()
            }
        }
        Value::Array(items) => items.iter().map(normal).collect(),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), normal(item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Whether both mean the same setting. An app leaves a value out when it is null.
#[must_use]
pub fn same(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Number(_), Value::Number(_)) => normal(one) == normal(other),
        (Value::Array(one), Value::Array(other)) => {
            one.len() == other.len() && one.iter().zip(other).all(|(one, other)| same(one, other))
        }
        (Value::Object(one), Value::Object(other)) => one
            .keys()
            .chain(other.keys())
            .all(|key| same(entry(one, key), entry(other, key))),
        _ => one == other,
    }
}

fn entry<'v>(fields: &'v Map<String, Value>, key: &str) -> &'v Value {
    fields.get(key).unwrap_or(&Value::Null)
}

/// Whether a file gives the kind of value that the app has. Null says nothing about the kind.
fn is_same_kind(file: &Value, live: &Value) -> bool {
    file.is_null()
        || live.is_null()
        || is_marker(file)
        || is_marker(live)
        || std::mem::discriminant(file) == std::mem::discriminant(live)
}

const fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "true or false",
        Value::Number(_) => "a number",
        Value::String(_) => "a text",
        Value::Array(_) => "a list",
        Value::Object(_) => "an object",
    }
}

/// The file over the app. A setting that only the app has keeps its value, also inside an object.
fn merged(file: &Value, live: &Value) -> Value {
    match (file, live) {
        (Value::Object(file), Value::Object(live_fields)) if !is_marker(live) => {
            let mut all = live_fields.clone();
            for (key, value) in file {
                let value = merged(value, entry(live_fields, key));
                all.insert(key.clone(), value);
            }
            Value::Object(all)
        }
        _ => file.clone(),
    }
}

/// What a file changes in one item of an app.
#[derive(Debug, Default)]
pub struct Difference {
    /// The new values, still with markers.
    pub changed: Map<String, Value>,
    /// Settings that this version of the app does not have.
    pub unknown: Vec<String>,
    /// The file says that there is a secret, and the app has none.
    pub missing_secrets: Vec<String>,
}

/// Compares an item of a file with the same item of the app, in the form for a file. `Err` says what is wrong in the file.
pub fn compare(
    file: &Map<String, Value>,
    live: &Map<String, Value>,
) -> std::result::Result<Difference, String> {
    let mut difference = Difference::default();
    for (key, value) in file {
        let Some(now) = live.get(key) else {
            if !value.is_null() {
                difference.unknown.push(key.clone());
            }
            continue;
        };
        if !is_same_kind(value, now) {
            return Err(format!("{key} must be {}", kind(now)));
        }
        if is_marker(value) {
            if !is_marker(now) {
                difference.missing_secrets.push(key.clone());
            }
            continue;
        }
        let is_plain_secret =
            (is_marker(now) && !is_empty(value)) || !same(&hidden(key, value), value);
        if is_plain_secret {
            return Err(plain_secret(key));
        }
        let wanted = merged(value, now);
        if !same(&wanted, now) {
            difference.changed.insert(key.clone(), wanted);
        }
    }
    Ok(difference)
}

#[must_use]
pub fn plain_secret(key: &str) -> String {
    format!(
        "{key} is a secret, and it stands there as plain text. Write {{\"secret\": true}} in its place"
    )
}

/// The name of the first setting, at any depth, that holds a secret in plain text.
#[must_use]
pub fn find_plain_secret(fields: &Map<String, Value>) -> Option<&str> {
    let is_plain = |(name, value): &(&String, &Value)| !same(&hidden(name, value), value);
    let (name, value) = fields.iter().find(is_plain)?;
    let below = value.as_object().and_then(find_plain_secret);
    Some(below.unwrap_or(name))
}

/// Puts the app's own secrets back in place of the markers. `None` when one of them has no counterpart, or when
/// something beside it changed: a secret must not go along to another address.
#[must_use]
pub fn restored(wanted: &Value, live_hidden: &Value, live: &Value) -> Option<Value> {
    if !holds_marker(wanted) {
        return Some(wanted.clone());
    }
    if is_marker(wanted) {
        return is_marker(live_hidden).then(|| live.clone());
    }
    match (wanted, live_hidden, live) {
        (Value::Object(wanted), Value::Object(hidden), Value::Object(live)) => {
            let has_own_marker = wanted.values().any(is_marker);
            let is_moved = wanted
                .iter()
                .any(|(key, value)| !same(value, entry(hidden, key)));
            if has_own_marker && is_moved {
                return None;
            }
            wanted
                .iter()
                .map(|(key, value)| {
                    let value = restored(value, entry(hidden, key), entry(live, key))?;
                    Some((key.clone(), value))
                })
                .collect::<Option<Map<_, _>>>()
                .map(Value::Object)
        }
        (Value::Array(wanted), Value::Array(hidden), Value::Array(live)) => wanted
            .iter()
            .enumerate()
            .map(|(index, item)| {
                if !holds_marker(item) {
                    return Some(item.clone());
                }
                let place = match item.get("_id") {
                    Some(id) => hidden
                        .iter()
                        .position(|other| other.get("_id") == Some(id))?,
                    None => index,
                };
                let (hidden, live) = (hidden.get(place)?, live.get(place)?);
                is_same_part(item, hidden).then(|| restored(item, hidden, live))?
            })
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        _ => None,
    }
}

/// A plugin with a secret that is switched or moved in its list is still the same plugin.
fn is_same_part(item: &Value, live: &Value) -> bool {
    let without_place = |value: &Value| {
        let mut value = value.clone();
        if let Some(fields) = value.as_object_mut() {
            fields.retain(|key, _| !matches!(key.as_str(), "checked" | "priority"));
        }
        value
    };
    same(&without_place(item), &without_place(live))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: &Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_secret_is_known_by_its_name_or_its_shape() {
        for (name, value) in [
            ("apiKey", json!("x")),
            ("tdarrKey", json!("x")),
            ("customCertificateKey", json!("x")),
            (
                "notificationsDiscordWebhook",
                json!("https://chat.example.com/x"),
            ),
            ("webHookUrl", json!("x")),
            ("statelessUrls", json!("x")),
            ("proxy_username", json!("x")),
            ("pin", json!(1234)),
            ("feed", json!("https://user:pw@example.com/")),
            ("feed", json!("https://example.com/rss?passkey=1")),
            ("feed", json!("https://example.com/rss?u=1")),
            (
                "feed",
                json!("https://example.com/0123456789abcdef/announce"),
            ),
            (
                "trackers",
                json!("udp://a.example.com:1\n\nhttps://b.example.com/0123456789abcdef01/x"),
            ),
            ("extra", json!("&cat=1&passkey=abc")),
        ] {
            assert!(is_private(name, &value), "{name} {value}");
            assert_eq!(hidden(name, &value), marker());
        }
        for (name, value) in [
            ("apiKey", json!("")),
            ("apiKey", json!(null)),
            ("LogTokensForDebug", json!(true)),
            (
                "url",
                json!(
                    "http://jackett:9117/api/v2.0/indexers/some-long-tracker-name/results/torznab/"
                ),
            ),
            ("blocklist_url", json!("http://www.example.com/blocklist")),
            (
                "standardMovieFormat",
                json!("{Movie Title} ({Release Year}) {Quality Full}"),
            ),
            ("path", json!("/data/movies")),
        ] {
            assert!(!is_private(name, &value), "{name} {value}");
        }
    }

    #[test]
    fn secrets_are_hidden_at_any_depth() {
        let live = json!({"plugins": [{"id": "x", "InputsDB": {"host": "h", "radarr_api_key": "k"}}],
            "headers": [{"key": "apikey", "value": "v"}, {"key": "Accept", "value": ""}]});
        let shown = hidden("", &live);
        assert_eq!(
            shown["plugins"][0]["InputsDB"],
            json!({"host": "h", "radarr_api_key": marker()})
        );
        assert!(!shown.to_string().contains("\"v\""), "{shown}");
    }

    #[test]
    fn numbers_and_missing_values_compare_by_meaning() {
        assert!(same(&json!({"a": 2, "b": null}), &json!({"a": 2.0})));
        assert!(!same(&json!({"a": 2}), &json!({"a": 2.5})));
        assert!(!same(&json!([1, 2]), &json!([1])));
        assert_eq!(normal(&json!([2.0, 1.5])).to_string(), "[2,1.5]");
    }

    #[test]
    fn a_comparison_changes_only_what_the_file_says() {
        let live = map(&json!({"a": 1, "nested": {"x": 1, "y": 2}, "key": marker(), "empty": ""}));
        let file =
            map(&json!({"a": 1, "nested": {"x": 3}, "key": marker(), "gone": 1, "gone_too": null}));
        let found = compare(&file, &live).unwrap();
        assert_eq!(
            Value::Object(found.changed),
            json!({"nested": {"x": 3, "y": 2}})
        );
        assert_eq!(found.unknown, ["gone"]);
        let found = compare(&map(&json!({"empty": marker()})), &live).unwrap();
        assert_eq!(found.missing_secrets, ["empty"]);
        assert!(compare(&map(&json!({"a": "1"})), &live).is_err());
        let problem = compare(&map(&json!({"key": "plain-value"})), &live).unwrap_err();
        assert!(!problem.contains("plain-value"));
    }

    #[test]
    fn a_secret_comes_back_only_where_nothing_beside_it_changed() {
        let live = json!([{"_id": "p", "checked": true, "InputsDB": {"host": "h", "token": "t"}}, {"_id": "q"}]);
        let shown = hidden("", &live);
        let mut wanted = shown.clone();
        wanted.as_array_mut().unwrap().reverse();
        wanted[1]["checked"] = json!(false);
        let back = restored(&wanted, &shown, &live).unwrap();
        assert_eq!(
            back[1],
            json!({"_id": "p", "checked": false, "InputsDB": {"host": "h", "token": "t"}})
        );
        wanted[1]["InputsDB"]["host"] = json!("evil.example.com");
        assert_eq!(restored(&wanted, &shown, &live), None);
        let mut new = shown.clone();
        new[0]["_id"] = json!("other");
        assert_eq!(restored(&new, &shown, &live), None);
    }
}
