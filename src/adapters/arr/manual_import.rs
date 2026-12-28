//! The import of a finished download by hand: which files the app sees, where each would go, and the import itself.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::ArrClient;
use super::library::Movie;
use crate::core::error::Result;
use crate::core::output::{app_words, without_links};

/// The app opens each file to read its length and its tracks.
const LIST_TIMEOUT: Duration = Duration::from_mins(3);

/// A file of a download, as the app gives it. Its own fields go back unchanged with the import.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileRecord {
    id: u32,
    path: String,
    relative_path: Option<String>,
    folder_name: Option<String>,
    size: Option<u64>,
    movie: Option<Movie>,
    series: Option<Series>,
    episodes: Option<Vec<EpisodeRecord>>,
    #[serde(default)]
    quality: Value,
    languages: Option<Vec<Value>>,
    release_group: Option<String>,
    /// Only newer versions have this one and the next.
    indexer_flags: Option<Value>,
    release_type: Option<Value>,
    rejections: Option<Vec<Rejection>>,
}

#[derive(Deserialize)]
struct Series {
    id: u32,
    title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EpisodeRecord {
    id: u32,
    season_number: u32,
    episode_number: u32,
    has_file: Option<bool>,
}

#[derive(Deserialize)]
struct Rejection {
    reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImportFile {
    /// Made from the path by the app, so it stays the same.
    pub id: u32,
    pub path: String,
    /// The path inside the download, for people.
    pub name: String,
    pub size_bytes: Option<u64>,
    /// `None` when the app does not know what the file is.
    pub target: Option<Target>,
    pub quality: Option<String>,
    pub languages: Vec<String>,
    /// Why the app would not import it by itself.
    pub rejections: Vec<String>,
    /// What the import sends for this file.
    body: Value,
}

/// The movie, or the episodes of one season.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub media_id: u32,
    pub title: String,
    pub season: Option<u32>,
    pub episodes: Vec<u32>,
    episode_ids: Vec<u32>,
    /// Whether the import would replace a file. `None` when the app does not tell.
    pub has_file: Option<bool>,
}

impl Target {
    /// Whether the second of two imports would replace the file of the first one.
    pub fn is_same(&self, other: &Self) -> bool {
        self.media_id == other.media_id
            && (self.episode_ids.is_empty()
                || self
                    .episode_ids
                    .iter()
                    .any(|id| other.episode_ids.contains(id)))
    }
}

impl ArrClient {
    /// The files of a finished download. Empty when the app does not follow the download any more.
    pub fn import_files(&self, download_id: &str) -> Result<Vec<ImportFile>> {
        let records: Vec<FileRecord> = self
            .read("manualimport")
            .timeout(LIST_TIMEOUT)
            .query("downloadId", download_id)
            .query("filterExistingFiles", false)
            .json()?;
        Ok(records
            .into_iter()
            .map(|record| self.import_file(record, download_id))
            .collect())
    }

    fn import_file(&self, record: FileRecord, download_id: &str) -> ImportFile {
        let redactor = self.redactor();
        let target = target(&record);
        let mut body = json!({
            "path": record.path,
            "folderName": record.folder_name,
            "quality": record.quality,
            "languages": record.languages,
            "releaseGroup": record.release_group,
            "downloadId": download_id,
        });
        if let Some(target) = &target {
            if record.movie.is_some() {
                body["movieId"] = target.media_id.into();
            } else {
                body["seriesId"] = target.media_id.into();
                body["episodeIds"] = json!(target.episode_ids);
            }
        }
        for (name, value) in [
            ("indexerFlags", record.indexer_flags),
            ("releaseType", record.release_type),
        ] {
            if let Some(value) = value {
                body[name] = value;
            }
        }
        let name = |value: &Value| value["name"].as_str().map(str::to_owned);
        ImportFile {
            id: record.id,
            name: without_links(
                record.relative_path.as_deref().unwrap_or(&record.path),
                redactor,
            ),
            path: record.path,
            size_bytes: record.size,
            target,
            quality: name(&record.quality["quality"]),
            languages: record.languages.iter().flatten().filter_map(name).collect(),
            rejections: record
                .rejections
                .iter()
                .flatten()
                .filter_map(|rejection| rejection.reason.as_deref())
                .map(|reason| app_words(&without_links(reason, redactor), redactor))
                .collect(),
            body,
        }
    }

    /// Starts the import of these files and returns the ID of the command. The app imports each one as it is told: it
    /// does not look at its rejections, and replaces a file that is there.
    pub fn start_import(&self, files: &[&ImportFile], may_move: bool) -> Result<u32> {
        let files: Vec<&Value> = files.iter().map(|file| &file.body).collect();
        // `copy` makes a hard link when the app may and can. `auto` can move a file, and then a torrent can't seed it.
        let mode = if may_move { "auto" } else { "copy" };
        self.start(&json!({ "name": "ManualImport", "files": files, "importMode": mode }))
    }
}

fn target(record: &FileRecord) -> Option<Target> {
    if let Some(movie) = &record.movie {
        return (movie.id > 0).then(|| Target {
            media_id: movie.id,
            title: movie.title.clone(),
            season: None,
            episodes: Vec::new(),
            episode_ids: Vec::new(),
            has_file: movie.has_file(),
        });
    }
    let show = record.series.as_ref().filter(|show| show.id > 0)?;
    let episodes = record.episodes.as_deref().unwrap_or_default();
    // Without episodes the app knows the show only.
    let season = episodes.first()?.season_number;
    let has_file = |known: bool| episodes.iter().any(|item| item.has_file == Some(known));
    Some(Target {
        media_id: show.id,
        title: show.title.clone(),
        season: Some(season),
        episodes: episodes.iter().map(|item| item.episode_number).collect(),
        episode_ids: episodes.iter().map(|item| item.id).collect(),
        has_file: if has_file(true) {
            Some(true)
        } else if episodes.iter().all(|item| item.has_file == Some(false)) {
            Some(false)
        } else {
            None
        },
    })
}
