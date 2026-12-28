use serde_json::{Value, json};

use super::meta::{CHANGED_IF_KNOWN, CommandMeta, Field, Output, Scope, field};
use super::{ManyServices, any_changed, has_changed, many_list};
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::indexers::TestedIndexer;
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::output::{Outcome, columns};
use crate::core::runtime::{Runtime, in_parallel};

const APPS: &[App] = &[App::Radarr, App::Sonarr];

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "indexers",
    description: "Let Radarr and Sonarr test all their indexers, and show the result. They keep it, so this counts as a change. Can take 3 minutes",
    mutating: true,
    scope: Scope::Many(APPS),
    output: Output::List {
        item: ITEM,
        also: &[super::SERVICES, CHANGED_IF_KNOWN],
    },
    example: &["--service", "radarr"],
}];

const ITEM: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("id", "integer", "The ID in the app"),
    field("name", "string", "The name in the app"),
    field("protocol", "string|null", "torrent or usenet"),
    field(
        "enabled",
        "boolean",
        "Whether the app uses it for any search",
    ),
    field(
        "passed",
        "boolean|null",
        "null when the app did not test it, because it is disabled",
    ),
    field(
        "message",
        "string|null",
        "Why it failed, in the words of the app",
    ),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    scope: ManyServices,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let services = runtime.config()?.select_many(APPS, &args.scope.services)?;
    runtime.note("Testing all indexers. This can take up to 3 minutes.");
    let results = in_parallel(&services, |service| {
        ArrClient::new(runtime, service)?.test_indexers()
    });
    let found: Vec<(&Service, &TestedIndexer)> = services
        .iter()
        .zip(&results)
        .flat_map(|(service, result)| {
            let indexers = result.as_ref().map_or(&[][..], Vec::as_slice);
            indexers.iter().map(|indexer| (*service, indexer))
        })
        .collect();
    let items: Vec<Value> = found
        .iter()
        .map(|(service, indexer)| item(service, indexer))
        .collect();
    let rows: Vec<Vec<String>> = found
        .iter()
        .map(|(service, indexer)| row(service, indexer))
        .collect();
    let total = items.len();
    let mut data = many_list(&services, &results, items, total)?;
    data["changed"] = any_changed(results.iter().map(|result| match result {
        Ok(indexers) => Some(indexers.iter().any(|indexer| indexer.passed.is_some())),
        Err(_) => has_changed(result),
    }))
    .into();
    let mut text = if rows.is_empty() {
        "No indexers".to_owned()
    } else {
        columns(&rows)
    };
    text.push_str(&super::failed_services_text(&services, &results));
    Ok(Outcome::new(data, text))
}

fn item(service: &Service, indexer: &TestedIndexer) -> Value {
    json!({
        "service": service.name,
        "id": indexer.id,
        "name": indexer.name,
        "protocol": indexer.protocol,
        "enabled": indexer.enabled,
        "passed": indexer.passed,
        "message": indexer.message,
    })
}

fn row(service: &Service, indexer: &TestedIndexer) -> Vec<String> {
    let state = match indexer.passed {
        Some(true) => "ok",
        Some(false) => "FAILED",
        None => "not tested",
    };
    let message = indexer
        .message
        .as_ref()
        .map_or(String::new(), |text| format!("! {text}"));
    vec![
        service.name.clone(),
        state.to_owned(),
        indexer.name.clone(),
        message,
    ]
}
