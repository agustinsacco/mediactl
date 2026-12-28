//! `queue retry`: gives up a bad download and searches for another one.

use serde_json::json;

use super::super::meta::{CHANGED, Field, PROBLEM, field};
use super::super::{OneService, problem_text};
use super::APPS;
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::queue::Download;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, line};
use crate::core::runtime::Runtime;

pub const RETRIED: &[Field] = &[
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

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The ID of the item, from `queue`
    id: u32,
    #[command(flatten)]
    scope: OneService,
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

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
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
    let search_started = super::super::has_changed(search);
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
        "problem": super::super::problem(&problem),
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
