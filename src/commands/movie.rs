use serde_json::{Value, json};

use super::files::{self, FilterArgs, Replacement};
use super::meta::{CHANGED, CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::releases::{self, Grab};
use super::{Limit, OneService, connect_arr, titled};
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::files::{FileFilter, FileKind};
use crate::adapters::arr::library::{Addition, Movie, QualityProfile, movie_search};
use crate::adapters::arr::releases::SearchFor;
use crate::core::app::App;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, columns, human_bytes, list};
use crate::core::runtime::Runtime;

const APPS: &[App] = &[App::Radarr];
const FOUND_LIMIT: usize = 20;
const LIST_LIMIT: usize = 100;
/// Each movie costs a few requests to every indexer, and public ones block who asks too much.
const MOST_SEARCHES: usize = 20;

pub const METADATA: &[CommandMeta] = &[
    CommandMeta {
        name: "movie find",
        description: "Look up a movie by title. Shows the TMDB ID for `movie add`, and whether the library has it",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: FOUND,
            also: &[],
        },
        example: &["big buck bunny"],
    },
    CommandMeta {
        name: "movie add",
        description: "Add a movie to Radarr, monitored, and search for it. A movie that is there already stays as it is, and is searched again when it has no file",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(ADDED),
        example: &["10378", "--profile", "HD-1080p"],
    },
    CommandMeta {
        name: "movie search",
        description: "Let Radarr search for up to 20 movies, one after the other, and download the best release of each. The search runs in Radarr: look at `queue` after a minute",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(SEARCHED),
        example: &["12", "15"],
    },
    CommandMeta {
        name: "movie list",
        description: "List the movies of the library with the facts of their files. The filters find bad sources, wrong languages and large files, and all of them must fit",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: LISTED,
            also: &[],
        },
        example: &["--quality", "CAM", "--quality", "TELESYNC"],
    },
    CommandMeta {
        name: "movie releases",
        description: "Ask all indexers for releases of a movie, accepted ones first. Downloads nothing. Can take 3 minutes",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: &[
                releases::REF,
                releases::TITLE,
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
        example: &["12"],
    },
    CommandMeta {
        name: "movie grab",
        description: "Download exactly one release, by its ref from `movie releases`. The ref works for 30 minutes",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(releases::GRABBED),
        example: &["0123456789ab"],
    },
    CommandMeta {
        name: "movie replace",
        description: "Delete the file of one movie, block its release and search for another one. Without --yes it changes nothing: it shows the file and ends with exit code 11. To keep the old file until a better one is there, use `movie releases` and `movie grab`",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(REPLACED),
        example: &["12", "--yes", "345"],
    },
];

const SERVICE: Field = field("service", "string", "The name in the config");
const TMDB_ID: Field = field("tmdb_id", "integer", "What `movie add` takes");
const TITLE: Field = field("title", "string", "The title");
const YEAR: Field = field("year", "integer|null", "The year of the release");
const HAS_FILE: Field = field(
    "has_file",
    "boolean|null",
    "Whether it is downloaded. null when the app did not tell",
);
const STATUS: Field = field(
    "status",
    "string|null",
    "The app's word, for example announced, inCinemas or released",
);

const FOUND: &[Field] = &[
    TMDB_ID,
    TITLE,
    YEAR,
    STATUS,
    field("in_library", "boolean", "Whether Radarr has it"),
    field("id", "integer|null", "The ID in Radarr, when it has it"),
    field(
        "monitored",
        "boolean|null",
        "null when it is not in the library",
    ),
    field(
        "has_file",
        "boolean|null",
        "Whether it is downloaded. null when it is not in the library",
    ),
];

const LISTED: &[Field] = &[
    field("id", "integer", "What the other movie commands take"),
    field("tmdb_id", "integer", "The TMDB ID"),
    TITLE,
    YEAR,
    STATUS,
    field("monitored", "boolean", "Whether Radarr looks for it"),
    HAS_FILE,
    field(
        "size_bytes",
        "integer|null",
        "The size of all files that Radarr knows for it",
    ),
    files::FILE_ID,
    field(
        "file_size_bytes",
        "integer|null",
        "The size of the file that Radarr uses. --larger-than looks at this one",
    ),
    files::QUALITY,
    files::LANGUAGES,
    files::VIDEO_CODEC,
    files::RESOLUTION,
    files::CUTOFF_MET,
    field("profile", "string|null", "The quality profile"),
    field("path", "string|null", "Its folder, as Radarr sees it"),
];

