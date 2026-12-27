use clap::builder::PossibleValuesParser;
use serde_json::{Value, json};

use super::meta::{CommandMeta, Field, Output, Scope, field};
use super::{Limit, ManyServices, many_list};
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::history::{Event, TYPE_NAMES};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::output::{Outcome, line};
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::time::parse_since;

const APPS: &[App] = &[App::Radarr, App::Sonarr];
const DEFAULT_LIMIT: usize = 50;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "history",
    description: "Show what Radarr and Sonarr did: downloads, imports, failures, and changes of files. The newest first",
    mutating: false,
    scope: Scope::Many(APPS),
    output: Output::List {
        item: ITEM,
        also: &[super::SERVICES],
    },
    example: &["--since", "24h", "--type", "failed"],
}];

const ITEM: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("id", "integer", "The ID of the event in the app"),
    field("at", "string", "When it happened"),
    field(
        "type",
        "string|null",
        "null for an event that mediactl does not know",
    )
    .one_of(&TYPE_NAMES),
    field("event", "string", "The app's own word for the type"),
    field(
        "title",
        "string|null",
        "The name of the release, or the path of the file",
    ),
    field(
        "quality",
        "string|null",
        "The quality of the release or the file",
    ),
    field(
        "media_id",
        "integer|null",
        "The ID of the movie or the show in the app",
    ),
    field(
        "episode_id",
        "integer|null",
        "The ID of the episode in Sonarr",
    ),
    field("indexer", "string|null", "Where the release was found"),
    field("client", "string|null", "The download client"),
    field(
        "message",
        "string|null",
        "Why, for a failure, a deletion or an ignored download",
    ),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// How far back: a span such as 24h or 7d, a date, or a time
    #[arg(long, value_name = "WHEN", default_value = "7d")]
    since: String,
    /// Only events of this type
    #[arg(long = "type", value_name = "TYPE", value_parser = PossibleValuesParser::new(TYPE_NAMES))]
    kind: Option<String>,
    #[command(flatten)]
    limit: Limit,
    #[command(flatten)]
    scope: ManyServices,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let services = runtime.config()?.select_many(APPS, &args.scope.services)?;
    let since = parse_since(&args.since, runtime.now(), &runtime.time_zone)?;
    let results = in_parallel(&services, |service| {
        ArrClient::new(runtime, service)?.history(since)
    });
    let mut events: Vec<(&Service, &Event)> = services
        .iter()
        .zip(&results)
        .flat_map(|(service, result)| {
            let events = result.as_ref().map_or(&[][..], Vec::as_slice);
            events.iter().map(|event| (*service, event))
        })
        .filter(|(_, event)| args.kind.is_none() || event.kind == args.kind.as_deref())
        .collect();
    events.sort_by_key(|(_, event)| std::cmp::Reverse(event.at));
    let (events, total) = args.limit.cut(events, DEFAULT_LIMIT);
    let items: Vec<Value> = events
        .iter()
        .map(|(service, event)| item(service, event))
        .collect();
    let rows: Vec<Vec<String>> = events
        .iter()
        .map(|(service, event)| row(service, event))
        .collect();
    let data = many_list(&services, &results, items, total)?;
    let mut text = super::rows_text(&rows, total, "Nothing happened");
    text.push_str(&super::failed_services_text(&services, &results));
    Ok(Outcome::new(data, text))
}

fn item(service: &Service, event: &Event) -> Value {
    json!({
        "service": service.name,
        "id": event.id,
        "at": event.at.to_string(),
        "type": event.kind,
        "event": event.app_kind,
        "title": event.title,
        "quality": event.quality,
        "media_id": event.movie_id.or(event.show_id),
        "episode_id": event.episode_id,
        "indexer": event.indexer,
        "client": event.client,
        "message": event.message,
    })
}

fn row(service: &Service, event: &Event) -> Vec<String> {
    let mut title = line(event.title.as_deref().unwrap_or("-"));
    if let Some(message) = &event.message {
        title = format!("{title}  ! {message}");
    }
    vec![
        event.at.to_string(),
        service.name.clone(),
        event.kind.unwrap_or(&event.app_kind).to_owned(),
        event.quality.clone().unwrap_or_else(|| "-".to_owned()),
        title,
    ]
}
