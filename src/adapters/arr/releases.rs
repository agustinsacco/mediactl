//! The interactive search, and the download of one release.

use std::cmp::Reverse;
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use super::ArrClient;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::Method;
use crate::core::output::{app_words, without_links};
use crate::core::redact::Redactor;

/// The app asks every indexer while the caller waits.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(180);

/// It has no field for a download link on purpose: a link can hold a passkey.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Release {
    /// Often a link with a passkey, so it is never shown.
    pub guid: String,
    pub indexer_id: u32,
    pub indexer: Option<String>,
    pub title: String,
    pub protocol: Option<String>,
    quality: Option<QualityOf>,
    #[serde(default, deserialize_with = "count")]
    pub size: Option<u64>,
    #[serde(default, deserialize_with = "count")]
    pub seeders: Option<u64>,
    #[serde(default, deserialize_with = "count")]
    pub leechers: Option<u64>,
    pub publish_date: Option<String>,
    pub custom_format_score: Option<i64>,
    rejected: bool,
    #[serde(default)]
    rejections: Vec<String>,
    pub full_season: Option<bool>,
    season_number: Option<u32>,
    mapped_season_number: Option<u32>,
    episode_numbers: Option<Vec<u32>>,
    mapped_episode_numbers: Option<Vec<u32>>,
}

/// A number below zero is not known. One odd release must not make the whole list unreadable.
pub(super) fn count<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error> {
    let number = Option::<i64>::deserialize(deserializer)?;
    Ok(number.and_then(|number| u64::try_from(number).ok()))
}

/// How a release, a queue item and an event name their quality.
#[derive(Debug, Clone, Deserialize)]
pub struct QualityOf {
    quality: Named,
}

#[derive(Debug, Clone, Deserialize)]
struct Named {
    name: Option<String>,
}

impl QualityOf {
    pub fn name(&self) -> Option<&str> {
        self.quality.name.as_deref()
    }
}

/// What a release search is about.
#[derive(Debug, Clone, Copy)]
pub enum SearchFor {
    Movie(u32),
    Season { show_id: u32, season: u32 },
    Episode(u32),
}

impl Release {
    pub fn is_accepted(&self) -> bool {
        !self.rejected && self.rejections.is_empty()
    }

    /// The first reason why the app would not take it.
    pub fn rejection(&self, redactor: &Redactor) -> Option<String> {
        if self.is_accepted() {
            return None;
        }
        let first = self.rejections.first().map_or("", String::as_str);
        let words = app_words(&without_links(first, redactor), redactor);
        Some(if words.is_empty() {
            "The app gave no reason".to_owned()
        } else {
            words
        })
    }

    pub fn quality(&self) -> Option<&str> {
        self.quality.as_ref()?.name()
    }

    /// As the app matched it to the show. The title can have another number, for example for anime.
    pub fn season(&self) -> Option<u32> {
        self.mapped_season_number.or(self.season_number)
    }

    pub fn episodes(&self) -> &[u32] {
        [&self.mapped_episode_numbers, &self.episode_numbers]
            .into_iter()
            .flatten()
            .find(|numbers| !numbers.is_empty())
            .map_or(&[], Vec::as_slice)
    }
}

impl ArrClient {
    /// Accepted releases first, then the ones with the most seeders.
    pub fn search_releases(&self, target: SearchFor) -> Result<Vec<Release>> {
        let request = self.read("release").timeout(SEARCH_TIMEOUT);
        let request = match target {
            SearchFor::Movie(id) => request.query("movieId", id),
            SearchFor::Season { show_id, season } => request
                .query("seriesId", show_id)
                .query("seasonNumber", season),
            SearchFor::Episode(id) => request.query("episodeId", id),
        };
        let mut releases: Vec<Release> = request.json()?;
        releases.sort_by_key(|release| {
            let seeders = release.seeders.unwrap_or(0);
            (!release.is_accepted(), Reverse(seeders))
        });
        Ok(releases)
    }

    /// Downloads exactly this release. It is sent once.
    pub fn grab(&self, guid: &str, indexer_id: u32) -> Result<()> {
        let queue = format!("mediactl queue --service {}", self.name());
        self.write(Method::POST, "release")
            .json_body(&json!({ "guid": guid, "indexerId": indexer_id }))
            .state_command(queue.clone())
            .accept_status(&[500])
            .send()
            .and_then(|answer| {
                let mut answer_fields: Map<String, Value> = answer.json()?;
                if answer.status != 500 {
                    return Ok(());
                }
                // The app says with a 500 that the download client is down or refuses the release.
                let words = answer_fields.remove("message");
                let words = words.as_ref().and_then(Value::as_str).unwrap_or_default();
                Err(Error::new(
                    ErrorKind::Rejected,
                    format!(
                        "{} could not start the download: {}",
                        self.name(),
                        app_words(&without_links(words, self.redactor()), self.redactor())
                    ),
                )
                .with_hint(format!(
                    "Look at the queue before you try again: {queue}. If the download client works, choose another release"
                )))
            })
            .map_err(|error| match error.kind {
                ErrorKind::NotFound => Error::new(
                    ErrorKind::NotFound,
                    format!("{} does not know this release any more", self.name()),
                ),
                // The app can repeat the download link of the release.
                _ => Error {
                    message: without_links(&error.message, self.redactor()),
                    ..error
                },
            })
    }
}
