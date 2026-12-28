use serde_json::{Value, json};

use super::meta::{CHANGED, CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::{Limit, ManyServices, OneService, many_list, problem_text};
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::queue::Download;
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, columns, human_seconds, line};
use crate::core::runtime::{Runtime, in_parallel};

const APPS: &[App] = &[App::Radarr, App::Sonarr];
const DEFAULT_LIMIT: usize = 100;

pub const METADATA: &[CommandMeta] = &[
    CommandMeta {
        name: "queue",
        description: "Show what Radarr and Sonarr are downloading, the stuck ones first with the reason. A season pack is one item",
        mutating: false,
        scope: Scope::Many(APPS),
        output: Output::List {
            item: ITEM,
            also: &[super::SERVICES],
        },
        example: &["--service", "sonarr"],
    },
    CommandMeta {
        name: "queue retry",
        description: "Give up a bad download: delete it from the download client with its data, block this release, and search for another one",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(RETRIED),
        example: &["1711814105", "--service", "sonarr"],
    },
];

const ITEM: &[Field] = &[
    field("service", "string", "The name in the config"),
    field(
        "id",
        "integer",
        "What `queue retry` takes, together with the service",
    ),
    field("title", "string|null", "The name of the release"),
    field(
        "media_id",
        "integer|null",
        "The ID of the movie or the show. null when the app can't tell what it is",
    ),
    field(
        "season",
        "integer|null",
        "null for a movie, and for a pack of several seasons",
    ),
    field(
        "episodes",
        "array",
        "The episode numbers. Empty for a movie, or when the app does not tell",
    ),
    field(
        "status",
        "string|null",
        "The app's word for the download, for example downloading, completed or paused",
    ),
    field(
        "state",
        "string|null",
        "The app's word for its own part, for example downloading or importPending",
    ),
    field(
        "health",
        "string|null",
        "The app's word: ok, warning or error",
    ),
    field(
        "messages",
        "array",
        "Why it is stuck, in the words of the app",
    ),
    field("progress", "number|null", "From 0 to 1"),
    field("size_bytes", "integer|null", "The size"),
    field("left_bytes", "integer|null", "What is still to download"),
    field(
        "eta_seconds",
        "integer|null",
        "null when the app can't tell",
    ),
    field("added_at", "string|null", "When the download started"),
    field("quality", "string|null", "The quality of the release"),
    field("protocol", "string|null", "torrent or usenet"),
    field("client", "string|null", "The download client"),
    field("indexer", "string|null", "Where it was found"),
];

const RETRIED: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("id", "integer", "The ID that was given"),
    field(
        "title",
        "string|null",
        "The name of the release that was given up",
    ),
    CHANGED,
    field(
        "removed",
        "boolean",
        "Whether it is gone from the queue and the download client",
    ),
    field(
        "blocklisted",
        "boolean|null",
        "Whether the app will not take this release again. null when that could not be read",
    ),
    field(
        "search_started",
        "boolean|null",
        "Whether the app searches for another one. null when that is not known",
    ),
    PROBLEM,
];

/// The download queues, and a new try for a bad download
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: Option<QueueCommand>,
    #[command(flatten)]
    limit: Limit<DEFAULT_LIMIT>,
    #[command(flatten)]
    scope: ManyServices,
}

#[derive(Debug, clap::Subcommand)]
enum QueueCommand {
    Retry(Retry),
}

#[derive(Debug, clap::Args)]
struct Retry {
    /// The ID of the item, from `queue`
    id: u32,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        // Ignoring them could remove a download of another service.
        Some(_) if args.limit.limit != DEFAULT_LIMIT || !args.scope.services.is_empty() => {
            Err(Error::usage("The options must come after retry")
                .with_hint("Example: mediactl queue retry 12 --service radarr"))
        }
        Some(QueueCommand::Retry(args)) => retry(args, runtime),
        None => show(args, runtime),
    }
}

