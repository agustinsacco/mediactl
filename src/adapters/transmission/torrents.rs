//! The torrents of Transmission, in both protocols.

use serde_json::{Map, Value, json};

use super::{TransmissionClient, camel_case, field};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{app_words, without_links};
use crate::core::redact::Redactor;
use crate::core::runtime::Runtime;

const FIELDS: [&str; 14] = [
    "id",
    "name",
    "hash_string",
    "status",
    "percent_done",
    "size_when_done",
    "left_until_done",
    "rate_download",
    "rate_upload",
    "eta",
    "peers_connected",
    "upload_ratio",
    "error",
    "error_string",
];

/// The numbers of `status`, from 0.
pub const STATES: [&str; 7] = [
    "stopped",
    "check_queued",
    "checking",
    "download_queued",
    "downloading",
    "seed_queued",
    "seeding",
];

#[derive(Debug, Clone, PartialEq)]
pub struct Torrent {
    pub id: i64,
    pub name: String,
    pub hash: Option<String>,
    /// `None` for a number that no known version uses.
    pub state: Option<&'static str>,
    /// From 0 to 1.
    pub progress: Option<f64>,
    pub size_bytes: Option<u64>,
    pub left_bytes: Option<u64>,
    pub down_bytes_per_second: Option<u64>,
    pub up_bytes_per_second: Option<u64>,
    /// `None` when Transmission does not know it.
    pub eta_seconds: Option<u64>,
    pub peers: Option<u64>,
    pub ratio: Option<f64>,
    pub error: Option<String>,
}

impl TransmissionClient {
    pub fn torrents(&self, runtime: &Runtime) -> Result<Vec<Torrent>> {
        let names: Vec<String> = FIELDS
            .iter()
            .map(|name| {
                if self.is_json_rpc() {
                    (*name).to_owned()
                } else {
                    camel_case(name)
                }
            })
            .collect();
        let answer = self.read(runtime, "torrent_get", &json!({ "fields": names }))?;
        field(&answer, "torrents")
            .and_then(Value::as_array)
            .and_then(|items| {
                items
                    .iter()
                    .map(|item| torrent(item, self.http.redactor()))
                    .collect()
            })
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::BadResponse,
                    format!(
                        "{} gave a list of torrents that mediactl does not understand",
                        self.http.name()
                    ),
                )
            })
    }
}

fn torrent(item: &Value, redactor: &Redactor) -> Option<Torrent> {
    let fields: &Map<String, Value> = item.as_object()?;
    // Negative numbers stand for "unknown" and "not applicable".
    let count = |name: &str| field(fields, name).and_then(Value::as_u64);
    let fraction = |name: &str| {
        field(fields, name)
            .and_then(Value::as_f64)
            .filter(|value| *value >= 0.0)
    };
    let text = |name: &str| field(fields, name).and_then(Value::as_str);
    Some(Torrent {
        id: field(fields, "id")?.as_i64()?,
        name: without_links(text("name")?, redactor),
        hash: text("hash_string").map(str::to_owned),
        state: usize::try_from(count("status")?)
            .ok()
            .and_then(|number| STATES.get(number).copied()),
        progress: fraction("percent_done"),
        size_bytes: count("size_when_done"),
        left_bytes: count("left_until_done"),
        down_bytes_per_second: count("rate_download"),
        up_bytes_per_second: count("rate_upload"),
        eta_seconds: count("eta"),
        peers: count("peers_connected"),
        ratio: fraction("upload_ratio"),
        error: problem(
            count("error")?,
            text("error_string").unwrap_or_default(),
            redactor,
        ),
    })
}

/// The words come from a tracker, and an announce address can hold a passkey.
fn problem(code: u64, words: &str, redactor: &Redactor) -> Option<String> {
    let words = app_words(&without_links(words, redactor), redactor);
    match (code, words.is_empty()) {
        (0, _) => None,
        (_, true) => Some(format!("error {code}")),
        (_, false) => Some(words),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_below_zero_is_unknown() {
        let item = json!({
            "id": 1, "name": "x", "status": 4, "eta": -1, "uploadRatio": -1, "error": 0,
            "percentDone": 0.25, "sizeWhenDone": 8, "leftUntilDone": 6
        });
        let torrent = torrent(&item, &Redactor::new()).unwrap();
        assert_eq!((torrent.eta_seconds, torrent.ratio), (None, None));
        assert_eq!(
            (torrent.state, torrent.progress),
            (Some("downloading"), Some(0.25))
        );
    }

    #[test]
    fn an_error_has_words_and_no_passkey() {
        assert_eq!(problem(0, "old words", &Redactor::new()), None);
        assert_eq!(problem(3, "", &Redactor::new()).as_deref(), Some("error 3"));
        let words = problem(
            2,
            "Could not reach\nhttp://t.example/pass123/announce",
            &Redactor::new(),
        );
        assert_eq!(
            words.as_deref(),
            Some("Could not reach http://t.example/...")
        );
    }

    #[test]
    fn an_item_without_a_name_or_a_status_is_not_a_torrent() {
        for item in [
            json!({"id": 1, "name": "x"}),
            json!({"id": 1, "status": 0, "error": 0}),
            json!(3),
        ] {
            assert_eq!(torrent(&item, &Redactor::new()), None);
        }
    }
}
