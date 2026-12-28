//! What the app did: downloads, imports, failures, and changes of files.

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Map, Value};

use super::ArrClient;
use super::releases::QualityOf;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{app_words, without_links};
use crate::core::redact::Redactor;

/// The app's words for each type. Their numbers differ between Radarr and Sonarr, the words do not collide.
const TYPES: [(&str, &[&str]); 6] = [
    ("grabbed", &["grabbed"]),
    (
        "imported",
        &[
            "downloadFolderImported",
            "movieFolderImported",
            "seriesFolderImported",
        ],
    ),
    ("failed", &["downloadFailed"]),
    ("deleted", &["movieFileDeleted", "episodeFileDeleted"]),
    ("renamed", &["movieFileRenamed", "episodeFileRenamed"]),
    ("ignored", &["downloadIgnored"]),
];

pub const TYPE_NAMES: [&str; 6] = [
    TYPES[0].0, TYPES[1].0, TYPES[2].0, TYPES[3].0, TYPES[4].0, TYPES[5].0,
];

/// The app writes this only for a request of its API: a removal with a block, as `queue retry` sends, and "Mark as
/// failed" in its pages. A failure that it finds itself has other words.
const GIVEN_UP: &str = "Manually marked as failed";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryRecord {
    id: u32,
    movie_id: Option<u32>,
    series_id: Option<u32>,
    episode_id: Option<u32>,
    source_title: Option<String>,
    download_id: Option<String>,
    quality: Option<QualityOf>,
    date: String,
    event_type: String,
    #[serde(default)]
    data: Map<String, Value>,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub id: u32,
    pub at: Timestamp,
    /// One of `TYPE_NAMES`. `None` for an event that mediactl does not know.
    pub kind: Option<&'static str>,
    /// The app's own word.
    pub app_kind: String,
    /// The name of the release, or the path of the file.
    pub title: Option<String>,
    /// The same for each episode of a season pack.
    pub download_id: Option<String>,
    pub quality: Option<String>,
    pub movie_id: Option<u32>,
    pub show_id: Option<u32>,
    pub episode_id: Option<u32>,
    pub indexer: Option<String>,
    pub client: Option<String>,
    /// Why, for a failure, a deletion or an ignored download.
    pub message: Option<String>,
    /// For an import: the path of the file in the download, as the app wrote it. Only to compare.
    pub source_path: Option<String>,
}

/// Whose events are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Title {
    Movie(u32),
    Show(u32),
    /// The newest events of everything.
    Newest,
}

#[derive(Deserialize)]
struct Page {
    records: Vec<HistoryRecord>,
}

impl Event {
    /// Whether somebody gave this download up on purpose, so that it is no failure.
    pub fn was_given_up(&self) -> bool {
        self.kind == Some("failed") && self.message.as_deref() == Some(GIVEN_UP)
    }
}

impl ArrClient {
    /// Everything since this time, the newest first.
    pub fn history(&self, since: Timestamp) -> Result<Vec<Event>> {
        // Whole seconds, because no app promises to read more digits. The exact time counts below.
        let date = Timestamp::from_second(since.as_second()).unwrap_or(since);
        let records: Vec<HistoryRecord> = self.read("history/since").query("date", date).json()?;
        let mut events = self.events(records)?;
        events.retain(|event| event.at >= since);
        events.sort_by_key(|event| std::cmp::Reverse((event.at, event.id)));
        Ok(events)
    }

    /// The events of one title. To find what is new, compare the IDs: they do not depend on two clocks.
    pub fn history_of(&self, title: Title) -> Result<Vec<Event>> {
        let records = match title {
            Title::Movie(id) => self.read("history/movie").query("movieId", id).json()?,
            Title::Show(id) => self.read("history/series").query("seriesId", id).json()?,
            Title::Newest => {
                let page: Page = self
                    .read("history")
                    .query("page", 1)
                    .query("pageSize", 200)
                    .query("sortKey", "date")
                    .query("sortDirection", "descending")
                    .json()?;
                page.records
            }
        };
        self.events(records)
    }

    /// The highest ID, and 0 without any event.
    pub fn newest_event(&self, title: Title) -> Result<u32> {
        let events = self.history_of(title)?;
        Ok(events.iter().map(|event| event.id).max().unwrap_or(0))
    }

    fn events(&self, records: Vec<HistoryRecord>) -> Result<Vec<Event>> {
        records
            .into_iter()
            .map(|record| event(record, self.redactor()).ok_or_else(|| self.bad_date()))
            .collect()
    }

    fn bad_date(&self) -> Error {
        Error::new(
            ErrorKind::BadResponse,
            format!("{} gave an event without a valid time", self.name()),
        )
    }
}

/// `None` when the time can't be read. The links in `data` are left out: they can hold a passkey.
fn event(record: HistoryRecord, redactor: &Redactor) -> Option<Event> {
    let detail = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| record.data.get(*name)?.as_str())
            .map(|text| app_words(&without_links(text, redactor), redactor))
            .filter(|text| !text.is_empty())
    };
    let kind = TYPES
        .iter()
        .find(|(_, words)| words.contains(&record.event_type.as_str()))
        .map(|(name, _)| *name);
    Some(Event {
        id: record.id,
        at: record.date.parse().ok()?,
        kind,
        indexer: detail(&["indexer"]),
        client: detail(&["downloadClientName", "downloadClient"]),
        message: detail(&["message", "reason"]),
        source_path: record
            .data
            .get("droppedPath")
            .and_then(Value::as_str)
            .map(str::to_owned),
        app_kind: record.event_type,
        title: record
            .source_title
            .as_deref()
            .map(|title| without_links(title, redactor)),
        download_id: record.download_id.filter(|id| !id.is_empty()),
        quality: record
            .quality
            .and_then(|quality| quality.name().map(str::to_owned)),
        movie_id: record.movie_id,
        show_id: record.series_id,
        episode_id: record.episode_id,
    })
}