fn show(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let services = runtime.config()?.select_many(APPS, &args.scope.services)?;
    let results = in_parallel(&services, |service| {
        ArrClient::new(runtime, service)?.queue()
    });
    let mut downloads: Vec<(&Service, &Download)> = services
        .iter()
        .zip(&results)
        .flat_map(|(service, result)| {
            let downloads = result.as_ref().map_or(&[][..], Vec::as_slice);
            downloads.iter().map(|download| (*service, download))
        })
        .collect();
    // The limit must not hide what needs attention.
    downloads.sort_by_key(|(_, download)| !download.is_stuck());
    let (downloads, total) = args.limit.cut(downloads);
    let items = downloads
        .iter()
        .map(|(service, download)| item(service, download))
        .collect();
    let data = many_list(&services, &results, items, total)?;
    let mut text = queue_text(&downloads, total);
    text.push_str(&super::failed_services_text(&services, &results));
    Ok(Outcome::new(data, text))
}

fn item(service: &Service, download: &Download) -> Value {
    json!({
        "service": service.name,
        "id": download.id,
        "title": download.title,
        "media_id": download.movie_id.or(download.show_id),
        "season": download.season,
        "episodes": download.episodes,
        "status": download.status,
        "state": download.state,
        "health": download.health,
        "messages": download.messages,
        "progress": download.progress(),
        "size_bytes": download.size_bytes,
        "left_bytes": download.left_bytes,
        "eta_seconds": download.eta_seconds,
        "added_at": download.added_at,
        "quality": download.quality,
        "protocol": download.protocol,
        "client": download.client,
        "indexer": download.indexer,
    })
}

fn queue_text(downloads: &[(&Service, &Download)], total: usize) -> String {
    let rows: Vec<Vec<String>> = downloads
        .iter()
        .map(|(service, download)| {
            vec![
                service.name.clone(),
                format!("id={}", download.id),
                download
                    .state
                    .as_deref()
                    .or(download.status.as_deref())
                    .unwrap_or("-")
                    .to_owned(),
                super::percent(download.progress()),
                format!(
                    "eta={}",
                    download.eta_seconds.map_or("-".to_owned(), human_seconds)
                ),
                download.title.clone().unwrap_or_else(|| "-".to_owned()),
            ]
        })
        .collect();
    // Each row is one line, so the messages find their place below it.
    let aligned = columns(&rows);
    let mut lines: Vec<String> = Vec::new();
    for (row, (_, download)) in aligned.lines().zip(downloads) {
        lines.push(row.to_owned());
        lines.extend(
            download
                .messages
                .iter()
                .map(|text| format!("  ! {}", line(text))),
        );
    }
    match (downloads.len(), total) {
        (_, 0) => "Nothing in the queue".to_owned(),
        (shown, total) if shown < total => {
            format!(
                "{}\n{shown} of {total}. Add --limit for more",
                lines.join("\n")
            )
        }
        _ => lines.join("\n"),
    }
}

/// What the app searches for after the removal.
enum NextSearch {
    Movie(u32),
    Season {
        show_id: u32,
        season: u32,
    },
    Episodes {
        show_id: u32,
        ids: Vec<u32>,
        season: Option<u32>,
        /// The number of the episode, when it is only one.
        episode: Option<u32>,
    },
}

impl NextSearch {
    /// Everything that can be read is read before the removal, so less can go wrong after it.
    fn plan(client: &ArrClient, download: &Download) -> Result<Self> {
        if let Some(movie) = download.movie_id {
            return Ok(Self::Movie(movie));
        }
        let Some(show_id) = download
            .show_id
            .filter(|_| !download.episode_ids.is_empty())
        else {
            return Err(Error::new(
                ErrorKind::NotFound,
                "The app does not know what this download is for, so it can't search for another one",
            )
            .with_hint("Nothing was changed. Remove or import it in the app itself."));
        };
        // A search for single episodes does not find a season pack.
        if let (Some(season), true) = (download.season, download.episode_ids.len() > 1)
            && client.season_episodes(show_id, season)?.len() == download.episode_ids.len()
        {
            return Ok(Self::Season { show_id, season });
        }
        Ok(Self::Episodes {
            show_id,
            ids: download.episode_ids.clone(),
            season: download.season,
            episode: match (&download.episode_ids[..], &download.episodes[..]) {
                ([_], [episode]) => Some(*episode),
                _ => None,
            },
        })
    }

    fn start(&self, client: &ArrClient) -> Result<u32> {
        match self {
            Self::Movie(id) => client.search_movie(*id),
            Self::Season { show_id, season } => client.search_season(*show_id, *season),
            Self::Episodes { ids, .. } => client.search_episodes(ids),
        }
    }

