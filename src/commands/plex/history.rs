use serde_json::{Value, json};

use super::{connect, is_user, name_of};
use crate::commands::meta::{CommandMeta, Field, Output, Scope, field};
use crate::commands::{Limit, OneService};
use crate::core::error::Result;
use crate::core::output::{Outcome, columns, list};
use crate::core::runtime::Runtime;
use crate::core::time::parse_since;

const DEFAULT_LIMIT: usize = 100;

pub const META: CommandMeta = CommandMeta {
    name: "plex history",
    description: "Show what was played to the end, the newest first. For plays that were stopped earlier, see plex access",
    mutating: false,
    scope: Scope::One(super::APPS),
    output: Output::List {
        item: ITEM,
        also: &[],
    },
    example: &["--since", "30d", "--user", "ann"],
};

const ITEM: &[Field] = &[
    field("viewed_at", "string|null", "When it ended"),
    field(
        "user",
        "string|null",
        "null when the server does not know the account any more",
    ),
    field("account_id", "integer|null", "The number of the account"),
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
    field(
        "rating_key",
        "string|null",
        "The number of the item in Plex. null when it was deleted",
    ),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// How far back: 30m, 24h, 7d, 2026-01-31, or 2026-01-31T18:00:00Z
    #[arg(long, value_name = "TIME", default_value = "7d")]
    since: String,
    /// Only users with this in their name
    #[arg(long, value_name = "NAME")]
    user: Option<String>,
    #[command(flatten)]
    limit: Limit,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let since = parse_since(&args.since, runtime.now(), &runtime.time_zone)?;
    let (_, client) = connect(runtime, args.scope.service.as_deref())?;
    let accounts = client.accounts()?;
    let items: Vec<Value> = client
        .plays(Some(since))?
        .iter()
        .filter_map(|play| {
            let user = play.account_id.and_then(|id| name_of(&accounts, id));
            is_user(user, args.user.as_deref()).then(|| {
                json!({
                    "viewed_at": play.viewed_at().map(|time| time.to_string()),
                    "user": user,
                    "account_id": play.account_id,
                    "title": play.item.full_title(),
                    "type": play.item.r#type,
                    "rating_key": play.item.rating_key,
                })
            })
        })
        .collect();
    let (items, total) = args.limit.cut(items, DEFAULT_LIMIT);
    Ok(Outcome::new(
        list(items.clone(), total),
        shown(&items, total),
    ))
}

fn shown(items: &[Value], total: usize) -> String {
    if items.is_empty() {
        return "No plays".to_owned();
    }
    let word = |item: &Value, key: &str| item[key].as_str().unwrap_or("?").to_owned();
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            ["viewed_at", "user", "title"]
                .map(|key| word(item, key))
                .to_vec()
        })
        .collect();
    let cut = if items.len() < total {
        format!(
            "\n! The newest {} of {total} plays. Use --limit for more",
            items.len()
        )
    } else {
        String::new()
    };
    columns(&rows) + &cut
}
