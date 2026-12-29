use serde_json::{Value, json};

use super::meta::{CommandMeta, Field, Output, Scope, field};
use super::{Limit, OneService};
use crate::adapters::transmission::TransmissionClient;
use crate::adapters::transmission::torrents::{STATES, Torrent};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::output::{Outcome, human_bytes, human_seconds, line, list};
use crate::core::runtime::Runtime;

const DEFAULT_LIMIT: usize = 100;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "torrents",
    description: "List the torrents in Transmission: the ones with an error first, then the stalled and the unfinished ones",
    mutating: false,
    scope: Scope::One(&[App::Transmission]),
    output: Output::List {
        item: ITEM,
        also: &[],
    },
    example: &["--limit", "20"],
}];

const ITEM: &[Field] = &[
    field("id", "integer", "Changes when Transmission restarts"),
    field("hash", "string|null", "The info hash. It stays the same"),
    field("name", "string", "The name in the torrent"),
    field(
        "state",
        "string|null",
        "null for a state that mediactl does not know",
    )
    .one_of(&STATES),
    field("progress", "number|null", "From 0 to 1"),
    field("size_bytes", "integer|null", "The size of the wanted files"),
    field("left_bytes", "integer|null", "What is still to download"),
    field("down_bytes_per_second", "integer|null", "The rate now"),
    field("up_bytes_per_second", "integer|null", "The rate now"),
    field(
        "eta_seconds",
        "integer|null",
        "null when Transmission can't tell",
    ),
    field("peers", "integer|null", "Connected peers"),
    field(
        "ratio",
        "number|null",
        "Uploaded divided by downloaded. null before there is one",
    ),
    field(
        "error",
        "string|null",
        "What the tracker or Transmission says is wrong",
    ),
    field(
        "stalled",
        "string|null",
        "Why it is stalled: it has tried for stalled_after_seconds (24 hours) without any data. null: it is not, or that is not known",
    ),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    limit: Limit<DEFAULT_LIMIT>,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let service = runtime
        .config()?
        .select_one(&[App::Transmission], args.scope.service.as_deref())?;
    let mut torrents = TransmissionClient::connect(runtime, service)?.torrents(runtime)?;
    // The limit must not hide what needs attention.
    torrents.sort_by_key(|torrent| {
        let is_stalled = torrent.stalled(service.stalled_after).is_some();
        (
            torrent.error.is_none(),
            !is_stalled,
            torrent.left_bytes == Some(0),
        )
    });
    let (torrents, total) = args.limit.cut(torrents);
    let rows: Vec<Vec<String>> = torrents
        .iter()
        .map(|torrent| row(torrent, service))
        .collect();
    let items = torrents
        .iter()
        .map(|torrent| item(torrent, service))
        .collect();
    Ok(Outcome::new(
        list(items, total),
        super::rows_text(&rows, total, "No torrents"),
    ))
}

fn item(torrent: &Torrent, service: &Service) -> Value {
    json!({
        "id": torrent.id,
        "hash": torrent.hash,
        "name": torrent.name,
        "state": torrent.state,
        "progress": torrent.progress,
        "size_bytes": torrent.size_bytes,
        "left_bytes": torrent.left_bytes,
        "down_bytes_per_second": torrent.down_bytes_per_second,
        "up_bytes_per_second": torrent.up_bytes_per_second,
        "eta_seconds": torrent.eta_seconds,
        "peers": torrent.peers,
        "ratio": torrent.ratio,
        "error": torrent.error,
        "stalled": torrent.stalled(service.stalled_after),
    })
}

fn row(torrent: &Torrent, service: &Service) -> Vec<String> {
    let rate = |value: Option<u64>| human_bytes(value.unwrap_or(0));
    let mut name = line(&torrent.name);
    if let Some(error) = &torrent.error {
        name = format!("{name}  ! {error}");
    }
    if let Some(reason) = torrent.stalled(service.stalled_after) {
        name = format!("{name}  ! stalled: {reason}");
    }
    vec![
        torrent.state.unwrap_or("-").to_owned(),
        super::percent(torrent.progress),
        format!("down={}/s", rate(torrent.down_bytes_per_second)),
        format!("up={}/s", rate(torrent.up_bytes_per_second)),
        format!(
            "eta={}",
            torrent.eta_seconds.map_or("-".to_owned(), human_seconds)
        ),
        format!("peers={}", torrent.peers.unwrap_or(0)),
        format!(
            "ratio={}",
            torrent
                .ratio
                .map_or("-".to_owned(), |ratio| format!("{ratio:.2}"))
        ),
        name,
    ]
}
