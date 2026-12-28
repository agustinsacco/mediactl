use std::collections::HashMap;

use serde_json::{Value, json};

use super::connect;
use crate::adapters::plex::accounts::{self, Account, Share};
use crate::adapters::plex::history::{PlayCount, count_by_account};
use crate::commands::meta::{CommandMeta, Output, PROBLEM, Scope, field};
use crate::commands::{OneService, problem, problem_text};
use crate::core::error::Result;
use crate::core::output::{Outcome, columns};
use crate::core::runtime::Runtime;

pub const META: CommandMeta = CommandMeta {
    name: "plex users",
    description: "Show with whom the server is shared, and the accounts that it knows, with their plays. Asks plex.tv for the shares, unless --local is given",
    mutating: false,
    scope: Scope::One(super::APPS),
    output: Output::Object(&[
        field(
            "shares",
            "array|null",
            "The shares that plex.tv knows: user, user_id, status (accepted or pending), invited_at, accepted_at, plays, last_play_at. null when plex.tv was not asked, or did not answer: then problem says why",
        ),
        field(
            "accounts",
            "array",
            "The accounts that the server knows: id, name, plays, last_play_at",
        ),
        PROBLEM,
    ]),
    example: &["--local"],
};

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(
        long,
        help = "Do not ask plex.tv. The same as plex_tv = false in the config"
    )]
    local: bool,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let (service, client) = connect(runtime, args.scope.service.as_deref())?;
    let known = client.accounts()?;
    let counts = count_by_account(&client.plays(None)?);
    let shares: Option<Result<Vec<Share>>> = (!args.local && service.plex_tv).then(|| {
        let machine_id = client.machine_id()?;
        accounts::shares(runtime, service, &machine_id)
    });
    let found = shares.as_ref().and_then(|shares| shares.as_ref().ok());
    let data = json!({
        "shares": found.map(|shares| shares
            .iter()
            .map(|share| share_item(share, &counts))
            .collect::<Vec<_>>()),
        "accounts": known
            .iter()
            .map(|account| account_item(account, &counts))
            .collect::<Vec<_>>(),
        "problem": shares.as_ref().map_or(Value::Null, problem),
    });
    let mut text = vec!["Shares".to_owned()];
    text.push(match &shares {
        None => "  plex.tv was not asked".to_owned(),
        Some(Err(error)) => problem_text(error),
        Some(Ok(_)) => rows(&data["shares"], "user", "status"),
    });
    text.push("Accounts".to_owned());
    text.push(rows(&data["accounts"], "name", "id"));
    Ok(Outcome::new(data, text.join("\n")))
}

fn share_item(share: &Share, counts: &HashMap<i64, PlayCount>) -> Value {
    let count = share.user_id.and_then(|id| counts.get(&id)).copied();
    let count = count.unwrap_or_default();
    json!({
        "user": share.user,
        "user_id": share.user_id,
        "status": if share.accepted_at.is_some() { "accepted" } else { "pending" },
        "invited_at": share.invited_at.map(|time| time.to_string()),
        "accepted_at": share.accepted_at.map(|time| time.to_string()),
        "plays": count.plays,
        "last_play_at": count.last_at.map(|time| time.to_string()),
    })
}

fn account_item(account: &Account, counts: &HashMap<i64, PlayCount>) -> Value {
    let count = counts.get(&account.id).copied().unwrap_or_default();
    json!({
        "id": account.id,
        "name": account.name,
        "plays": count.plays,
        "last_play_at": count.last_at.map(|time| time.to_string()),
    })
}

fn rows(items: &Value, name: &str, detail: &str) -> String {
    let items = items.as_array().map(Vec::as_slice).unwrap_or_default();
    if items.is_empty() {
        return "  none".to_owned();
    }
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            let detail = match &item[detail] {
                Value::String(text) => text.clone(),
                other => format!("{detail}={other}"),
            };
            vec![
                format!("  {}", item[name].as_str().unwrap_or_default()),
                detail,
                format!("plays={}", item["plays"]),
                format!("last={}", item["last_play_at"].as_str().unwrap_or("never")),
            ]
        })
        .collect();
    columns(&rows)
}
