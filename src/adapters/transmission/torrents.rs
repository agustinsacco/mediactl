//! The torrents of Transmission, in both protocols.

use std::time::Duration;

use serde_json::{Map, Value, json};

use super::{TransmissionClient, camel_case, field};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{app_words, human_seconds, without_links};
use crate::core::redact::Redactor;
use crate::core::runtime::Runtime;

const FIELDS: [&str; 18] = [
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
    "metadata_percent_complete",
    "start_date",
    "activity_date",
    "seconds_downloading",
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
    /// `Some(false)` for a magnet link that has found nobody yet who knows its files. It has no size then.
    pub has_metadata: Option<bool>,
    /// How long it has tried to download and got nothing. `None` when it does not try, for example because it waits for
    /// a slot, or when it is not known.
    pub idle_seconds: Option<u64>,
}

impl Torrent {
    /// Why it is stalled: it has tried for this long without any data.
    pub fn stalled(&self, after: Duration) -> Option<String> {
        self.idle_reason()
            .filter(|_| self.idle_seconds >= Some(after.as_secs()))
    }

    /// What is missing, and for how long. `None` when it does not try to download.
    pub fn idle_reason(&self) -> Option<String> {
        let idle = human_seconds(self.idle_seconds?);
        let what = if self.has_metadata == Some(false) {
            format!("no metadata yet after {idle}")
        } else {
            format!("no data for {idle}")
        };
        Some(match self.peers {
            Some(0) => format!("{what}, and no peers"),
            Some(1) => format!("{what}, with 1 peer"),
            Some(peers) => format!("{what}, with {peers} peers"),
            None => what,
        })
    }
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
                    .map(|item| torrent(item, runtime.now().as_second(), self.http.redactor()))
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

/// `now` is in Unix seconds, like the times of Transmission.
fn torrent(item: &Value, now: i64, redactor: &Redactor) -> Option<Torrent> {
    let fields: &Map<String, Value> = item.as_object()?;
    // Negative numbers stand for "unknown" and "not applicable".
    let count = |name: &str| field(fields, name).and_then(Value::as_u64);
    let fraction = |name: &str| {
        field(fields, name)
            .and_then(Value::as_f64)
            .filter(|value| *value >= 0.0)
    };
    let text = |name: &str| field(fields, name).and_then(Value::as_str);
    let state = usize::try_from(count("status")?)
        .ok()
        .and_then(|number| STATES.get(number).copied());
    let idle_seconds = (state == Some("downloading"))
        .then(|| {
            idle_seconds(
                now,
                count("start_date")?,
                count("activity_date")?,
                count("seconds_downloading"),
            )
        })
        .flatten();
    Some(Torrent {
        id: field(fields, "id")?.as_i64()?,
        name: without_links(text("name")?, redactor),
        hash: text("hash_string").map(str::to_owned),
        state,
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
        has_metadata: fraction("metadata_percent_complete").map(|share| share >= 1.0),
        idle_seconds,
    })
}

/// For a torrent that tries to download. `active` is the last time that it got or gave data, and 0 when it never did.
fn idle_seconds(now: i64, started: u64, active: u64, downloading: Option<u64>) -> Option<u64> {
    if started == 0 {
        return None;
    }
    // Each start sets the start time, also when a slot gets free. So the time in the queue does not count.
    let since = u64::try_from(now).ok()?.saturating_sub(started.max(active));
    // A restart of Transmission sets it too. Without any data ever, the time of all runs counts.
    let of_all_runs = downloading.filter(|_| active == 0).unwrap_or(0);
    Some(since.max(of_all_runs))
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
        let torrent = torrent(&item, 0, &Redactor::new()).unwrap();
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
            assert_eq!(torrent(&item, 0, &Redactor::new()), None);
        }
    }

    const NOW: i64 = 1_800_000_000;
    const DAY: Duration = Duration::from_hours(24);

    fn stalled(status: u32, started: i64, active: i64, other: &Value) -> Option<String> {
        let mut item = json!({
            "id": 1, "name": "x", "status": status, "error": 0, "peersConnected": 0,
            "metadataPercentComplete": 1, "secondsDownloading": 0,
            "startDate": if started == 0 { 0 } else { NOW - started },
            "activityDate": if active == 0 { 0 } else { NOW - active },
        });
        for (name, value) in other.as_object().unwrap() {
            item[name] = value.clone();
        }
        torrent(&item, NOW, &Redactor::new()).unwrap().stalled(DAY)
    }

    #[test]
    fn a_stalled_torrent_has_tried_for_the_whole_time() {
        const HOUR: i64 = 3600;
        let said = |status, started, active| stalled(status, started, active, &json!({}));
        let two_days = Some("no data for 2d, and no peers".to_owned());
        assert_eq!(said(4, 48 * HOUR, 0), two_days);
        assert_eq!(
            said(4, 90 * HOUR, 48 * HOUR),
            two_days,
            "since the last data"
        );
        for (status, started, active, why) in [
            (4, 23 * HOUR, 0, "not long enough"),
            (4, 48 * HOUR, HOUR, "it got data"),
            (4, HOUR, 48 * HOUR, "it waited for a slot until an hour ago"),
            (4, -HOUR, 0, "the clocks differ"),
            (4, 0, 48 * HOUR, "the start is not known"),
            (3, 48 * HOUR, 0, "it waits for a slot"),
            (0, 48 * HOUR, 0, "it is stopped"),
            (6, 48 * HOUR, 0, "it seeds"),
            (9, 48 * HOUR, 0, "a state that nobody knows"),
        ] {
            assert_eq!(said(status, started, active), None, "{why}");
        }
        // Transmission was restarted an hour ago.
        let runs = json!({"secondsDownloading": 48 * HOUR});
        assert_eq!(stalled(4, HOUR, 0, &runs), two_days);
        assert_eq!(stalled(4, HOUR, 47 * HOUR, &runs), None, "it had data once");
        for missing in ["startDate", "activityDate"] {
            assert_eq!(stalled(4, 48 * HOUR, 0, &json!({missing: null})), None);
        }
    }

    #[test]
    fn a_stalled_torrent_says_what_is_missing() {
        for (other, words) in [
            (
                json!({"metadataPercentComplete": 0}),
                "no metadata yet after 2d, and no peers",
            ),
            (json!({"peersConnected": 1}), "no data for 2d, with 1 peer"),
            (json!({"peersConnected": 3}), "no data for 2d, with 3 peers"),
            (json!({"peersConnected": null}), "no data for 2d"),
        ] {
            assert_eq!(stalled(4, 172_800, 0, &other).as_deref(), Some(words));
        }
    }
}
