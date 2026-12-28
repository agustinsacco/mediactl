mod activity;
mod import;
mod retry;
mod wait;

use serde_json::{Map, Value, json};

use self::activity::{Activity, Doing, Torrents};
use super::meta::{CommandMeta, Field, Output, Scope, field};
use super::{Limit, ManyServices, many_list};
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
        description: "Show what Radarr and Sonarr are downloading, and what really happens to it. The stuck and stalled ones come first, with the reason. It asks the Transmission in the config too. A season pack is one item",
        mutating: false,
        scope: Scope::Many(APPS),
        output: Output::List {
            item: ITEM,
            also: &[
                field(
                    "summary",
                    "object",
                    "The number of downloads for each activity, over the whole queue and not only the items here",
                ),
                super::SERVICES,
            ],
        },
        example: &["--service", "sonarr"],
    },
    CommandMeta {
        name: "queue retry",
        description: "Give up a bad download: delete it from the download client with its data, block this release, and search for another one",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(retry::RETRIED),
        example: &["1711814105", "--service", "sonarr"],
    },
    CommandMeta {
        name: "queue import",
        description: "Import a finished download that the app does not import by itself. Without --yes it shows each file with its target, changes nothing, and exits 11. Torrents go on seeding: the app copies or links the files",
        mutating: true,
        scope: Scope::One(APPS),
        output: Output::Object(import::IMPORTED),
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
        "activity",
        "string",
        "What really happens. waiting: for a slot of the download client, a delay or a check. stalled: Transmission tries, but got no data for stalled_after_seconds (24 hours). import_blocked: it is downloaded, and the app can't import it alone",
    )
    .one_of(Activity::NAMES),
    field(
        "activity_reason",
        "string|null",
        "Why. It also says when nobody could check whether the download is stalled, and why progress is null",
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
    field(
        "progress",
        "number|null",
        "From 0 to 1. null while the size is not known, mostly for a torrent without metadata",
    ),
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
    Retry(retry::Args),
    Import(import::Args),
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        // Ignoring them could remove a download of another service.
        Some(command) if args.limit.limit != DEFAULT_LIMIT || !args.scope.services.is_empty() => {
            let name = match command {
                QueueCommand::Retry(_) => "retry",
                QueueCommand::Import(_) => "import",
            };
            Err(
                Error::usage(format!("The options must come after {name}")).with_hint(format!(
                    "Example: mediactl queue {name} 12 --service radarr"
                )),
            )
        }
        Some(QueueCommand::Retry(args)) => retry::run(args, runtime),
        Some(QueueCommand::Import(args)) => import::run(args, runtime),
        None => show(args, runtime),
    }
}

/// The download with this item. Any item of a season pack names it.
fn find(client: &ArrClient, id: u32) -> Result<Download> {
    client
        .queue()?
        .into_iter()
        .find(|download| download.ids.contains(&id))
        .ok_or_else(|| gone(client, id))
}

fn gone(client: &ArrClient, id: u32) -> Error {
    Error::new(
        ErrorKind::NotFound,
        format!("The queue of {} has no item {id}", client.name()),
    )
    .with_hint(format!(
        "Look it up: mediactl queue --service {}",
        client.name()
    ))
}

fn show(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let services = runtime.config()?.select_many(APPS, &args.scope.services)?;
    let results = in_parallel(&services, |service| {
        ArrClient::new(runtime, service)?.queue()
    });
    let downloads = || {
        services.iter().zip(&results).flat_map(|(service, result)| {
            let downloads = result.as_ref().map_or(&[][..], Vec::as_slice);
            downloads.iter().map(|download| (*service, download))
        })
    };
    let clients = if downloads().any(|(_, download)| activity::needs_torrent(download)) {
        let all = runtime.config()?.services();
        all.filter(|service| service.app == App::Transmission)
            .collect()
    } else {
        Vec::new()
    };
    let torrents = Torrents::read(runtime, clients);
    let mut rows: Vec<Row> = downloads()
        .map(|(service, download)| Row {
            service,
            download,
            doing: activity::of(download, &torrents),
        })
        .collect();
    let counts = Activity::ALL.map(|activity| {
        let same = rows.iter().filter(|row| row.doing.activity == activity);
        (activity.as_str(), same.count())
    });
    // The limit must not hide what needs attention.
    rows.sort_by_key(|row| !(row.download.is_stuck() || row.doing.activity.needs_attention()));
    let (rows, total) = args.limit.cut(rows);
    let mut data = many_list(&services, &results, rows.iter().map(item).collect(), total)?;
    data["summary"] = counts
        .iter()
        .map(|(name, count)| ((*name).to_owned(), json!(count)))
        .collect::<Map<_, _>>()
        .into();
    // A Transmission that can't be read hides no download, but what it knows is missing.
    if let Some(asked) = data["services"].as_array_mut() {
        let clients = torrents.services.iter().zip(&torrents.results);
        asked.extend(clients.map(|(service, result)| super::service_entry(service, result)));
    }
    let mut text = queue_text(&rows, &counts, total);
    text.push_str(&super::failed_services_text(&services, &results));
    text.push_str(&super::failed_services_text(
        &torrents.services,
        &torrents.results,
    ));
    Ok(Outcome::new(data, text))
}

struct Row<'r> {
    service: &'r Service,
    download: &'r Download,
    doing: Doing,
}

fn item(row: &Row) -> Value {
    let (service, download) = (row.service, row.download);
    json!({
        "service": service.name,
        "id": download.id,
        "title": download.title,
        "media_id": download.movie_id.or(download.show_id),
        "season": download.season,
        "episodes": download.episodes,
        "status": download.status,
        "state": download.state,
        "activity": row.doing.activity.as_str(),
        "activity_reason": row.doing.reason,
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

fn queue_text(rows: &[Row], counts: &[(&str, usize)], total: usize) -> String {
    if total == 0 {
        return "Nothing in the queue".to_owned();
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            let download = row.download;
            vec![
                row.service.name.clone(),
                format!("id={}", download.id),
                row.doing.activity.as_str().to_owned(),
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
    let aligned = columns(&cells);
    let mut lines: Vec<String> = Vec::new();
    for (shown, row) in aligned.lines().zip(rows) {
        lines.push(shown.to_owned());
        // The messages of the app are the reason of the others.
        let is_wanted = matches!(
            row.doing.activity,
            Activity::Stalled | Activity::Paused | Activity::Unknown
        ) || row.download.progress().is_none();
        let reason = row.doing.reason.as_ref().filter(|_| is_wanted);
        let texts = reason.into_iter().chain(&row.download.messages);
        lines.extend(texts.map(|text| format!("  ! {}", line(text))));
    }
    let summary: Vec<String> = counts
        .iter()
        .filter(|(_, count)| *count > 0)
        .map(|(name, count)| format!("{count} {name}"))
        .collect();
    lines.push(summary.join(", "));
    if rows.len() < total {
        lines.push(format!("{} of {total}. Add --limit for more", rows.len()));
    }
    lines.join("\n")
}
