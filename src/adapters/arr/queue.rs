//! The download queue, and the block list that a removal can fill.

use std::collections::HashSet;

use serde::Deserialize;

use super::ArrClient;
use super::releases::QualityOf;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::Method;
use crate::core::output::{app_words, without_links};
use crate::core::redact::Redactor;

const PAGE_SIZE: u32 = 200;
/// Far more than any real queue. An app that never ends must not keep mediactl busy.
const MOST_PAGES: u32 = 200;
/// How often a queue is read that changes between two of its pages.
const MOST_READS: u32 = 3;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    total_records: u64,
    records: Vec<T>,
}

/// One item of the app. A season pack is one item for each episode.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueRecord {
    id: u32,
    download_id: Option<String>,
    movie_id: Option<u32>,
    series_id: Option<u32>,
    episode_id: Option<u32>,
    season_number: Option<u32>,
    episode: Option<EpisodeNumber>,
    title: Option<String>,
    status: Option<String>,
    tracked_download_status: Option<String>,
    tracked_download_state: Option<String>,
    status_messages: Option<Vec<StatusMessage>>,
    error_message: Option<String>,
    /// Some versions send it with a decimal point.
    size: Option<f64>,
    sizeleft: Option<f64>,
    timeleft: Option<String>,
    added: Option<String>,
    quality: Option<QualityOf>,
    protocol: Option<String>,
    download_client: Option<String>,
    indexer: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EpisodeNumber {
    episode_number: u32,
}

#[derive(Debug, Clone, Deserialize)]
struct StatusMessage {
    title: Option<String>,
    messages: Option<Vec<String>>,
}

/// One download. The items of a season pack are together, because they are removed together.
#[derive(Debug, Clone)]
pub struct Download {
    /// The first item of the app. Any of `ids` works for a removal.
    pub id: u32,
    pub ids: Vec<u32>,
    /// The ID in the download client: for a torrent its info hash.
    pub download_id: Option<String>,
    /// `None` when the app does not know what the download is for.
    pub movie_id: Option<u32>,
    pub show_id: Option<u32>,
    /// `None` also for a download with episodes of several seasons.
    pub season: Option<u32>,
    pub episode_ids: Vec<u32>,
    pub episodes: Vec<u32>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub health: Option<String>,
    pub state: Option<String>,
    pub messages: Vec<String>,
    pub size_bytes: Option<u64>,
    pub left_bytes: Option<u64>,
    pub eta_seconds: Option<u64>,
    pub added_at: Option<String>,
    pub quality: Option<String>,
    pub protocol: Option<String>,
    pub client: Option<String>,
    pub indexer: Option<String>,
}

impl Download {
    /// The app does not go on with it alone, or says that it may not.
    pub fn is_stuck(&self) -> bool {
        !self.messages.is_empty() || self.health.as_deref().is_some_and(|health| health != "ok")
    }

    /// From 0 to 1. `None` while the size is not known.
    #[expect(clippy::cast_precision_loss, reason = "a share needs no exact bytes")]
    pub fn progress(&self) -> Option<f64> {
        let size = self.size_bytes.filter(|size| *size > 0)?;
        let done = size.saturating_sub(self.left_bytes?);
        Some((done as f64 / size as f64 * 1000.0).round() / 1000.0)
    }
}

/// An entry of the block list.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Blocked {
    pub id: u32,
    movie_id: Option<u32>,
    series_id: Option<u32>,
    episode_ids: Option<Vec<u32>>,
}

impl Blocked {
    pub fn is_for(&self, download: &Download) -> bool {
        match (self.movie_id, self.series_id) {
            (Some(movie), _) => download.movie_id == Some(movie),
            (None, Some(show)) => {
                download.show_id == Some(show)
                    && self
                        .episode_ids
                        .iter()
                        .flatten()
                        .any(|id| download.episode_ids.contains(id))
            }
            (None, None) => false,
        }
    }
}

impl ArrClient {
    /// The whole queue, also what the app can't match to its library.
    pub fn queue(&self) -> Result<Vec<Download>> {
        for _ in 0..MOST_READS {
            if let Some(records) = self.queue_records()? {
                return Ok(downloads(records, self.redactor()));
            }
        }
        Err(Error::new(
            ErrorKind::BadResponse,
            format!(
                "The queue of {} changed each time while it was read, so items can be missing",
                self.name()
            ),
        )
        .with_hint("Try again in a minute."))
    }