    /// The command for the same by hand. It takes one episode, so for several ones it names their season.
    fn command(&self, service: &str) -> String {
        match self {
            Self::Movie(id) => format!("mediactl movie search {id} --service {service}"),
            Self::Season { show_id, season } => {
                format!("mediactl show search {show_id} {season} --service {service}")
            }
            Self::Episodes {
                show_id,
                season,
                episode,
                ..
            } => {
                let place = match (season, episode) {
                    (Some(season), Some(episode)) => format!("{show_id} {season} {episode}"),
                    (Some(season), None) => format!("{show_id} {season}"),
                    (None, _) => show_id.to_string(),
                };
                format!("mediactl show search {place} --service {service}")
            }
        }
    }
}

fn retry(args: &Retry, runtime: &Runtime) -> Result<Outcome> {
    let service = runtime
        .config()?
        .select_one(APPS, args.scope.service.as_deref())?;
    let client = ArrClient::new(runtime, service)?;
    let gone = || {
        Error::new(
            ErrorKind::NotFound,
            format!("The queue of {} has no item {}", service.name, args.id),
        )
        .with_hint(format!(
            "Look it up: mediactl queue --service {}",
            service.name
        ))
    };
    let download = client
        .queue()?
        .into_iter()
        .find(|download| download.ids.contains(&args.id))
        .ok_or_else(gone)?;
    let next = NextSearch::plan(&client, &download)?;
    let newest = |client: &ArrClient| -> Result<u32> {
        let entries = client.newest_blocked()?;
        Ok(entries.iter().map(|entry| entry.id).max().unwrap_or(0))
    };
    let before = newest(&client)?;

    client
        .remove_and_block(args.id)
        .map_err(|error| match error.kind {
            ErrorKind::NotFound => gone(),
            // The app was told not to search by itself, so nobody does when the removal worked.
            ErrorKind::UnknownOutcome => error.with_hint(format!(
                "Look before you try again: mediactl queue --service {}, and if item {} is gone, start the search: {}",
                service.name,
                args.id,
                next.command(&service.name)
            )),
            _ => error,
        })?;
    // The app blocks only what it grabbed itself, and does not say so in its answer.
    let blocked = client.newest_blocked().map(|entries| {
        entries
            .iter()
            .any(|entry| entry.id > before && entry.is_for(&download))
    });
    let search = next.start(&client);
    Ok(retried(
        service, args.id, &download, &blocked, &search, &next,
    ))
}

fn retried(
    service: &Service,
    id: u32,
    download: &Download,
    blocked: &Result<bool>,
    search: &Result<u32>,
    next: &NextSearch,
) -> Outcome {
    let search_started = match search {
        Ok(_) => Some(true),
        Err(error) if error.kind == ErrorKind::UnknownOutcome => None,
        Err(_) => Some(false),
    };
    let problem = match (search, blocked) {
        (Err(error), _) if error.kind == ErrorKind::UnknownOutcome => Err(error.clone()),
        (Err(error), _) => Err(error
            .clone()
            .with_hint(format!("Start the search: {}", next.command(&service.name)))),
        (_, Err(error)) => Err(error.clone()),
        (Ok(_), Ok(false)) => Err(Error::new(
            ErrorKind::BadResponse,
            format!(
                "{} did not block the release, so it can find the same one again",
                service.name
            ),
        )
        .with_hint(format!(
            "Watch what comes: mediactl queue --service {}",
            service.name
        ))),
        (Ok(_), Ok(true)) => Ok(()),
    };
    let data = json!({
        "service": service.name,
        "id": id,
        "title": download.title,
        "changed": true,
        "removed": true,
        "blocklisted": blocked.as_ref().ok(),
        "search_started": search_started,
        "problem": super::problem(&problem),
    });
    let shown = |known: Option<bool>| known.map_or("unknown".to_owned(), |yes| yes.to_string());
    let text = format!(
        "removed=true  blocklisted={}  search_started={}  {}",
        shown(blocked.as_ref().ok().copied()),
        shown(search_started),
        line(download.title.as_deref().unwrap_or("-"))
    );
    let Err(error) = problem else {
        return Outcome::new(data, text);
    };
    let partial = Error {
        kind: ErrorKind::Partial,
        message: format!(
            "The download was removed, but not everything after it worked: {}",
            error.message
        ),
        hint: error.hint.clone(),
    };
    Outcome::new(data, format!("{text}\n{}", problem_text(&error))).with_error(partial)
}
