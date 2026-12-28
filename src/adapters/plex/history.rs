//! What was played to the end.

use std::collections::{HashMap, HashSet};

use jiff::Timestamp;
use serde::Deserialize;

use super::library::Item;
use super::{PlexClient, container};
use crate::core::error::{Error, ErrorKind, Result};

const PAGE_SIZE: usize = 1000;
/// A million plays. An app that gives more is not Plex.
const MAX_PAGES: usize = 1000;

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

    /// What makes it one play. `None` when Plex does not tell enough.
    fn identity(&self) -> Option<(i64, i64, Option<i64>, String)> {
        let (viewed_at, account_id, device_id, item) = self.marks();
        Some((viewed_at?, account_id?, device_id, item?))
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

/// An old Plex writes one play twice when the client reports the end and also marks the item as watched.
fn without_copies(mut plays: Vec<Play>) -> Vec<Play> {
    let mut seen = HashSet::new();
    plays.retain(|play| play.identity().is_none_or(|identity| seen.insert(identity)));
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
        assert_eq!(count(&[first.clone(), other.clone(), first.clone()]), 2);
        for (key, value) in [
            ("ratingKey", json!("9")),
            ("viewedAt", json!(51)),
            ("deviceID", json!(4)),
        ] {
            assert_eq!(count(&[first.clone(), with(key, value)]), 2, "{key}");
        }
        let unknown = json!({"title": "Film"});
        assert_eq!(count(&[unknown.clone(), unknown]), 2, "nobody knows");
    }
}