    /// Every page. `None` when the pages do not fit together: an item that moved to another page can be missing.
    fn queue_records(&self) -> Result<Option<Vec<QueueRecord>>> {
        let mut records: Vec<QueueRecord> = Vec::new();
        let mut known = HashSet::new();
        let mut received = 0;
        let mut total = None;
        for page in 1..=MOST_PAGES {
            // Each app ignores the names of the other one.
            let answer: Page<QueueRecord> = self
                .read("queue")
                .query("page", page)
                .query("pageSize", PAGE_SIZE)
                .query("includeUnknownMovieItems", true)
                .query("includeUnknownSeriesItems", true)
                .query("includeEpisode", true)
                .json()?;
            let is_same_total = *total.get_or_insert(answer.total_records) == answer.total_records;
            if !is_same_total || answer.records.iter().any(|item| known.contains(&item.id)) {
                return Ok(None);
            }
            let count = answer.records.len() as u64;
            received += count;
            records.extend(
                answer
                    .records
                    .into_iter()
                    .filter(|item| known.insert(item.id)),
            );
            if received >= answer.total_records {
                return Ok(Some(records));
            }
            if count == 0 {
                return Ok(None);
            }
        }
        Err(Error::new(
            ErrorKind::BadResponse,
            format!("The queue of {} does not end", self.name()),
        ))
    }

    /// Removes a download from the queue and from the download client, and puts the release on the block list. The app
    /// is told not to search by itself: that depends on its settings, and nobody could say whether it did.
    pub fn remove_and_block(&self, id: u32) -> Result<()> {
        self.write(Method::DELETE, &format!("queue/{id}"))
            .query("removeFromClient", true)
            .query("blocklist", true)
            .query("skipRedownload", true)
            .state_command(format!("mediactl queue --service {}", self.name()))
            .send()
            .and_then(|answer| super::confirm(&answer))
    }

    /// The newest entries of the block list, the newest first.
    pub fn newest_blocked(&self) -> Result<Vec<Blocked>> {
        let answer: Page<Blocked> = self
            .read("blocklist")
            .query("page", 1)
            .query("pageSize", 50)
            .query("sortKey", "date")
            .query("sortDirection", "descending")
            .json()?;
        Ok(answer.records)
    }
}

fn downloads(records: Vec<QueueRecord>, redactor: &Redactor) -> Vec<Download> {
    let mut downloads: Vec<(Option<String>, Download)> = Vec::new();
    for record in records {
        let key = record.download_id.clone().filter(|id| !id.is_empty());
        let same = downloads.iter_mut().find(|(other, download)| {
            key.is_some()
                && *other == key
                && record.series_id.is_some()
                && download.show_id == record.series_id
        });
        match same {
            Some((_, download)) => join(download, &record, redactor),
            None => downloads.push((key, download(record, redactor))),
        }
    }
    downloads
        .into_iter()
        .map(|(_, download)| download)
        .collect()
}

fn join(download: &mut Download, record: &QueueRecord, redactor: &Redactor) {
    download.ids.push(record.id);
    download.episode_ids.extend(record.episode_id);
    download.episodes.extend(
        record
            .episode
            .as_ref()
            .map(|episode| episode.episode_number),
    );
    if download.season != record.season_number {
        download.season = None;
    }
    for message in messages(record, redactor) {
        if !download.messages.contains(&message) {
            download.messages.push(message);
        }
    }
}

fn download(record: QueueRecord, redactor: &Redactor) -> Download {
    Download {
        id: record.id,
        ids: vec![record.id],
        download_id: record.download_id.clone().filter(|id| !id.is_empty()),
        movie_id: record.movie_id.filter(|id| *id > 0),
        show_id: record.series_id.filter(|id| *id > 0),
        season: record.season_number,
        episode_ids: record.episode_id.into_iter().collect(),
        episodes: record
            .episode
            .iter()
            .map(|episode| episode.episode_number)
            .collect(),
        messages: messages(&record, redactor),
        size_bytes: record.size.and_then(whole_bytes),
        left_bytes: record.sizeleft.and_then(whole_bytes),
        eta_seconds: record.timeleft.as_deref().and_then(seconds),
        title: record
            .title
            .as_deref()
            .map(|title| without_links(title, redactor)),
        status: record.status,
        health: record.tracked_download_status,
        state: record.tracked_download_state,
        added_at: record.added,
        quality: record
            .quality
            .and_then(|quality| quality.name().map(str::to_owned)),
        protocol: record.protocol,
        client: record.download_client,
        indexer: record.indexer,
    }
}

