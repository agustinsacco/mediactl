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

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Play {
    #[serde(flatten)]
    pub item: Item,
    viewed_at: Option<i64>,
    #[serde(rename = "accountID")]
    pub account_id: Option<i64>,
}

impl Play {
    #[must_use]
    pub fn viewed_at(&self) -> Option<Timestamp> {
        Timestamp::from_second(self.viewed_at?).ok()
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
            plays.extend(
                found
                    .into_iter()
                    .filter(|play| since.is_none() || play.viewed_at() >= since),
            );
            // More than a page means that the server gives everything at once.
            if count != PAGE_SIZE {
                return Ok(plays);
            }
        }
        Err(Error::new(
            ErrorKind::BadResponse,
            format!("The history of {} does not end", self.http.name()),
        ))
    }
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
