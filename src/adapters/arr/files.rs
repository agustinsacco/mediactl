//! The media files of the library: what the app knows about them, and the deletion of one.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::ArrClient;
use super::releases::{QualityOf, count};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::Method;
use crate::core::output::without_links;

/// A recycle bin on another disk means that the app copies the whole file before it answers.
const DELETE_TIMEOUT: Duration = Duration::from_secs(300);

/// The word of the apps for a quality or a language that they could not find out.
const UNKNOWN: &str = "Unknown";

/// The file of a movie, or of one or more episodes.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaFile {
    /// Never used again for another file: the database counts on.
    pub id: u32,
    pub path: Option<String>,
    #[serde(default, deserialize_with = "count")]
    pub size: Option<u64>,
    /// Only Sonarr has it.
    pub season_number: Option<u32>,
    quality: Option<QualityOf>,
    languages: Option<Vec<Named>>,
    media_info: Option<MediaInfo>,
    quality_cutoff_not_met: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct Named {
    name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaInfo {
    video_codec: Option<String>,
    resolution: Option<String>,
}

impl MediaFile {
    pub fn quality(&self) -> Option<&str> {
        self.quality.as_ref()?.name()
    }

    /// `None` when the app names none.
    pub fn languages(&self) -> Option<Vec<&str>> {
        let names: Vec<&str> = self
            .languages
            .iter()
            .flatten()
            .filter_map(|language| language.name.as_deref())
            .collect();
        (!names.is_empty()).then_some(names)
    }

    /// As the app writes it, for example h265 or x264.
    pub fn video_codec(&self) -> Option<&str> {
        let codec = self.media_info.as_ref()?.video_codec.as_deref();
        codec.filter(|codec| !codec.is_empty())
    }

    /// Of the picture, for example `1920x800`.
    pub fn resolution(&self) -> Option<&str> {
        let resolution = self.media_info.as_ref()?.resolution.as_deref();
        resolution.filter(|resolution| !matches!(*resolution, "" | "0x0"))
    }

    pub fn is_cutoff_met(&self) -> Option<bool> {
        self.quality_cutoff_not_met.map(|not_met| !not_met)
    }
}

/// Which files a list keeps. The names are the ones of the app.
#[derive(Debug, Default)]
pub struct FileFilter {
    /// One of them. Empty: any.
    pub qualities: Vec<String>,
    /// None of them.
    pub without_languages: Vec<String>,
    pub larger_than: Option<u64>,
}

impl FileFilter {
    pub fn is_empty(&self) -> bool {
        self.qualities.is_empty() && self.without_languages.is_empty() && self.larger_than.is_none()
    }

    /// Leaves out only what is known not to fit. A file whose quality, language or size is not known stays, because a
    /// search for bad files must not hide the doubtful ones.
    pub fn keeps(&self, file: &MediaFile) -> bool {
        let quality = file.quality().filter(|quality| *quality != UNKNOWN);
        let has_quality = self.qualities.is_empty()
            || quality.is_none_or(|quality| self.qualities.iter().any(|name| name == quality));
        let languages = file.languages().unwrap_or_default();
        let has_language = self
            .without_languages
            .iter()
            .any(|name| name != UNKNOWN && languages.contains(&name.as_str()));
        let is_large = self
            .larger_than
            .is_none_or(|limit| file.size.is_none_or(|size| size > limit));
        has_quality && !has_language && is_large
    }
}

/// What the app does when it deletes a file, by its settings.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletionSettings {
    recycle_bin: Option<String>,
    /// `None` when the version has another name for it.
    #[serde(
        alias = "autoUnmonitorPreviouslyDownloadedMovies",
        alias = "autoUnmonitorPreviouslyDownloadedEpisodes"
    )]
    pub unmonitors: Option<bool>,
}

impl DeletionSettings {
    /// `None`: the file is deleted for good.
    pub fn recycle_bin(&self) -> Option<&str> {
        let folder = self.recycle_bin.as_deref()?.trim();
        (!folder.is_empty()).then_some(folder)
    }
}

/// Which kind of file. Each app has only one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Movie,
    Episode,
}

