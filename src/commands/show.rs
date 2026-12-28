use clap::ValueEnum;
use serde_json::{Value, json};

use super::files::{self, FilterArgs, Replacement};
use super::meta::{CHANGED, CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::releases::{self, Grab};
use super::{Limit, OneService, connect_arr, problem_text, profile_name, titled};
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::files::{FileKind, MediaFile};
use crate::adapters::arr::library::{Addition, Episode, Show, episode_search};
use crate::adapters::arr::releases::SearchFor;
use crate::core::app::App;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, columns, human_bytes, list};
use crate::core::runtime::Runtime;

const APPS: &[App] = &[App::Sonarr];
const FOUND_LIMIT: usize = 20;
const LIST_LIMIT: usize = 100;

pub const METADATA: &[CommandMeta] = &[
    CommandMeta {
        name: "show find",
        description: "Look up a show by title. Shows the TVDB ID for `show add`, and whether the library has it",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: FOUND,
            also: &[],
        },
        example: &["pioneer one"],
    },
    CommandMeta {
        name: "show add",
        description: "Add a show to Sonarr and search for its missing episodes. A show that is there already stays as it is",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(ADDED),
        example: &[
            "170551",
            "--profile",
            "HD-1080p",
            "--monitor",
            "first-season",
        ],
    },
    CommandMeta {
        name: "show search",
        description: "Let Sonarr search for a show, a season or one episode. For a show or a season it skips what is not monitored. The search runs in Sonarr: look at `queue` after a minute",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(SEARCHED),
        example: &["3", "1", "5"],
    },
    CommandMeta {
        name: "show list",
        description: "List the shows of the library with their seasons, or the ones with this text in the title",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: LISTED,
            also: &[],
        },
        example: &["pioneer"],
    },
    CommandMeta {
        name: "show releases",
        description: "Ask all indexers for releases of a season or an episode, accepted ones first. Downloads nothing. Can take 3 minutes",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: &[
                releases::REF,
                releases::TITLE,
                field("season", "integer|null", "0 holds the specials"),
                field(
                    "episodes",
                    "array",
                    "The episode numbers. Empty when the app knows none",
                ),
                field("full_season", "boolean|null", "Whether it is a season pack"),
                releases::INDEXER,
                releases::PROTOCOL,
                releases::QUALITY,
                releases::SIZE,
                releases::SEEDERS,
                releases::LEECHERS,
                releases::PUBLISHED,
                releases::SCORE,
                releases::ACCEPTED,
                releases::REJECTION,
            ],
            also: releases::ENVELOPE,
        },
        example: &["3", "1"],
    },
    CommandMeta {
        name: "show grab",
        description: "Download exactly one release, by its ref from `show releases`. The ref works for 30 minutes",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(releases::GRABBED),
        example: &["0123456789ab"],
    },
    CommandMeta {
        name: "show monitor",
        description: "Monitor one season with all its episodes, and the show itself. Starts no search",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(MONITORED),
        example: &["3", "2"],
    },
    CommandMeta {
        name: "show files",
        description: "List the episode files of one show or season. The filters find bad sources, wrong languages and large files, and all of them must fit. Three requests to Sonarr for a show, whatever its size",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: FILE,
            also: &[],
        },
        example: &["3", "1", "--without-language", "English"],
    },
    CommandMeta {
        name: "show replace",
        description: "Delete the file of one episode, block its release and search for another one. Without --yes it changes nothing: it shows the file and ends with exit code 11. To keep the old file until a better one is there, use `show releases` and `show grab`",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(REPLACED),
        example: &["3", "1", "5", "--yes", "345"],
    },
];

const SERVICE: Field = field("service", "string", "The name in the config");
const TITLE: Field = field("title", "string", "The title");
const YEAR: Field = field("year", "integer|null", "The year of the first episode");
const STATUS: Field = field(
    "status",
    "string|null",
    "The app's word, for example upcoming, continuing or ended",
);
const SHOW_ID: Field = field("id", "integer", "What the other show commands take");
const SERIES_TYPE: Field = field(
    "series_type",
    "string|null",
    "standard, daily or anime. It decides how Sonarr reads episode numbers",
);
const PROFILE: Field = field("profile", "string|null", "The quality profile");
const PATH: Field = field("path", "string|null", "Its folder, as Sonarr sees it");
const SHOW_MONITORED: Field = field("monitored", "boolean", "Whether Sonarr looks for the show");

