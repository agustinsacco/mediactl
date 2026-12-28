//! Not a command: what `movie` and `show` have in common for `releases` and `grab`.

use serde_json::{Value, json};

use super::meta::{CHANGED, Field, field};
use super::{Limit, OneService};
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::release_cache::{self, ReleaseCache};
use crate::adapters::arr::releases::{Release, SearchFor};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, human_bytes, list, without_links};
use crate::core::redact::Redactor;
use crate::core::runtime::Runtime;

pub const DEFAULT_LIMIT: usize = 40;

pub const REF: Field = field(
    "ref",
    "string",
    "What `grab` takes. Valid until expires_at, and the same in each search",
);
pub const TITLE: Field = field("title", "string", "The name of the release");
pub const INDEXER: Field = field("indexer", "string|null", "Where it was found");
pub const PROTOCOL: Field = field("protocol", "string|null", "torrent or usenet");
pub const QUALITY: Field = field(
    "quality",
    "string|null",
    "As the app reads it from the title",
);
pub const SIZE: Field = field("size_bytes", "integer|null", "The size");
pub const SEEDERS: Field = field("seeders", "integer|null", "null for usenet");
pub const LEECHERS: Field = field("leechers", "integer|null", "null for usenet");
pub const PUBLISHED: Field = field("published_at", "string|null", "When the indexer got it");
pub const SCORE: Field = field(
    "custom_format_score",
    "integer|null",
    "The sum of the custom formats in the quality profile",
);
pub const ACCEPTED: Field = field(
    "accepted",
    "boolean",
    "Whether the app would take it by itself. `grab` works for a rejected one too",
);
pub const REJECTION: Field = field(
    "rejection",
    "string|null",
    "The first reason against it, in the words of the app",
);

pub const ENVELOPE: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("expires_at", "string", "Until when `grab` accepts the refs"),
];

pub const GRABBED: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("ref", "string", "The ref that was given"),
    field("title", "string", "The name of the release"),
    CHANGED,
];

#[derive(Debug, clap::Args)]
pub struct Grab {
    /// The ref of a release, from the releases command
    #[arg(id = "ref", value_name = "REF")]
    reference: String,
    #[command(flatten)]
    scope: OneService,
}

/// Searches, stores what `grab` needs, and lists the releases. `more` adds fields of the app to an item.
pub fn search(
    runtime: &Runtime,
    client: &ArrClient,
    target: SearchFor,
    limit: &Limit<DEFAULT_LIMIT>,
    more: impl Fn(&Release, &mut Value),
) -> Result<Outcome> {
    let cache = ReleaseCache::open(runtime)?;
    runtime.note("Asking all indexers. This can take up to 3 minutes.");
    let (releases, total) = limit.cut(client.search_releases(target)?);
    let mut items = Vec::new();
    let mut rows = Vec::new();
    for release in &releases {
        let reference = cache.store(client.name(), release)?;
        rows.push(row(&reference, release, &runtime.redactor));
        let mut item = item(&reference, release, &runtime.redactor);
        more(release, &mut item);
        items.push(item);
    }
    let mut data = list(items, total);
    data["service"] = client.name().into();
    data["expires_at"] = cache.expires_at.to_string().into();
    let text = super::rows_text(&rows, total, "No releases found");
    Ok(Outcome::new(data, text))
}

fn item(reference: &str, release: &Release, redactor: &Redactor) -> Value {
    json!({
        "ref": reference,
        // A title is the text of a stranger, and some indexers put a link in it.
        "title": without_links(&release.title, redactor),
        "indexer": release.indexer,
        "protocol": release.protocol,
        "quality": release.quality(),
        "size_bytes": release.size,
        "seeders": release.seeders,
        "leechers": release.leechers,
        "published_at": release.publish_date,
        "custom_format_score": release.custom_format_score,
        "accepted": release.is_accepted(),
        "rejection": release.rejection(redactor),
    })
}

fn row(reference: &str, release: &Release, redactor: &Redactor) -> Vec<String> {
    let count =
        |value: Option<u64>| value.map_or_else(|| "-".to_owned(), |value| value.to_string());
    let title = without_links(&release.title, redactor);
    vec![
        reference.to_owned(),
        if release.is_accepted() {
            "ok"
        } else {
            "rejected"
        }
        .to_owned(),
        format!("seeders={}", count(release.seeders)),
        release.size.map_or_else(|| "-".to_owned(), human_bytes),
        release.quality().unwrap_or("-").to_owned(),
        release.indexer.clone().unwrap_or_default(),
        match release.rejection(redactor) {
            Some(reason) => format!("{title}  ! {reason}"),
            None => title,
        },
    ]
}

/// Downloads the release of a ref. The service comes from the record.
pub fn grab(args: &Grab, app: App, runtime: &Runtime) -> Result<Outcome> {
    let record = release_cache::find(runtime, &args.reference)?;
    let config = runtime.config()?;
    if let Some(name) = &args.scope.service {
        let named: &Service = config.select_one(&[app], Some(name))?;
        if named.name != record.service {
            return Err(Error::usage(format!(
                "This release was found with {}, not with {name}",
                record.service
            ))
            .with_hint("Leave out --service. The ref knows it."));
        }
    }
    let service = config.select_one(&[app], Some(&record.service))?;
    // The app can repeat it in an error, and it can be a link with a passkey.
    if without_links(&record.guid, &runtime.redactor) != record.guid {
        runtime.redactor.add(&record.guid);
    }
    ArrClient::new(runtime, service)?
        .grab(&record.guid, record.indexer_id)
        .map_err(|error| match error.kind {
            ErrorKind::NotFound => {
                error.with_hint("Run the releases command again and use a new ref.")
            }
            _ => error,
        })?;
    let title = without_links(&record.title, &runtime.redactor);
    let text = format!("grabbed  {}  {title}", record.r#ref);
    let data = json!({
        "service": record.service,
        "ref": record.r#ref,
        "title": title,
        "changed": true,
    });
    Ok(Outcome::new(data, text))
}
