//! What was played to the end.

use std::collections::HashMap;

use jiff::Timestamp;
use serde::Deserialize;

use super::library::Item;
use super::{PlexClient, container};
use crate::core::error::{Error, ErrorKind, Result};

const PAGE_SIZE: usize = 1000;
/// A million plays. An app that gives more is not Plex.
const MAX_PAGES: usize = 1000;
/// The most time between the two entries that an old Plex can write for one play.
const COPY_SECONDS: u64 = 1;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Play {
    #[serde(flatten)]
    pub item: Item,
    viewed_at: Option<i64>,
    #[serde(rename = "accountID")]
    pub account_id: Option<i64>,
    #[serde(rename = "deviceID")]
    device_id: Option<i64>,
}

impl Play {
    #[must_use]
    pub fn viewed_at(&self) -> Option<Timestamp> {
        Timestamp::from_second(self.viewed_at?).ok()
    }

    /// Tells a page that came before from a new one.
    fn marks(&self) -> (Option<i64>, Option<i64>, Option<i64>, Option<String>) {
        let rating_key = self.item.rating_key.clone();
        let item = rating_key.or_else(|| self.item.full_title());
        (self.viewed_at, self.account_id, self.device_id, item)
    }

    /// Who played what, and on which device. `None` when Plex does not tell all of it.
    fn identity(&self) -> Option<(i64, i64, String)> {
        let (_, account_id, device_id, item) = self.marks();
        Some((account_id?, device_id?, item?))
    }
}

#[derive(Deserialize)]
struct Page {
    #[serde(rename = "Metadata", default)]
    plays: Vec<Play>,
}

/// The plays of one account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayCount {
    pub plays: u64,
    pub last_at: Option<Timestamp>,
}

impl PlexClient {
    /// The newest first.
    pub fn plays(&self, since: Option<Timestamp>) -> Result<Vec<Play>> {
        let mut plays = Vec::new();
        let mut page_before = None;
        for page in 0..MAX_PAGES {
            let mut request = self
                .read("/status/sessions/history/all")
                .query("sort", "viewedAt:desc")
                .query("X-Plex-Container-Start", page * PAGE_SIZE)
                .query("X-Plex-Container-Size", PAGE_SIZE);
            if let Some(since) = since {
                // The name of the parameter ends in ">", so this reads "viewedAt >= since".
                request = request.query("viewedAt>", since.as_second());
            }
            let found = container::<Page>(request)?.plays;
            let count = found.len();
            let ends = found.first().zip(found.last());
            let ends = ends.map(|(first, last)| (first.marks(), last.marks()));
            if ends.is_some() && ends == page_before {
                break;
            }
            page_before = ends;
            plays.extend(
                found
                    .into_iter()
                    .filter(|play| since.is_none() || play.viewed_at() >= since),
            );
            // More than a page means that the server gives everything at once.
            if count != PAGE_SIZE {
                return Ok(without_copies(plays));
            }
        }
        Err(Error::new(
            ErrorKind::BadResponse,
            format!("The history of {} does not end", self.http.name()),
        ))
    }
}

/// An old Plex writes one play twice when the client reports the end and also marks the item as watched. The second entry
/// can come a second later. The newer one stays.
fn without_copies(mut plays: Vec<Play>) -> Vec<Play> {
    let mut last_kept: HashMap<(i64, i64, String), i64> = HashMap::new();
    plays.retain(|play| {
        let Some((identity, at)) = play.identity().zip(play.viewed_at) else {
            return true;
        };
        let is_copy = last_kept
            .get(&identity)
            .is_some_and(|kept| kept.abs_diff(at) <= COPY_SECONDS);
        if !is_copy {
            last_kept.insert(identity, at);
        }
        !is_copy
    });
    plays
}

#[must_use]
pub fn count_by_account(plays: &[Play]) -> HashMap<i64, PlayCount> {
    let mut counts: HashMap<i64, PlayCount> = HashMap::new();
    for play in plays {
        if let Some(account) = play.account_id {
            let count = counts.entry(account).or_default();
            count.plays += 1;
            count.last_at = count.last_at.max(play.viewed_at());
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn a_play_that_is_there_twice_counts_once() {
        let first = json!({"ratingKey": "1", "viewedAt": 50, "accountID": 1, "deviceID": 2});
        let with = |key: &str, value: Value| {
            let mut play = first.clone();
            play[key] = value;
            play
        };
        let count = |plays: &[Value]| {
            let plays = plays.iter().map(|play| Play::deserialize(play).unwrap());
            without_copies(plays.collect()).len()
        };
        let other = with("accountID", json!(3));
        assert_eq!(count(&[first.clone(), other, first.clone()]), 2);
        for (key, value, expected) in [
            ("viewedAt", json!(49), 1),
            ("viewedAt", json!(48), 2),
            ("ratingKey", json!("9"), 2),
            ("deviceID", json!(4), 2),
        ] {
            let second = with(key, value);
            assert_eq!(count(&[first.clone(), second]), expected, "{key}");
        }
        let at = |second: i64| with("viewedAt", json!(second));
        assert_eq!(count(&[at(50), at(49), at(48)]), 2, "no chain of copies");
        for key in ["ratingKey", "viewedAt", "accountID", "deviceID"] {
            let unknown = with(key, Value::Null);
            assert_eq!(count(&[unknown.clone(), unknown]), 2, "{key} is not known");
        }
    }
}