const FOUND: &[Field] = &[
    field("tvdb_id", "integer", "What `show add` takes"),
    TITLE,
    YEAR,
    STATUS,
    field(
        "seasons",
        "array",
        "The season numbers. 0 holds the specials",
    ),
    field("in_library", "boolean", "Whether Sonarr has it"),
    field("id", "integer|null", "The ID in Sonarr, when it has it"),
    field(
        "monitored",
        "boolean|null",
        "null when it is not in the library",
    ),
];

const LISTED: &[Field] = &[
    SHOW_ID,
    field("tvdb_id", "integer", "The TVDB ID"),
    TITLE,
    YEAR,
    STATUS,
    SERIES_TYPE,
    SHOW_MONITORED,
    field(
        "episodes",
        "integer|null",
        "Monitored episodes that were broadcast, and episodes with a file",
    ),
    field("episodes_with_file", "integer|null", "Downloaded episodes"),
    field("size_bytes", "integer|null", "The size of all its files"),
    PROFILE,
    PATH,
    field(
        "seasons",
        "array",
        "Each with season, monitored, episodes and episodes_with_file. Season 0 holds the specials",
    ),
];

const ADDED: &[Field] = &[
    SERVICE,
    SHOW_ID,
    field("tvdb_id", "integer", "The TVDB ID"),
    TITLE,
    YEAR,
    field(
        "changed",
        "boolean",
        "Whether this run added it. false when it was there already",
    ),
    SHOW_MONITORED,
    SERIES_TYPE,
    PROFILE,
    PATH,
    field(
        "search_started",
        "boolean",
        "Whether Sonarr was told to search for missing episodes",
    ),
];

const SEARCHED: &[Field] = &[
    SERVICE,
    field("id", "integer", "The ID of the show in Sonarr"),
    TITLE,
    field("season", "integer|null", "null for the whole show"),
    field("episode", "integer|null", "null for a whole season"),
    field(
        "monitored",
        "boolean",
        "Whether the show, the season or the episode is monitored. If not, Sonarr finds nothing for a show or a season",
    ),
    CHANGED,
    field(
        "command_id",
        "integer",
        "The search in Sonarr. Its state: mediactl api <service> command/<id>",
    ),
];

const MONITORED: &[Field] = &[
    SERVICE,
    field("id", "integer", "The ID of the show in Sonarr"),
    TITLE,
    field("season", "integer", "0 holds the specials"),
    field("episodes", "integer", "How many episodes the season has"),
    CHANGED,
    PROBLEM,
];

const FILE_EPISODES: Field = field(
    "episodes",
    "array",
    "The numbers of all episodes in the file. Often one",
);

const FILE: &[Field] = &[
    files::FILE_ID,
    field("season", "integer|null", "0 holds the specials"),
    FILE_EPISODES,
    field("size_bytes", "integer|null", "The size of the file"),
    files::QUALITY,
    files::LANGUAGES,
    files::VIDEO_CODEC,
    files::RESOLUTION,
    files::CUTOFF_MET,
    field("path", "string|null", "The file, as Sonarr sees it"),
];

const REPLACED: &[Field] = &[
    SERVICE,
    field("id", "integer", "The ID of the show in Sonarr"),
    TITLE,
    field("season", "integer", "0 holds the specials"),
    FILE_EPISODES,
    files::REPLACED_FILE,
    files::REPLACED_PATH,
    files::REPLACED_SIZE,
    files::QUALITY,
    files::LANGUAGES,
    files::VIDEO_CODEC,
    files::RESOLUTION,
    files::CUTOFF_MET,
    files::EXTRA_FILES,
    files::RECYCLE_BIN,
    files::UNMONITORS,
    files::RELEASE,
    CHANGED,
    files::DELETED,
    files::RELEASE_BLOCKED,
    files::SEARCH_STARTED,
    files::COMMAND_ID,
    PROBLEM,
];

/// Find, add, search and download shows with Sonarr
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: ShowCommand,
}

#[derive(Debug, clap::Subcommand)]
enum ShowCommand {
    Find(Find),
    Add(Add),
    Search(Search),
    List(List),
    Releases(Releases),
    Grab(Grab),
    Monitor(Monitor),
    Files(Files),
    Replace(Replace),
}

