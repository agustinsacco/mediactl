use serde_json::{Value, json};

use super::meta::{CHANGED, CommandMeta, Field, Output, Scope, field};
use super::releases::{self, Grab};
use super::{Limit, OneService, titled};
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::library::{Addition, Movie, QualityProfile};
use crate::adapters::arr::releases::SearchFor;
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, Result};
use crate::core::output::{Outcome, columns, human_bytes, list};
use crate::core::runtime::Runtime;

const APPS: &[App] = &[App::Radarr];
const FOUND_LIMIT: usize = 20;
const LIST_LIMIT: usize = 100;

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
        description: "Let Radarr search for a movie and download the best release. The search runs in Radarr: look at `queue` after a minute",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(SEARCHED),
        example: &["12"],
    },
    CommandMeta {
        name: "movie list",
        description: "List the movies of the library, or the ones with this text in the title",
        mutating: false,
        scope: Scope::One(APPS),
        output: Output::List {
            item: LISTED,
            also: &[],
        },
        example: &["bunny"],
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
    field("size_bytes", "integer|null", "The size of its file"),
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
    field("id", "integer", "The ID in Radarr"),
    TITLE,
    CHANGED,
    field(
        "command_id",
        "integer",
        "The search in Radarr. Its state: mediactl api <service> command/<id>",
    ),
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
    /// The ID in Radarr, from `movie list`
    id: u32,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct List {
    /// Only movies with this text in the title
    title: Option<String>,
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

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        MovieCommand::Find(args) => find(args, &connect(&args.scope, runtime)?.1),
        MovieCommand::Add(args) => add(args, runtime),
        MovieCommand::Search(args) => search(args, &connect(&args.scope, runtime)?.1),
        MovieCommand::List(args) => show_list(args, &connect(&args.scope, runtime)?.1),
        MovieCommand::Releases(args) => {
            let (_, client) = connect(&args.scope, runtime)?;
            let movie = client.movie(args.id)?;
            let target = SearchFor::Movie(movie.id);
            releases::search(runtime, &client, target, &args.limit, |_, _| {})
        }
        MovieCommand::Grab(args) => releases::grab(args, App::Radarr, runtime),
    }
}

fn connect<'r>(scope: &OneService, runtime: &'r Runtime) -> Result<(&'r Service, ArrClient)> {
    let service = runtime
        .config()?
        .select_one(APPS, scope.service.as_deref())?;
    Ok((service, ArrClient::new(runtime, service)?))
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
    let (service, client) = connect(&args.scope, runtime)?;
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
    // Radarr accepts a search for an ID that it does not have.
    let movie = client.movie(args.id)?;
    let command_id = client.search_movie(movie.id)?;
    let data = json!({
        "service": client.name(),
        "id": movie.id,
        "title": movie.title,
        "changed": true,
        "command_id": command_id,
    });
    let text = format!("search started  {}", titled(&movie.title, movie.year));
    Ok(Outcome::new(data, text))
}

fn show_list(args: &List, client: &ArrClient) -> Result<Outcome> {
    let mut movies = client.movies()?;
    let profiles = client.quality_profiles()?;
    movies.retain(|movie| super::has_text(&movie.title, args.title.as_deref()));
    movies.sort_by_cached_key(|movie| (movie.title.to_lowercase(), movie.year));
    let (movies, total) = args.limit.cut(movies);
    let items = movies
        .iter()
        .map(|movie| listed_item(movie, profile_name(&profiles, movie)))
        .collect();
    let rows: Vec<Vec<String>> = movies
        .iter()
        .map(|movie| {
            let file = match (movie.has_file(), movie.size_on_disk) {
                (Some(true), Some(size)) => human_bytes(size),
                (Some(true), None) => "has file".to_owned(),
                (Some(false), _) => "no file".to_owned(),
                (None, _) => "-".to_owned(),
            };
            vec![
                format!("id={}", movie.id),
                file,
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

fn listed_item(movie: &Movie, profile: Option<&str>) -> Value {
    json!({
        "id": movie.id,
        "tmdb_id": movie.tmdb_id,
        "title": movie.title,
        "year": super::known_year(movie.year),
        "status": movie.status,
        "monitored": movie.monitored,
        "has_file": movie.has_file(),
        "size_bytes": movie.size_on_disk,
        "profile": profile,
        "path": movie.path,
    })
}

fn profile_name<'p>(profiles: &'p [QualityProfile], movie: &Movie) -> Option<&'p str> {
    super::profile_name(profiles, movie.quality_profile_id)
}