impl FileKind {
    const fn path(self) -> &'static str {
        match self {
            Self::Movie => "moviefile",
            Self::Episode => "episodefile",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExtraFile {
    movie_file_id: Option<u32>,
    relative_path: Option<String>,
}

/// The release that a file came from, as the history of the app knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OldRelease {
    /// The event of the grab. Only this one has what the app needs to block the release.
    grab_id: u32,
    pub title: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileEvent {
    id: u32,
    event_type: String,
    source_title: Option<String>,
    download_id: Option<String>,
    /// Only Sonarr has it: one event for each episode.
    episode_id: Option<u32>,
    #[serde(default)]
    data: Map<String, Value>,
}

/// Finds the grab behind the import of this file. `None` when the app did not grab it, or when the download brought
/// other episodes too: to block a season pack makes Sonarr search for the whole season.
fn grab_of(events: &[FileEvent], file_id: u32, episode_ids: &[u32]) -> Option<(u32, String)> {
    let file_id = file_id.to_string();
    let download = events
        .iter()
        .find(|event| event.data.get("fileId").and_then(Value::as_str) == Some(&file_id))?
        .download_id
        .as_deref()
        .filter(|id| !id.is_empty())?;
    let grabs = || {
        events.iter().filter(|event| {
            event.event_type == "grabbed" && event.download_id.as_deref() == Some(download)
        })
    };
    if grabs().any(|grab| grab.episode_id.is_some_and(|id| !episode_ids.contains(&id))) {
        return None;
    }
    let last = grabs().max_by_key(|grab| grab.id)?;
    Some((last.id, last.source_title.clone()?))
}

#[derive(Deserialize)]
struct Language {
    id: i32,
    name: String,
}

impl ArrClient {
    pub fn episode_file(&self, id: u32) -> Result<MediaFile> {
        self.read(&format!("episodefile/{id}")).json()
    }

    pub fn show_files(&self, show_id: u32) -> Result<Vec<MediaFile>> {
        self.read("episodefile").query("seriesId", show_id).json()
    }

    /// Every quality that a file can have in this app.
    pub fn quality_names(&self) -> Result<Vec<String>> {
        let all: Vec<QualityOf> = self.read("qualitydefinition").json()?;
        let names = all.iter().filter_map(|quality| quality.name());
        Ok(names.map(str::to_owned).collect())
    }

    /// Every language that a file can have in this app.
    pub fn language_names(&self) -> Result<Vec<String>> {
        let all: Vec<Language> = self.read("language").json()?;
        // Below zero are choices for a profile: Any and Original.
        let of_files = all.into_iter().filter(|language| language.id >= 0);
        Ok(of_files.map(|language| language.name).collect())
    }

    pub fn deletion_settings(&self) -> Result<DeletionSettings> {
        self.read("config/mediamanagement").json()
    }

    /// Subtitles and other files that Radarr deletes with this movie file. Sonarr deletes them too, but can't list them.
    pub fn extra_files(&self, movie_id: u32, file_id: u32) -> Result<Vec<String>> {
        let all: Vec<ExtraFile> = self.read("extrafile").query("movieId", movie_id).json()?;
        Ok(all
            .into_iter()
            .filter(|extra| extra.movie_file_id == Some(file_id))
            .filter_map(|extra| extra.relative_path)
            .collect())
    }

    pub fn movie_release(&self, movie_id: u32, file_id: u32) -> Result<Option<OldRelease>> {
        let events: Vec<FileEvent> = self
            .read("history/movie")
            .query("movieId", movie_id)
            .json()?;
        Ok(self.old_release(grab_of(&events, file_id, &[])))
    }

    /// `episode_ids`: all episodes in the file.
    pub fn episode_release(
        &self,
        show_id: u32,
        season: u32,
        file_id: u32,
        episode_ids: &[u32],
    ) -> Result<Option<OldRelease>> {
        let events: Vec<FileEvent> = self
            .read("history/series")
            .query("seriesId", show_id)
            .query("seasonNumber", season)
            .json()?;
        Ok(self.old_release(grab_of(&events, file_id, episode_ids)))
    }

    fn old_release(&self, grab: Option<(u32, String)>) -> Option<OldRelease> {
        grab.map(|(grab_id, title)| OldRelease {
            grab_id,
            title: without_links(&title, self.redactor()),
        })
    }

    /// Puts the release on the blocklist. By its settings the app may then search by itself.
    pub fn block(&self, release: &OldRelease) -> Result<()> {
        self.write(Method::POST, &format!("history/failed/{}", release.grab_id))
            .state_command(format!("mediactl api {} blocklist", self.name()))
            .send()
            .and_then(|answer| super::confirm(&answer))
    }

    /// Deletes exactly this file, never the one that took its place. It is sent once. `look` shows the file.
    pub fn delete_file(&self, kind: FileKind, id: u32, look: &str) -> Result<()> {
        self.write(Method::DELETE, &format!("{}/{id}", kind.path()))
            .timeout(DELETE_TIMEOUT)
            .state_command(look.to_owned())
            .send()
            .and_then(|answer| super::confirm(&answer))
            .map_err(|error| match error.kind {
                ErrorKind::NotFound => changed_since(self.name(), id, look),
                ErrorKind::BadResponse | ErrorKind::Conflict => {
                    error.with_hint(format!("See whether the file is still there: {look}"))
                }
                _ => error,
            })
    }
}

/// The confirmation was for a file that is not the current one any more.
pub fn changed_since(service: &str, id: u32, look: &str) -> Error {
    Error::new(
        ErrorKind::Conflict,
        format!("File {id} is not the current file in {service}. Nothing was deleted"),
    )
    .with_hint(format!("Look at the current one: {look}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn file(value: &Value) -> MediaFile {
        let mut all = json!({"id": 1});
        for (key, value) in value.as_object().unwrap() {
            all[key] = value.clone();
        }
        serde_json::from_value(all).unwrap()
    }

    #[test]
    fn what_the_app_does_not_know_is_none() {
        for odd in [
            json!({}),
            json!({"quality": null, "languages": [], "mediaInfo": null, "size": -1}),
            json!({"languages": [{"name": null}], "mediaInfo": {"videoCodec": "", "resolution": "0x0"}}),
        ] {
            let file = file(&odd);
            assert_eq!(
                (file.quality(), file.languages(), file.video_codec()),
                (None, None, None)
            );
            assert_eq!(
                (file.resolution(), file.size, file.is_cutoff_met()),
                (None, None, None)
            );
        }
    }

    #[test]
    fn a_filter_leaves_out_only_what_is_known_not_to_fit() {
        let filter = |qualities: &[&str], without: &[&str], larger_than| FileFilter {
            qualities: qualities.iter().map(ToString::to_string).collect(),
            without_languages: without.iter().map(ToString::to_string).collect(),
            larger_than,
        };
        let cam = json!({"quality": {"quality": {"name": "CAM"}}, "size": 100,
            "languages": [{"name": "English"}, {"name": "French"}]});
        let unknown = json!({"quality": {"quality": {"name": "Unknown"}}, "languages": [{"name": "Unknown"}]});
        for (filter, keeps_cam) in [
            (filter(&[], &[], None), true),
            (filter(&["CAM", "TELESYNC"], &[], None), true),
            (filter(&["DVD"], &[], None), false),
            (filter(&["Unknown"], &[], None), false),
            (filter(&[], &["English"], None), false),
            (filter(&[], &["German", "French"], None), false),
            (filter(&[], &["German"], None), true),
            (filter(&[], &["Unknown"], None), true),
            (filter(&[], &[], Some(100)), false),
            (filter(&[], &[], Some(99)), true),
            (filter(&["CAM"], &["German"], Some(100)), false),
        ] {
            assert_eq!(filter.keeps(&file(&cam)), keeps_cam, "{filter:?}");
            assert!(filter.keeps(&file(&unknown)), "{filter:?}");
            assert!(filter.keeps(&file(&json!({}))), "{filter:?}");
        }
    }

    #[test]
    fn a_release_is_found_only_when_it_brought_nothing_else() {
        let events: Vec<FileEvent> = serde_json::from_value(json!([
            {"id": 1, "eventType": "grabbed", "downloadId": "A", "episodeId": 1, "sourceTitle": "Pack"},
            {"id": 2, "eventType": "grabbed", "downloadId": "A", "episodeId": 2, "sourceTitle": "Pack"},
            {"id": 3, "eventType": "downloadFolderImported", "downloadId": "A", "episodeId": 1, "data": {"fileId": "7"}},
            {"id": 4, "eventType": "grabbed", "downloadId": "B", "episodeId": 3, "sourceTitle": "One"},
            {"id": 5, "eventType": "downloadFolderImported", "downloadId": "B", "episodeId": 3, "data": {"fileId": "8"}},
            {"id": 6, "eventType": "downloadFolderImported", "episodeId": 4, "data": {"fileId": "9"}},
            {"id": 7, "eventType": "downloadFolderImported", "downloadId": "C", "episodeId": 5, "data": {"fileId": "10"}},
        ]))
        .unwrap();
        for (file, episodes, expected) in [
            (7, &[1, 2][..], Some((2, "Pack".to_owned()))),
            (7, &[1], None),
            (8, &[3], Some((4, "One".to_owned()))),
            (9, &[4], None),
            (10, &[5], None),
            (11, &[3], None),
        ] {
            assert_eq!(grab_of(&events, file, episodes), expected, "{file}");
        }
    }

    #[test]
    fn a_recycle_bin_without_a_folder_is_none() {
        for (settings, bin, unmonitors) in [
            (json!({"recycleBin": ""}), None, None),
            (json!({"recycleBin": " "}), None, None),
            (
                json!({"recycleBin": "/bin", "autoUnmonitorPreviouslyDownloadedMovies": true}),
                Some("/bin"),
                Some(true),
            ),
            (
                json!({"autoUnmonitorPreviouslyDownloadedEpisodes": false}),
                None,
                Some(false),
            ),
        ] {
            let settings: DeletionSettings = serde_json::from_value(settings).unwrap();
            assert_eq!(
                (settings.recycle_bin(), settings.unmonitors),
                (bin, unmonitors)
            );
        }
    }
}
