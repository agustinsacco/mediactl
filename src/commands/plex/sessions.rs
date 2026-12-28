use serde_json::{Value, json};

use super::connect;
use crate::adapters::plex::sessions::{DECISIONS, ROUTES, Stream};
use crate::commands::OneService;
use crate::commands::meta::{CommandMeta, Field, Output, Scope, field};
use crate::core::error::Result;
use crate::core::output::{Outcome, fact, line, list};
use crate::core::runtime::Runtime;

pub const META: CommandMeta = CommandMeta {
    name: "plex sessions",
    description: "Show what Plex streams now: who, what, on which device, over which route, and whether it transcodes",
    mutating: false,
    scope: Scope::One(super::APPS),
    output: Output::List {
        item: ITEM,
        also: &[],
    },
    example: &["--output", "text"],
};

const ITEM: &[Field] = &[
    field("user", "string|null", "null when Plex does not tell it"),
    field(
        "title",
        "string|null",
        "Film (2020), Show S01E02 Title, or Artist - Track",
    ),
    field(
        "type",
        "string|null",
        "movie, episode, track or another word of Plex",
    ),
    field("state", "string|null", "playing, paused or buffering"),
    field("progress", "number|null", "From 0 to 1"),
    field("device", "string|null", "The name of the device"),
    field("product", "string|null", "The Plex app on it"),
    field("platform", "string|null", "The system of the device"),
    field("address", "string|null", "Where the stream goes to"),
    field(
        "route",
        "string|null",
        "relay: through the servers of Plex, which is slow",
    )
    .one_of(ROUTES),
    field(
        "bandwidth_bytes_per_second",
        "integer|null",
        "What Plex reserves for the stream",
    ),
    field(
        "video_decision",
        "string|null",
        "null for music. Only transcode costs much work",
    )
    .one_of(DECISIONS),
    field(
        "audio_decision",
        "string|null",
        "What Plex does with the sound",
    )
    .one_of(DECISIONS),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let (_, client) = connect(runtime, args.scope.service.as_deref())?;
    let items: Vec<Value> = client.streams()?.iter().map(item).collect();
    let text = if items.is_empty() {
        "Nothing is playing".to_owned()
    } else {
        items.iter().map(shown).collect::<Vec<_>>().join("\n")
    };
    let total = items.len();
    Ok(Outcome::new(list(items, total), text))
}

fn item(stream: &Stream) -> Value {
    let player = stream.player.as_ref();
    json!({
        "user": stream.user(),
        "title": stream.item.full_title(),
        "type": stream.item.r#type,
        "state": player.and_then(|player| player.state.as_deref()),
        "progress": stream.progress(),
        "device": player.and_then(|player| player.title.as_deref()),
        "product": player.and_then(|player| player.product.as_deref()),
        "platform": player.and_then(|player| player.platform.as_deref()),
        "address": player.and_then(|player| player.address.as_deref()),
        "route": stream.route(),
        "bandwidth_bytes_per_second": stream.bytes_per_second(),
        "video_decision": stream.video_decision(),
        "audio_decision": stream.audio_decision(),
    })
}

fn shown(item: &Value) -> String {
    let word = |key: &str| line(item[key].as_str().unwrap_or("?"));
    let mut parts = vec![word("user"), word("title")];
    if let Some(progress) = item["progress"].as_f64() {
        parts.push(format!("{:.0}%", progress * 100.0));
    }
    for (name, key) in [
        ("state", "state"),
        ("device", "device"),
        ("route", "route"),
        ("bandwidth_bytes_per_second", "bandwidth_bytes_per_second"),
        ("video", "video_decision"),
        ("audio", "audio_decision"),
    ] {
        if !item[key].is_null() {
            parts.push(fact(name, &item[key]));
        }
    }
    parts.join("  ")
}