const ADDED: &[Field] = &[
    SERVICE,
    field("id", "integer", "What the other movie commands take"),
    field("tmdb_id", "integer", "The TMDB ID"),
    TITLE,
    YEAR,
    field(
        "changed",
        "boolean",
        "Whether this run added it. false when it was there already",
    ),
    field("monitored", "boolean", "Whether Radarr looks for it"),
    HAS_FILE,
    field("profile", "string|null", "The quality profile"),
    field("path", "string|null", "Its folder, as Radarr sees it"),
    field(
        "search_started",
        "boolean",
        "Whether Radarr was told to search",
    ),
];

const SEARCHED: &[Field] = &[
    SERVICE,
    field(
        "id",
        "integer|null",
        "The ID in Radarr. null for several movies",
    ),
    field("title", "string|null", "The title. null for several movies"),
    CHANGED,
    field(
        "command_id",
        "integer",
        "The search in Radarr, one for all movies. Its state: mediactl api <service> command/<id>",
    ),
    field(
        "movies",
        "array",
        "Each movie of the search, with id, title and changed",
    ),
];

const REPLACED: &[Field] = &[
    SERVICE,
    field("id", "integer", "The ID of the movie in Radarr"),
    TITLE,
    YEAR,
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

/// Find, add, search and download movies with Radarr
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: MovieCommand,
}