/// Why it is stuck. A file name without a reason counts too: the app shows it as the problem.
fn messages(record: &QueueRecord, redactor: &Redactor) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let of_status = record.status_messages.iter().flatten().flat_map(|status| {
        let reasons = status.messages.as_deref().unwrap_or_default();
        let title = status.title.iter().filter(|_| reasons.is_empty());
        reasons.iter().chain(title)
    });
    for text in record.error_message.iter().chain(of_status) {
        let words = app_words(&without_links(text, redactor), redactor);
        if !words.is_empty() && !found.contains(&words) {
            found.push(words);
        }
    }
    found
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the range is checked"
)]
fn whole_bytes(value: f64) -> Option<u64> {
    (0.0..1e18).contains(&value).then_some(value as u64)
}

/// `00:08:32`, or `1.02:03:04` with days.
fn seconds(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('.') {
        Some((days, clock)) if clock.contains(':') => (days.parse::<u64>().ok()?, clock),
        _ => (0, text),
    };
    let clock = clock.split('.').next()?;
    let parts: Vec<u64> = clock
        .split(':')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    let [hours, minutes, seconds] = parts[..] else {
        return None;
    };
    days.checked_mul(86_400)?
        .checked_add(hours.checked_mul(3600)?)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn a_time_left_can_have_days_and_fractions() {
        for (text, expected) in [
            ("00:08:32", Some(512)),
            ("1.02:03:04", Some(93_784)),
            ("00:00:01.5000000", Some(1)),
            ("-00:00:01", None),
            ("soon", None),
            ("", None),
        ] {
            assert_eq!(seconds(text), expected, "{text}");
        }
    }

    fn all(records: serde_json::Value) -> Vec<Download> {
        downloads(serde_json::from_value(records).unwrap(), &Redactor::new())
    }

    #[test]
    fn a_season_pack_is_one_download() {
        let item = |id: u32, show: u32, season: u32, download: &str| {
            json!({"id": id, "seriesId": show, "episodeId": id + 100, "seasonNumber": season,
                "episode": {"episodeNumber": id}, "downloadId": download, "size": 100.0, "sizeleft": 25.0})
        };
        let found = all(json!([
            item(1, 5, 0, "A"),
            item(2, 5, 0, "A"),
            item(3, 5, 0, "B"),
            item(4, 6, 0, "A"),
            item(5, 5, 2, "B")
        ]));
        let ids: Vec<&[u32]> = found.iter().map(|item| item.ids.as_slice()).collect();
        assert_eq!(ids, [&[1, 2][..], &[3, 5], &[4]]);
        assert_eq!(found[0].episodes, [1, 2]);
        assert_eq!((found[0].season, found[1].season), (Some(0), None));
        assert_eq!(found[0].progress(), Some(0.75));
    }

    #[test]
    fn items_without_a_download_are_never_joined() {
        let found = all(
            json!([{"id": 1, "seriesId": 5}, {"id": 2, "seriesId": 5, "downloadId": ""}, {"id": 3}]),
        );
        assert_eq!(found.len(), 3);
        assert_eq!((found[2].movie_id, found[2].progress()), (None, None));
    }

    #[test]
    fn a_stuck_item_says_why() {
        let found = all(json!([
            {"id": 1, "trackedDownloadStatus": "ok", "errorMessage": "see http://t.example/pass123/x",
             "statusMessages": [{"title": "a.mkv", "messages": ["Sample", "Sample"]}, {"title": "b.mkv", "messages": []}]},
            {"id": 2, "trackedDownloadStatus": "warning"},
            {"id": 3, "trackedDownloadStatus": "ok", "statusMessages": null}
        ]));
        assert_eq!(
            found[0].messages,
            ["see http://t.example/...", "Sample", "b.mkv"]
        );
        let stuck: Vec<bool> = found.iter().map(Download::is_stuck).collect();
        assert_eq!(stuck, [true, true, false]);
    }

    #[test]
    fn an_entry_without_messages_hides_no_later_reason() {
        let found = all(json!([{"id": 1, "statusMessages": [
            {"title": "One or more movies were not imported", "messages": []},
            {"title": "a.mkv", "messages": ["No audio tracks detected", "Sample"]}
        ]}]));
        assert_eq!(
            found[0].messages,
            [
                "One or more movies were not imported",
                "No audio tracks detected",
                "Sample"
            ]
        );
    }

    proptest! {
        #[test]
        fn a_time_left_never_panics(text in "[0-9:.-]{0,30}") {
            let _ = seconds(&text);
        }
    }
}
