//! Movies and shows: what the library holds, what can be added, and the searches of the app itself.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::files::MediaFile;
use super::{ArrClient, RootFolder};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::Method;
use crate::core::output::{app_names, app_words};
use crate::core::redact::Redactor;

/// A movie of the library, or of a lookup.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Movie {
    /// 0 for a movie that is not in the library.
    #[serde(default)]
    pub id: u32,
    pub tmdb_id: u32,
    pub title: String,
    pub year: Option<u32>,
    pub monitored: bool,
    has_file: Option<bool>,
    #[serde(rename = "movieFileId")]
    file_id: Option<u32>,
    /// The oldest versions name the file only here.
    #[serde(rename = "movieFile")]
    pub file: Option<MediaFile>,
    /// The sum of all files that the app knows for the movie. It can know more than the current one.
    pub size_on_disk: Option<u64>,
    #[serde(default)]
    pub quality_profile_id: u32,
    pub path: Option<String>,
    pub status: Option<String>,
}

impl Movie {
    /// Newer versions leave `hasFile` out of a lookup and give the ID of the file.
    pub fn has_file(&self) -> Option<bool> {
        self.has_file.or_else(|| self.file_id.map(|file| file > 0))
    }
}

/// A show of the library, or of a lookup.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Show {
    /// 0 for a show that is not in the library.
    #[serde(default)]
    pub id: u32,
    pub tvdb_id: u32,
    pub title: String,
    pub year: Option<u32>,
    pub monitored: bool,
    pub series_type: Option<String>,
    #[serde(default)]
    pub quality_profile_id: u32,
    pub path: Option<String>,
    pub status: Option<String>,
    pub seasons: Vec<Season>,
    /// A lookup has it too, but there the numbers are always 0.
    pub statistics: Option<Statistics>,
}