#[derive(Debug, clap::Args)]
struct Find {
    /// The title, or a part of it. Quote it when it has spaces
    title: String,
    #[command(flatten)]
    limit: Limit<FOUND_LIMIT>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Add {
    /// The TVDB ID, from `show find`
    tvdb_id: u32,
    /// The quality profile, by name or ID. Default: the config, else the only one
    #[arg(long, value_name = "NAME|ID")]
    profile: Option<String>,
    /// The root folder. Default: the config, else the only one
    #[arg(long, value_name = "PATH")]
    root: Option<String>,
    /// Which episodes Sonarr looks for
    #[arg(long, value_enum, default_value_t = MonitorChoice::All, value_name = "WHICH", hide_possible_values = false)]
    monitor: MonitorChoice,
    /// Read episode numbers as anime does: counted through all seasons
    #[arg(long)]
    anime: bool,
    /// Do not search for it now
    #[arg(long)]
    no_search: bool,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum MonitorChoice {
    All,
    Future,
    Missing,
    FirstSeason,
    LastSeason,
    Pilot,
    None,
}

impl MonitorChoice {
    /// The word of Sonarr.
    fn as_app_word(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Future => "future",
            Self::Missing => "missing",
            Self::FirstSeason => "firstSeason",
            Self::LastSeason => "lastSeason",
            Self::Pilot => "pilot",
            Self::None => "none",
        }
    }
}

#[derive(Debug, clap::Args)]
struct Search {
    /// The ID in Sonarr, from `show list`
    id: u32,
    /// The season. 0 holds the specials
    season: Option<u32>,
    /// The number of the episode in the season
    episode: Option<u32>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct List {
    /// Only shows with this text in the title
    title: Option<String>,
    #[command(flatten)]
    limit: Limit<LIST_LIMIT>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Releases {
    /// The ID in Sonarr, from `show list`
    id: u32,
    /// The season. 0 holds the specials
    season: u32,
    /// The number of the episode in the season
    episode: Option<u32>,
    #[command(flatten)]
    limit: Limit<{ releases::DEFAULT_LIMIT }>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Monitor {
    /// The ID in Sonarr, from `show list`
    id: u32,
    /// The season. 0 holds the specials
    season: u32,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Files {
    /// The ID in Sonarr, from `show list`
    id: u32,
    /// Only this season. 0 holds the specials
    season: Option<u32>,
    #[command(flatten)]
    filter: FilterArgs,
    #[command(flatten)]
    limit: Limit<LIST_LIMIT>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Replace {
    /// The ID in Sonarr, from `show list`
    id: u32,
    /// The season. 0 holds the specials
    season: u32,
    /// The number of the episode in the season
    episode: u32,
    /// Delete this file. The ID comes from the same command without --yes
    #[arg(long, value_name = "FILE_ID")]
    yes: Option<u32>,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        ShowCommand::Find(args) => find(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        ShowCommand::Add(args) => add(args, runtime),
        ShowCommand::Search(args) => search(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        ShowCommand::List(args) => show_list(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        ShowCommand::Releases(args) => list_releases(args, runtime),
        ShowCommand::Grab(args) => releases::grab(args, App::Sonarr, runtime),
        ShowCommand::Monitor(args) => monitor(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        ShowCommand::Files(args) => list_files(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        ShowCommand::Replace(args) => {
            replace(args, &connect_arr(APPS, &args.scope, runtime)?.1, runtime)
        }
    }
}

fn find(args: &Find, client: &ArrClient) -> Result<Outcome> {
    let title = args.title.trim();
    if title.is_empty() {
        return Err(Error::usage("The title is empty"));
    }
    let (shows, total) = args.limit.cut(client.find_shows(title)?);
    let items = shows.iter().map(found_item).collect();
    let rows: Vec<Vec<String>> = shows
        .iter()
        .map(|show| {
            let library = if show.id > 0 {
                format!("in library, id={}", show.id)
            } else {
                "-".to_owned()
            };
            vec![
                format!("tvdb={}", show.tvdb_id),
                library,
                show.status.clone().unwrap_or_default(),
                titled(&show.title, show.year),
            ]
        })
        .collect();
    Ok(Outcome::new(
        list(items, total),
        super::rows_text(&rows, total, "No show found"),
    ))
}

fn found_item(show: &Show) -> Value {
    let in_library = show.id > 0;
    let seasons: Vec<u32> = show
        .seasons
        .iter()
        .map(|season| season.season_number)
        .collect();
    json!({
        "tvdb_id": show.tvdb_id,
        "title": show.title,
        "year": super::known_year(show.year),
        "status": show.status,
        "seasons": seasons,
        "in_library": in_library,
        "id": in_library.then_some(show.id),
        "monitored": in_library.then_some(show.monitored),
    })
}

fn add(args: &Add, runtime: &Runtime) -> Result<Outcome> {
    let (service, client) = connect_arr(APPS, &args.scope, runtime)?;
    if let Some(show) = client.show_by_tvdb(args.tvdb_id)? {
        return keep(&client, &show);
    }
    let mut item = client.look_up_show(args.tvdb_id)?;
    let target = client.target(service, args.profile.as_deref(), args.root.as_deref())?;
    // Nothing is monitored, so there is nothing to search for.
    let search = !args.no_search && args.monitor != MonitorChoice::None;
    item["qualityProfileId"] = target.profile.id.into();
    item["rootFolderPath"] = target.root_folder.into();
    item["monitored"] = true.into();
    item["seasonFolder"] = true.into();
    if args.anime {
        item["seriesType"] = "anime".into();
    }
    item["addOptions"] = json!({
        "monitor": args.monitor.as_app_word(),
        "searchForMissingEpisodes": search,
        "searchForCutoffUnmetEpisodes": false,
    });
    match client.add_show(&item, args.tvdb_id)? {
        Addition::Existing(show) => keep(&client, &show),
        Addition::New(show) => Ok(added(
            &client,
            &show,
            Some(&target.profile.name),
            true,
            search,
        )),
    }
}

/// The library has it already.
fn keep(client: &ArrClient, show: &Show) -> Result<Outcome> {
    let profiles = client.quality_profiles()?;
    let profile = profile_name(&profiles, show.quality_profile_id);
    Ok(added(client, show, profile, false, false))
}

fn added(
    client: &ArrClient,
    show: &Show,
    profile: Option<&str>,
    changed: bool,
    search_started: bool,
) -> Outcome {
    let data = json!({
        "service": client.name(),
        "id": show.id,
        "tvdb_id": show.tvdb_id,
        "title": show.title,
        "year": super::known_year(show.year),
        "changed": changed,
        "monitored": show.monitored,
        "series_type": show.series_type,
        "profile": profile,
        "path": show.path,
        "search_started": search_started,
    });
    let text = columns(&[vec![
        if changed { "added" } else { "already there" }.to_owned(),
        format!("id={}", show.id),
        format!("search_started={search_started}"),
        titled(&show.title, show.year),
    ]]);
    Outcome::new(data, text)
}

fn search(args: &Search, client: &ArrClient) -> Result<Outcome> {
    // Sonarr accepts a search for something that it does not have.
    let show = client.show(args.id)?;
    let (command_id, monitored) = match (args.season, args.episode) {
        (Some(season), Some(number)) => {
            let episode = client.episode(&show, season, number)?;
            (client.search_episodes(&[episode.id])?, episode.monitored)
        }
        (Some(number), None) => {
            let season = show.season(number)?;
            (client.search_season(show.id, number)?, season.monitored)
        }
        (None, _) => (client.search_show(show.id)?, show.monitored),
    };
    let data = json!({
        "service": client.name(),
        "id": show.id,
        "title": show.title,
        "season": args.season,
        "episode": args.episode,
        "monitored": monitored,
        "changed": true,
        "command_id": command_id,
    });
    let mut text = format!("search started  {}", titled(&show.title, show.year));
    if !monitored && args.episode.is_none() {
        text.push_str("\n  ! It is not monitored, so Sonarr skips it");
    }
    Ok(Outcome::new(data, text))
}

fn show_list(args: &List, client: &ArrClient) -> Result<Outcome> {
    let mut shows = client.shows()?;
    let profiles = client.quality_profiles()?;
    shows.retain(|show| super::has_text(&show.title, args.title.as_deref()));
    shows.sort_by_cached_key(|show| (show.title.to_lowercase(), show.year));
    let (shows, total) = args.limit.cut(shows);
    let items = shows
        .iter()
        .map(|show| listed_item(show, profile_name(&profiles, show.quality_profile_id)))
        .collect();
    let rows: Vec<Vec<String>> = shows
        .iter()
        .map(|show| {
            let count =
                |value: Option<u64>| value.map_or("-".to_owned(), |value| value.to_string());
            let numbers = show.statistics.as_ref();
            vec![
                format!("id={}", show.id),
                format!(
                    "episodes={}/{}",
                    count(numbers.and_then(|numbers| numbers.episode_file_count)),
                    count(numbers.and_then(|numbers| numbers.episode_count))
                ),
                numbers
                    .and_then(|numbers| numbers.size_on_disk)
                    .map_or("-".to_owned(), human_bytes),
                profile_name(&profiles, show.quality_profile_id)
                    .unwrap_or("-")
                    .to_owned(),
                titled(&show.title, show.year),
            ]
        })
        .collect();
    Ok(Outcome::new(
        list(items, total),
        super::rows_text(&rows, total, "No shows"),
    ))
}

fn listed_item(show: &Show, profile: Option<&str>) -> Value {
    let numbers = show.statistics.as_ref();
    let seasons: Vec<Value> = show
        .seasons
        .iter()
        .map(|season| {
            let numbers = season.statistics.as_ref();
            json!({
                "season": season.season_number,
                "monitored": season.monitored,
                "episodes": numbers.and_then(|numbers| numbers.episode_count),
                "episodes_with_file": numbers.and_then(|numbers| numbers.episode_file_count),
            })
        })
        .collect();
    json!({
        "id": show.id,
        "tvdb_id": show.tvdb_id,
        "title": show.title,
        "year": super::known_year(show.year),
        "status": show.status,
        "series_type": show.series_type,
        "monitored": show.monitored,
        "episodes": numbers.and_then(|numbers| numbers.episode_count),
        "episodes_with_file": numbers.and_then(|numbers| numbers.episode_file_count),
        "size_bytes": numbers.and_then(|numbers| numbers.size_on_disk),
        "profile": profile,
        "path": show.path,
        "seasons": seasons,
    })
}

fn list_releases(args: &Releases, runtime: &Runtime) -> Result<Outcome> {
    let (_, client) = connect_arr(APPS, &args.scope, runtime)?;
    let show = client.show(args.id)?;
    let season = show.season(args.season)?.season_number;
    let target = match args.episode {
        Some(number) => SearchFor::Episode(client.episode(&show, season, number)?.id),
        None => SearchFor::Season {
            show_id: show.id,
            season,
        },
    };
    releases::search(runtime, &client, target, &args.limit, |release, item| {
        item["season"] = release.season().into();
        item["episodes"] = release.episodes().into();
        item["full_season"] = release.full_season.into();
    })
}

fn monitor(args: &Monitor, client: &ArrClient) -> Result<Outcome> {
    let show = client.show(args.id)?;
    let season = show.season(args.season)?;
    let episodes = client.season_episodes(show.id, args.season)?;
    let waiting: Vec<u32> = episodes
        .iter()
        .filter(|episode| !episode.monitored)
        .map(|episode| episode.id)
        .collect();
    let change_show = !show.monitored || !season.monitored;
    if change_show {
        client.monitor_season(show.id, args.season)?;
    }
    let result = if waiting.is_empty() {
        Ok(())
    } else {
        client.monitor_episodes(&waiting)
    };
    // The first change is done. Only a failure of the second one leaves a half.
    if let (Err(error), false) = (&result, change_show) {
        return Err(error.clone());
    }
    let data = json!({
        "service": client.name(),
        "id": show.id,
        "title": show.title,
        "season": args.season,
        "episodes": episodes.len(),
        "changed": change_show || !waiting.is_empty(),
        "problem": super::problem(&result),
    });
    let mut text = format!(
        "monitored  season={}  episodes={}  {}",
        args.season,
        episodes.len(),
        titled(&show.title, show.year)
    );
    let Err(error) = result else {
        return Ok(Outcome::new(data, text));
    };
    text.push('\n');
    text.push_str(&problem_text(&error));
    let partial = Error::new(
        ErrorKind::Partial,
        format!(
            "The season is monitored, but not all its episodes: {}",
            error.message
        ),
    )
    .with_hint("Run the same command again.");
    Ok(Outcome::new(data, text).with_error(partial))
}

fn list_files(args: &Files, client: &ArrClient) -> Result<Outcome> {
    let filter = args.filter.choose(client)?;
    let show = client.show(args.id)?;
    if let Some(season) = args.season {
        show.season(season)?;
    }
    let episodes = client.show_episodes(show.id)?;
    let mut found: Vec<(MediaFile, Vec<u32>)> = client
        .show_files(show.id)?
        .into_iter()
        .filter(|file| args.season.is_none() || file.season_number == args.season)
        .filter(|file| filter.keeps(file))
        .map(|file| {
            let numbers = numbers_of(&episodes, file.id);
            (file, numbers)
        })
        .collect();
    found.sort_by(|(a, first), (b, second)| {
        (a.season_number, first, a.id).cmp(&(b.season_number, second, b.id))
    });
    let (found, total) = args.limit.cut(found);
    let mut items = Vec::new();
    let mut rows = Vec::new();
    for (file, numbers) in &found {
        let mut item = json!({
            "season": file.season_number,
            "episodes": numbers,
            "size_bytes": file.size,
            "path": file.path,
        });
        files::add_facts(&mut item, Some(file));
        items.push(item);
        let [quality, codec, languages] = files::fact_cells(Some(file));
        rows.push(vec![
            format!("file={}", file.id),
            file.season_number
                .map_or_else(|| "-".to_owned(), |season| episode_code(season, numbers)),
            file.size.map_or_else(|| "-".to_owned(), human_bytes),
            quality,
            codec,
            languages,
            file.path.clone().unwrap_or_else(|| "-".to_owned()),
        ]);
    }
    Ok(Outcome::new(
        list(items, total),
        super::rows_text(&rows, total, "No files"),
    ))
}

fn numbers_of(episodes: &[Episode], file_id: u32) -> Vec<u32> {
    let mut numbers: Vec<u32> = episodes
        .iter()
        .filter(|episode| episode.episode_file_id == file_id)
        .map(|episode| episode.episode_number)
        .collect();
    numbers.sort_unstable();
    numbers
}

/// `S01E03`, and `S01E03E04` for a file with two episodes.
fn episode_code(season: u32, numbers: &[u32]) -> String {
    numbers
        .iter()
        .fold(format!("S{season:02}"), |code, number| {
            format!("{code}E{number:02}")
        })
}

fn replace(args: &Replace, client: &ArrClient, runtime: &Runtime<'_>) -> Result<Outcome> {
    let show = client.show(args.id)?;
    let (name, season) = (client.name(), args.season);
    let (wanted, mut same_file) = client.episode_and_season(&show, season, args.episode)?;
    if wanted.episode_file_id == 0 {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!(
                "{} {} has no file, so there is nothing to replace",
                show.title,
                episode_code(season, &[args.episode])
            ),
        )
        .with_hint(format!(
            "Search for it: {}",
            search_command(show.id, season, &[args.episode], name)
        )));
    }
    same_file.retain(|episode| episode.episode_file_id == wanted.episode_file_id);
    let numbers = numbers_of(&same_file, wanted.episode_file_id);
    let ids: Vec<u32> = same_file.iter().map(|episode| episode.id).collect();
    let mut shown = format!(
        "{} {}",
        titled(&show.title, show.year),
        episode_code(season, &numbers)
    );
    if numbers.len() > 1 {
        shown.push_str(". It holds all these episodes, and all are searched again");
    }
    let target = Replacement {
        client,
        kind: FileKind::Episode,
        file: &client.episode_file(wanted.episode_file_id)?,
        extra_files: None,
        release: client.episode_release(show.id, season, wanted.episode_file_id, &ids)?,
        monitored: show.monitored && same_file.iter().all(|episode| episode.monitored),
        item: json!({
            "id": show.id,
            "title": show.title,
            "season": season,
            "episodes": numbers,
        }),
        shown,
        look: format!(
            "mediactl show replace {} {season} {} --service {name}",
            show.id, args.episode
        ),
        search: episode_search(&ids),
        search_command: search_command(show.id, season, &numbers, name),
    };
    files::replace(&target, args.yes, runtime)
}

/// `show search` takes one episode, so several episodes need several commands.
fn search_command(show_id: u32, season: u32, numbers: &[u32], service: &str) -> String {
    let commands: Vec<String> = numbers
        .iter()
        .map(|number| {
            format!("mediactl show search {show_id} {season} {number} --service {service}")
        })
        .collect();
    commands.join(" and ")
}