#[derive(Debug, clap::Subcommand)]
enum MovieCommand {
    Find(Find),
    Add(Add),
    Search(Search),
    List(List),
    Releases(Releases),
    Grab(Grab),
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
    /// The TMDB ID, from `movie find`
    tmdb_id: u32,
    /// The quality profile, by name or ID. Default: the config, else the only one
    #[arg(long, value_name = "NAME|ID")]
    profile: Option<String>,
    /// The root folder. Default: the config, else the only one
    #[arg(long, value_name = "PATH")]
    root: Option<String>,
    /// Do not search for it now
    #[arg(long)]
    no_search: bool,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Search {
    /// The IDs in Radarr, from `movie list`. At most 20
    #[arg(required = true, value_name = "ID")]
    ids: Vec<u32>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct List {
    /// Only movies with this text in the title
    title: Option<String>,
    #[command(flatten)]
    filter: FilterArgs,
    #[command(flatten)]
    limit: Limit<LIST_LIMIT>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Releases {
    /// The ID in Radarr, from `movie list`
    id: u32,
    #[command(flatten)]
    limit: Limit<{ releases::DEFAULT_LIMIT }>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct Replace {
    /// The ID in Radarr, from `movie list`
    id: u32,
    /// Delete this file. The ID comes from the same command without --yes
    #[arg(long, value_name = "FILE_ID")]
    yes: Option<u32>,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        MovieCommand::Find(args) => find(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        MovieCommand::Add(args) => add(args, runtime),
        MovieCommand::Search(args) => search(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        MovieCommand::List(args) => show_list(args, &connect_arr(APPS, &args.scope, runtime)?.1),
        MovieCommand::Releases(args) => {
            let (_, client) = connect_arr(APPS, &args.scope, runtime)?;
            let movie = client.movie(args.id)?;
            let target = SearchFor::Movie(movie.id);
            releases::search(runtime, &client, target, &args.limit, |_, _| {})
        }
        MovieCommand::Grab(args) => releases::grab(args, App::Radarr, runtime),
        MovieCommand::Replace(args) => {
            replace(args, &connect_arr(APPS, &args.scope, runtime)?.1, runtime)
        }
    }
}

fn find(args: &Find, client: &ArrClient) -> Result<Outcome> {
    let title = args.title.trim();
    if title.is_empty() {
        return Err(Error::usage("The title is empty"));
    }
    let (movies, total) = args.limit.cut(client.find_movies(title)?);
    let items = movies.iter().map(found_item).collect();
    let rows: Vec<Vec<String>> = movies
        .iter()
        .map(|movie| {
            let library = if movie.id > 0 {
                format!("in library, id={}", movie.id)
            } else {
                "-".to_owned()
            };
            vec![
                format!("tmdb={}", movie.tmdb_id),
                library,
                titled(&movie.title, movie.year),
            ]
        })
        .collect();
    Ok(Outcome::new(
        list(items, total),
        super::rows_text(&rows, total, "No movie found"),
    ))
}

fn found_item(movie: &Movie) -> Value {
    let in_library = movie.id > 0;
    json!({
        "tmdb_id": movie.tmdb_id,
        "title": movie.title,
        "year": super::known_year(movie.year),
        "status": movie.status,
        "in_library": in_library,
        "id": in_library.then_some(movie.id),
        "monitored": in_library.then_some(movie.monitored),
        "has_file": movie.has_file().filter(|_| in_library),
    })
}

fn add(args: &Add, runtime: &Runtime) -> Result<Outcome> {
    let (service, client) = connect_arr(APPS, &args.scope, runtime)?;
    if let Some(movie) = client.movie_by_tmdb(args.tmdb_id)? {
        return keep(args, &client, &movie);
    }
    let mut item = client.look_up_movie(args.tmdb_id)?;
    let target = client.target(service, args.profile.as_deref(), args.root.as_deref())?;
    item["qualityProfileId"] = target.profile.id.into();
    item["rootFolderPath"] = target.root_folder.into();
    item["monitored"] = true.into();
    item["minimumAvailability"] = "released".into();
    item["addOptions"] = json!({ "searchForMovie": !args.no_search });
    match client.add_movie(&item, args.tmdb_id)? {
        Addition::Existing(movie) => keep(args, &client, &movie),
        Addition::New(movie) => Ok(added(
            &client,
            &movie,
            Some(&target.profile.name),
            true,
            !args.no_search,
        )),
    }
}

/// The library has it already. Only a movie without a file is searched again.
fn keep(args: &Add, client: &ArrClient, movie: &Movie) -> Result<Outcome> {
    let profiles = client.quality_profiles()?;
    let search = !args.no_search && movie.has_file() == Some(false);
    if search {
        client.search_movie(movie.id)?;
    }
    let profile = profile_name(&profiles, movie);
    Ok(added(client, movie, profile, false, search))
}

fn added(
    client: &ArrClient,
    movie: &Movie,
    profile: Option<&str>,
    changed: bool,
    search_started: bool,
) -> Outcome {
    let data = json!({
        "service": client.name(),
        "id": movie.id,
        "tmdb_id": movie.tmdb_id,
        "title": movie.title,
        "year": super::known_year(movie.year),
        "changed": changed,
        "monitored": movie.monitored,
        "has_file": movie.has_file(),
        "profile": profile,
        "path": movie.path,
        "search_started": search_started,
    });
    let text = columns(&[vec![
        if changed { "added" } else { "already there" }.to_owned(),
        format!("id={}", movie.id),
        format!("search_started={search_started}"),
        titled(&movie.title, movie.year),
    ]]);
    Outcome::new(data, text)
}

fn search(args: &Search, client: &ArrClient) -> Result<Outcome> {
    let mut ids: Vec<u32> = Vec::new();
    for id in &args.ids {
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    if ids.len() > MOST_SEARCHES {
        return Err(Error::usage(format!(
            "{} movies are too many for one search, the most is {MOST_SEARCHES}. Nothing was started",
            ids.len()
        ))
        .with_hint("Each movie is several requests to every indexer. Search for the next ones when `mediactl queue` shows the result of these."));
    }
    // Radarr accepts a search for an ID that it does not have.
    let mut movies = Vec::new();
    let mut unknown = Vec::new();
    for id in &ids {
        match client.movie(*id) {
            Ok(movie) => movies.push(movie),
            Err(error) if error.kind == ErrorKind::NotFound && ids.len() > 1 => {
                unknown.push(id.to_string());
            }
            Err(error) => return Err(error),
        }
    }
    if !unknown.is_empty() {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!(
                "{} has no movie {}. Nothing was started",
                client.name(),
                unknown.join(", ")
            ),
        )
        .with_hint("Look it up: mediactl movie list"));
    }
    let command_id = client.search_movies(&ids)?;
    let only = match movies.as_slice() {
        [movie] => Some(movie),
        _ => None,
    };
    let data = json!({
        "service": client.name(),
        "id": only.map(|movie| movie.id),
        "title": only.map(|movie| &movie.title),
        "changed": true,
        "command_id": command_id,
        "movies": movies
            .iter()
            .map(|movie| json!({ "id": movie.id, "title": movie.title, "changed": true }))
            .collect::<Vec<_>>(),
    });
    let lines: Vec<String> = movies
        .iter()
        .map(|movie| format!("search started  {}", titled(&movie.title, movie.year)))
        .collect();
    Ok(Outcome::new(data, lines.join("\n")))
}

fn replace(args: &Replace, client: &ArrClient, runtime: &Runtime<'_>) -> Result<Outcome> {
    let movie = client.movie(args.id)?;
    let name = client.name();
    let search_command = format!("mediactl movie search {} --service {name}", movie.id);
    let Some(file) = &movie.file else {
        return Err(if movie.has_file() == Some(true) {
            Error::new(
                ErrorKind::BadResponse,
                format!("{name} says that {} has a file, but not which", movie.title),
            )
        } else {
            Error::new(
                ErrorKind::NotFound,
                format!(
                    "{} has no file, so there is nothing to replace",
                    movie.title
                ),
            )
            .with_hint(format!("Search for it: {search_command}"))
        });
    };
    let target = Replacement {
        client,
        kind: FileKind::Movie,
        file,
        extra_files: Some(client.extra_files(movie.id, file.id)?),
        release: client.movie_release(movie.id, file.id)?,
        monitored: movie.monitored,
        item: json!({
            "id": movie.id,
            "title": movie.title,
            "year": super::known_year(movie.year),
        }),
        shown: titled(&movie.title, movie.year),
        look: format!("mediactl movie replace {} --service {name}", movie.id),
        search: movie_search(&[movie.id]),
        search_command,
    };
    files::replace(&target, args.yes, runtime)
}

fn show_list(args: &List, client: &ArrClient) -> Result<Outcome> {
    let filter = args.filter.choose(client)?;
    let mut movies = client.movies()?;
    let profiles = client.quality_profiles()?;
    movies.retain(|movie| {
        super::has_text(&movie.title, args.title.as_deref()) && is_kept(&filter, movie)
    });
    movies.sort_by_cached_key(|movie| (movie.title.to_lowercase(), movie.year));
    let (movies, total) = args.limit.cut(movies);
    let items = movies
        .iter()
        .map(|movie| listed_item(movie, profile_name(&profiles, movie)))
        .collect();
    let rows: Vec<Vec<String>> = movies
        .iter()
        .map(|movie| {
            let size = movie.file.as_ref().and_then(|file| file.size);
            let shown_size = match (movie.has_file(), size.or(movie.size_on_disk)) {
                (Some(true), Some(size)) => human_bytes(size),
                (Some(true), None) => "has file".to_owned(),
                (Some(false), _) => "no file".to_owned(),
                (None, _) => "-".to_owned(),
            };
            let [quality, codec, languages] = files::fact_cells(movie.file.as_ref());
            vec![
                format!("id={}", movie.id),
                shown_size,
                quality,
                codec,
                languages,
                profile_name(&profiles, movie).unwrap_or("-").to_owned(),
                titled(&movie.title, movie.year),
            ]
        })
        .collect();
    Ok(Outcome::new(
        list(items, total),
        super::rows_text(&rows, total, "No movies"),
    ))
}

/// A filter is about files, so it leaves out a movie without one.
fn is_kept(filter: &FileFilter, movie: &Movie) -> bool {
    filter.is_empty()
        || match &movie.file {
            Some(file) => filter.keeps(file),
            None => movie.has_file() != Some(false),
        }
}

fn listed_item(movie: &Movie, profile: Option<&str>) -> Value {
    let mut item = json!({
        "id": movie.id,
        "tmdb_id": movie.tmdb_id,
        "title": movie.title,
        "year": super::known_year(movie.year),
        "status": movie.status,
        "monitored": movie.monitored,
        "has_file": movie.has_file(),
        "size_bytes": movie.size_on_disk,
        "file_size_bytes": movie.file.as_ref().and_then(|file| file.size),
        "profile": profile,
        "path": movie.path,
    });
    files::add_facts(&mut item, movie.file.as_ref());
    item
}

fn profile_name<'p>(profiles: &'p [QualityProfile], movie: &Movie) -> Option<&'p str> {
    super::profile_name(profiles, movie.quality_profile_id)
}