impl Show {
    pub fn season(&self, number: u32) -> Result<&Season> {
        self.seasons
            .iter()
            .find(|season| season.season_number == number)
            .ok_or_else(|| {
                let known: Vec<String> = self
                    .seasons
                    .iter()
                    .map(|season| season.season_number.to_string())
                    .collect();
                Error::new(
                    ErrorKind::NotFound,
                    format!("{} has no season {number}", self.title),
                )
                .with_hint(format!("Its seasons: {}", known.join(", ")))
            })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Season {
    /// 0 holds the specials.
    pub season_number: u32,
    pub monitored: bool,
    pub statistics: Option<Statistics>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Statistics {
    /// Without the ones that were not broadcast yet.
    pub episode_count: Option<u64>,
    pub episode_file_count: Option<u64>,
    pub size_on_disk: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Episode {
    pub id: u32,
    pub season_number: u32,
    pub episode_number: u32,
    pub monitored: bool,
    /// 0 without a file. Several episodes can have the same one.
    #[serde(default)]
    pub episode_file_id: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QualityProfile {
    pub id: u32,
    pub name: String,
}

/// Where a new item goes, and in which quality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub profile: QualityProfile,
    pub root_folder: String,
}

/// What came of an attempt to add something.
#[derive(Debug, Clone)]
pub enum Addition<T> {
    New(T),
    /// It was there already.
    Existing(T),
}

#[derive(Deserialize)]
struct Command {
    id: u32,
    /// `manual` for a command that came through the API.
    trigger: Option<String>,
}

const OWN_SEARCH_TRIES: u32 = 20;
const OWN_SEARCH_PAUSE: Duration = Duration::from_millis(500);

/// One command for all: Radarr then searches for one after the other. Several commands would run side by side.
pub fn movie_search(ids: &[u32]) -> Value {
    json!({ "name": "MoviesSearch", "movieIds": ids })
}

pub fn episode_search(ids: &[u32]) -> Value {
    json!({ "name": "EpisodeSearch", "episodeIds": ids })
}

impl ArrClient {
    pub fn movies(&self) -> Result<Vec<Movie>> {
        self.read("movie").json()
    }

    pub fn movie(&self, id: u32) -> Result<Movie> {
        self.read(&format!("movie/{id}")).json().map_err(|error| {
            missing(
                error,
                &format!("{} has no movie {id}", self.name()),
                "mediactl movie list",
            )
        })
    }

    pub fn movie_by_tmdb(&self, tmdb_id: u32) -> Result<Option<Movie>> {
        let found: Vec<Movie> = self.read("movie").query("tmdbId", tmdb_id).json()?;
        // A version that ignores the filter gives all of them.
        Ok(found.into_iter().find(|movie| movie.tmdb_id == tmdb_id))
    }

    pub fn find_movies(&self, term: &str) -> Result<Vec<Movie>> {
        self.read("movie/lookup").query("term", term).json()
    }

    /// The whole answer, because `add` sends it back.
    pub fn look_up_movie(&self, tmdb_id: u32) -> Result<Value> {
        let unknown = format!("There is no movie with the TMDB ID {tmdb_id}");
        let hint = "mediactl movie find <title>";
        let found: Value = self
            .read("movie/lookup/tmdb")
            .query("tmdbId", tmdb_id)
            .json()
            .map_err(|error| {
                // Radarr answers 500 for an ID that TMDB does not know, so only its words tell.
                if error
                    .message
                    .contains(&format!("tmdbId {tmdb_id} was not found"))
                {
                    not_found(&unknown, hint)
                } else {
                    missing(error, &unknown, hint)
                }
            })?;
        if found["tmdbId"] == tmdb_id {
            Ok(found)
        } else {
            Err(not_found(&unknown, hint))
        }
    }

    pub fn shows(&self) -> Result<Vec<Show>> {
        self.read("series").json()
    }

    pub fn show(&self, id: u32) -> Result<Show> {
        serde_json::from_value(self.show_as_sent(id)?).map_err(|_| {
            Error::new(
                ErrorKind::BadResponse,
                format!(
                    "{} gave a show that mediactl does not understand",
                    self.name()
                ),
            )
        })
    }

    /// The whole answer, because a change sends it back.
    pub fn show_as_sent(&self, id: u32) -> Result<Value> {
        self.read(&format!("series/{id}")).json().map_err(|error| {
            missing(
                error,
                &format!("{} has no show {id}", self.name()),
                "mediactl show list",
            )
        })
    }

    pub fn show_by_tvdb(&self, tvdb_id: u32) -> Result<Option<Show>> {
        let found: Vec<Show> = self.read("series").query("tvdbId", tvdb_id).json()?;
        Ok(found.into_iter().find(|show| show.tvdb_id == tvdb_id))
    }

    pub fn find_shows(&self, term: &str) -> Result<Vec<Show>> {
        self.read("series/lookup").query("term", term).json()
    }

    /// The whole answer, because `add` sends it back.
    pub fn look_up_show(&self, tvdb_id: u32) -> Result<Value> {
        let found: Vec<Value> = self
            .read("series/lookup")
            .query("term", format!("tvdb:{tvdb_id}"))
            .json()?;
        found
            .into_iter()
            .find(|show| show["tvdbId"] == tvdb_id)
            .ok_or_else(|| {
                not_found(
                    &format!("There is no show with the TVDB ID {tvdb_id}"),
                    "mediactl show find <title>",
                )
            })
    }

    pub fn show_episodes(&self, show_id: u32) -> Result<Vec<Episode>> {
        self.read("episode").query("seriesId", show_id).json()
    }

    pub fn season_episodes(&self, show_id: u32, season: u32) -> Result<Vec<Episode>> {
        let mut episodes: Vec<Episode> = self
            .read("episode")
            .query("seriesId", show_id)
            .query("seasonNumber", season)
            .json()?;
        episodes.retain(|episode| episode.season_number == season);
        Ok(episodes)
    }

    pub fn episode(&self, show: &Show, season: u32, number: u32) -> Result<Episode> {
        self.episode_and_season(show, season, number)
            .map(|(episode, _)| episode)
    }

    /// The episode, and all episodes of its season from the same answer.
    pub fn episode_and_season(
        &self,
        show: &Show,
        season: u32,
        number: u32,
    ) -> Result<(Episode, Vec<Episode>)> {
        show.season(season)?;
        let episodes = self.season_episodes(show.id, season)?;
        let found = episodes
            .iter()
            .find(|episode| episode.episode_number == number)
            .cloned();
        found.map(|episode| (episode, episodes)).ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("{} has no episode {number} in season {season}", show.title),
            )
        })
    }

    pub fn quality_profiles(&self) -> Result<Vec<QualityProfile>> {
        self.read("qualityprofile").json()
    }

    /// Resolves the profile and the root folder: the flag, the config, or the only one that exists. Never a guess.
    pub fn target(
        &self,
        service: &Service,
        profile: Option<&str>,
        root_folder: Option<&str>,
    ) -> Result<Target> {
        let defaults = &service.defaults;
        let profiles = self.quality_profiles()?;
        let roots: Vec<RootFolder> = self.read("rootfolder").json()?;
        let paths: Vec<String> = roots.into_iter().map(|root| root.path).collect();
        Ok(Target {
            profile: choose_profile(
                profiles,
                Wanted::new(
                    profile,
                    "--profile",
                    defaults.profile.as_deref(),
                    "defaults.profile",
                ),
                self.redactor(),
            )?,
            root_folder: choose_root(
                paths,
                Wanted::new(
                    root_folder,
                    "--root",
                    defaults.root_folder.as_deref(),
                    "defaults.root_folder",
                ),
                self.redactor(),
            )?,
        })
    }

    pub fn add_movie(&self, item: &Value, tmdb_id: u32) -> Result<Addition<Movie>> {
        let sent = self.post_new("movie", item, "mediactl movie list");
        first_or_second(sent, || self.movie_by_tmdb(tmdb_id))
    }

    pub fn add_show(&self, item: &Value, tvdb_id: u32) -> Result<Addition<Show>> {
        let sent = self.post_new("series", item, "mediactl show list");
        first_or_second(sent, || self.show_by_tvdb(tvdb_id))
    }

    fn post_new<T: DeserializeOwned>(
        &self,
        path: &str,
        item: &Value,
        list_command: &str,
    ) -> Result<T> {
        self.write(Method::POST, path)
            .json_body(item)
            .state_command(format!("{list_command} --service {}", self.name()))
            .json()
    }

    /// Starts a command of the app, for example a search. Returns the ID of the command.
    pub fn start(&self, command: &Value) -> Result<u32> {
        self.start_or_join(command).map(|command| command.id)
    }

    fn start_or_join(&self, command: &Value) -> Result<Command> {
        self.write(Method::POST, "command")
            .json_body(command)
            .state_command(format!("mediactl queue --service {}", self.name()))
            .json()
    }

    /// Like `start`, for something that is not monitored and that the app may be searching for by itself at this moment.
    /// The app starts no second command that is equal, and answers with its own one, which skips what is not monitored.
    /// That one is over soon, so this asks again until the command is really ours.
    pub fn start_own(&self, command: &Value, pause: &dyn Fn(Duration) -> bool) -> Result<u32> {
        for _ in 0..OWN_SEARCH_TRIES {
            let started = self.start_or_join(command)?;
            if started.trigger.is_none_or(|trigger| trigger == "manual") {
                return Ok(started.id);
            }
            if !pause(OWN_SEARCH_PAUSE) {
                break;
            }
        }
        Err(Error::new(
            ErrorKind::Conflict,
            format!(
                "{} is busy with a search of its own, which skips what is not monitored",
                self.name()
            ),
        ))
    }

    pub fn search_movie(&self, id: u32) -> Result<u32> {
        self.search_movies(&[id])
    }

    pub fn search_movies(&self, ids: &[u32]) -> Result<u32> {
        self.start(&movie_search(ids))
    }

    pub fn search_show(&self, id: u32) -> Result<u32> {
        self.start(&json!({ "name": "SeriesSearch", "seriesId": id }))
    }

    pub fn search_season(&self, show_id: u32, season: u32) -> Result<u32> {
        self.start(&json!({ "name": "SeasonSearch", "seriesId": show_id, "seasonNumber": season }))
    }

    pub fn search_episodes(&self, ids: &[u32]) -> Result<u32> {
        self.start(&episode_search(ids))
    }

    /// Monitors the show and one season. Sonarr takes only the whole show, so everything else goes back as it came.
    pub fn monitor_season(&self, show_id: u32, season: u32) -> Result<()> {
        let mut show = self.show_as_sent(show_id)?;
        show["monitored"] = true.into();
        for item in show["seasons"].as_array_mut().into_iter().flatten() {
            if item["seasonNumber"] == season {
                item["monitored"] = true.into();
            }
        }
        self.write(Method::PUT, &format!("series/{show_id}"))
            .json_body(&show)
            .state_command(format!("mediactl show list --service {}", self.name()))
            .json::<Show>()
            .map(|_| ())
    }

    pub fn monitor_episodes(&self, ids: &[u32]) -> Result<()> {
        self.write(Method::PUT, "episode/monitor")
            .json_body(&json!({ "episodeIds": ids, "monitored": true }))
            .state_command(format!("mediactl show list --service {}", self.name()))
            .send()
            .and_then(|answer| super::confirm(&answer))
    }
}

/// A refusal can mean that another agent was faster. Its words differ between versions, so the library decides.
fn first_or_second<T>(
    sent: Result<T>,
    find: impl FnOnce() -> Result<Option<T>>,
) -> Result<Addition<T>> {
    match sent {
        Ok(new) => Ok(Addition::New(new)),
        Err(error) if matches!(error.kind, ErrorKind::Rejected | ErrorKind::Conflict) => {
            find()?.map(Addition::Existing).ok_or(error)
        }
        Err(error) => Err(error),
    }
}

fn not_found(message: &str, command: &str) -> Error {
    Error::new(ErrorKind::NotFound, message).with_hint(format!("Look it up: {command}"))
}

fn missing(error: Error, message: &str, command: &str) -> Error {
    if error.kind == ErrorKind::NotFound {
        not_found(message, command)
    } else {
        error
    }
}

/// A profile or a folder that the user named, and where: the flag wins over the config.
#[derive(Clone, Copy)]
struct Wanted<'a> {
    text: Option<&'a str>,
    flag: &'static str,
    place: &'static str,
}

