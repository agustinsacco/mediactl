//! What Plex does, what it did, and who may use it.

mod access;
mod history;
mod scan;
mod sessions;
mod users;

use super::meta::CommandMeta;
use crate::adapters::plex::PlexClient;
use crate::adapters::plex::accounts::Account;
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::output::Outcome;
use crate::core::runtime::Runtime;

pub const METADATA: &[CommandMeta] = &[
    sessions::META,
    history::META,
    users::META,
    access::META,
    scan::META,
];

const APPS: &[App] = &[App::Plex];

/// Streams, plays, users and libraries of Plex
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: PlexCommand,
}

#[derive(Debug, clap::Subcommand)]
enum PlexCommand {
    Sessions(sessions::Args),
    History(history::Args),
    Users(users::Args),
    Access(access::Args),
    Scan(scan::Args),
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        PlexCommand::Sessions(args) => sessions::run(args, runtime),
        PlexCommand::History(args) => history::run(args, runtime),
        PlexCommand::Users(args) => users::run(args, runtime),
        PlexCommand::Access(args) => access::run(args, runtime),
        PlexCommand::Scan(args) => scan::run(args, runtime),
    }
}

fn connect<'r>(runtime: &'r Runtime, name: Option<&str>) -> Result<(&'r Service, PlexClient)> {
    let service = runtime.config()?.select_one(APPS, name)?;
    Ok((service, PlexClient::new(runtime, service)?))
}

/// The name of an account. Plex has accounts without one.
fn name_of(accounts: &[Account], id: i64) -> Option<&str> {
    let account = accounts.iter().find(|account| account.id == id)?;
    (!account.name.is_empty()).then_some(account.name.as_str())
}

/// Whether `--user` means this name. A part of it is enough.
fn is_user(name: Option<&str>, wanted: Option<&str>) -> bool {
    match (wanted, name) {
        (None, _) => true,
        (Some(wanted), Some(name)) => name.to_lowercase().contains(&wanted.to_lowercase()),
        (Some(_), None) => false,
    }
}