impl<'a> Wanted<'a> {
    fn new(
        given: Option<&'a str>,
        flag: &'static str,
        configured: Option<&'a str>,
        key: &'static str,
    ) -> Self {
        Self {
            text: given.or(configured),
            flag,
            place: if given.is_some() { flag } else { key },
        }
    }

    /// Nothing was named: only a single choice needs no answer.
    fn only<T>(self, mut choices: Vec<T>, what: &str, shown: &str) -> Result<T> {
        match (choices.pop(), choices.is_empty()) {
            (Some(only), true) => Ok(only),
            (None, _) => Err(Error::not_configured(format!("The app has no {what}"))
                .with_hint("Add one in the settings of the app.")),
            (Some(_), false) => Err(Error::new(
                ErrorKind::InputRequired,
                format!("There is more than one {what}, and none was chosen. The app has: {shown}"),
            )
            .with_hint(format!("Choose one of them, and add it with {}", self.flag))),
        }
    }
}

fn choose_profile(
    profiles: Vec<QualityProfile>,
    wanted: Wanted<'_>,
    redactor: &Redactor,
) -> Result<QualityProfile> {
    let shown = |profiles: &[QualityProfile]| {
        let shown: Vec<String> = profiles
            .iter()
            .map(|profile| format!("{} (ID {})", app_words(&profile.name, redactor), profile.id))
            .collect();
        shown.join(", ")
    };
    let all = shown(&profiles);
    let Some(text) = wanted.text else {
        return wanted.only(profiles, "quality profile", &all);
    };
    let matching = |is_match: &dyn Fn(&QualityProfile) -> bool| -> Vec<QualityProfile> {
        profiles
            .iter()
            .filter(|profile| is_match(profile))
            .cloned()
            .collect()
    };
    let mut found = matching(&|profile| profile.name == text || profile.id.to_string() == text);
    if found.is_empty() {
        found = matching(&|profile| profile.name.to_lowercase() == text.to_lowercase());
    }
    match found.as_slice() {
        [only] => Ok(only.clone()),
        [] => Err(Error::usage(format!(
            "{} names no quality profile of the app. The app has: {all}",
            wanted.place
        ))
        .with_hint("Use the name or the ID of one of them")),
        several => Err(Error::usage(format!(
            "{} fits more than one quality profile: {}",
            wanted.place,
            shown(several)
        ))
        .with_hint("Use the ID of one of them")),
    }
}

/// The oldest versions accept a folder that they do not know, so it is checked here.
fn choose_root(paths: Vec<String>, wanted: Wanted<'_>, redactor: &Redactor) -> Result<String> {
    let all = app_names(paths.iter().map(String::as_str), redactor);
    let Some(text) = wanted.text else {
        return wanted.only(paths, "root folder", &all);
    };
    let plain = |path: &str| path.trim_end_matches(['/', '\\']).to_owned();
    paths
        .into_iter()
        .find(|path| plain(path) == plain(text))
        .ok_or_else(|| {
            Error::usage(format!(
                "{} is no root folder of the app. The app has: {all}",
                wanted.place
            ))
            .with_hint("Use one of them")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(wanted: Option<&str>, names: &[(u32, &str)]) -> Result<u32> {
        let profiles = names
            .iter()
            .map(|(id, name)| QualityProfile {
                id: *id,
                name: (*name).to_owned(),
            })
            .collect();
        choose_profile(
            profiles,
            Wanted::new(wanted, "--profile", None, "defaults.profile"),
            &Redactor::new(),
        )
        .map(|profile| profile.id)
    }

    #[test]
    fn a_profile_is_never_a_guess() {
        let two = [(1, "Any"), (4, "HD-1080p")];
        assert_eq!(profile(Some("HD-1080p"), &two), Ok(4));
        assert_eq!(profile(Some("hd-1080P"), &two), Ok(4));
        assert_eq!(profile(Some("4"), &two), Ok(4));
        assert_eq!(profile(None, &two[..1]), Ok(1));
        let error = profile(None, &two).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InputRequired);
        assert_eq!(
            error.message,
            "There is more than one quality profile, and none was chosen. The app has: Any (ID 1), HD-1080p (ID 4)"
        );
        assert_eq!(
            profile(Some("HD"), &two).unwrap_err().kind,
            ErrorKind::Usage
        );
        assert_eq!(
            profile(None, &[]).unwrap_err().kind,
            ErrorKind::NotConfigured
        );
    }

    #[test]
    fn a_profile_name_that_fits_two_is_a_usage_error() {
        for (wanted, names) in [
            ("hd", [(1, "HD"), (2, "Hd")]),
            ("HD", [(1, "HD"), (2, "HD")]),
            ("2", [(1, "2"), (2, "Any")]),
        ] {
            let error = profile(Some(wanted), &names).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Usage, "{wanted}");
            assert!(error.message.contains("(ID 2)"));
        }
        assert_eq!(profile(Some("Hd"), &[(1, "HD"), (2, "Hd")]), Ok(2));
    }

    #[test]
    fn a_root_folder_must_be_one_of_the_app() {
        let root = |flag: Option<&str>, config: Option<&str>, paths: &[&str]| {
            let paths = paths.iter().map(ToString::to_string).collect();
            choose_root(
                paths,
                Wanted::new(flag, "--root", config, "defaults.root_folder"),
                &Redactor::new(),
            )
        };
        assert_eq!(root(Some("/b/"), Some("/a"), &["/a", "/b"]).unwrap(), "/b");
        assert_eq!(root(None, Some("/a"), &["/a/", "/b"]).unwrap(), "/a/");
        assert_eq!(root(None, None, &["/a"]).unwrap(), "/a");
        assert_eq!(
            root(None, None, &["/a", "/b"]).unwrap_err().kind,
            ErrorKind::InputRequired
        );
        let error = root(None, Some("/c"), &["/a", "/b"]).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Usage);
        assert!(error.message.contains("defaults.root_folder"));
        assert_eq!(
            root(None, None, &[]).unwrap_err().kind,
            ErrorKind::NotConfigured
        );
    }
}
