//! `config export`, `config diff` and `config apply`: the settings of the apps as files.

mod apply;
mod export;

use std::path::PathBuf;

use serde_json::{Value, json};

use super::meta::{CHANGED, CHANGED_IF_KNOWN, CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::{Limit, ManyServices};
use crate::core::error::Result;
use crate::core::output::{Outcome, line};
use crate::core::runtime::Runtime;
use crate::settings::{APPS, Action, Change, Reason};

pub const METADATA: &[CommandMeta] = &[
    CommandMeta {
        name: "config export",
        description: "Write the settings of the apps to a directory, one JSON file for each area, without secrets. Changes nothing in the apps. Replaces only <dir>/<service>/",
        mutating: true,
        scope: Scope::Many(&APPS),
        output: Output::List {
            item: EXPORT_ITEM,
            also: &[SERVICES],
        },
        example: &["--dir", "settings"],
    },
    CommandMeta {
        name: "config diff",
        description: "Show what `config apply` would change in the apps. Changes nothing. Exit code 21 when there is a difference",
        mutating: false,
        scope: Scope::Many(&APPS),
        output: Output::List {
            item: DIFF_ITEM,
            also: &[SERVICES, WARNINGS],
        },
        example: &["--dir", "settings"],
    },
    CommandMeta {
        name: "config apply",
        description: "Create and update settings in the apps as the files say. Never deletes, and never turns on the processing of a Tdarr library. Look at `config diff` first",
        mutating: true,
        scope: Scope::Many(&APPS),
        output: Output::List {
            item: APPLY_ITEM,
            also: &[SERVICES, WARNINGS, CHANGED_IF_KNOWN],
        },
        example: &["--dir", "settings", "--yes"],
    },
];

const SERVICES: Field = field("services", "array", "Each service: service, type, problem");
const WARNINGS: Field = field(
    "warnings",
    "array",
    "What is left out on purpose, and what the files do not cover",
);
const SERVICE: Field = field("service", "string", "The name in the config");
const AREA: Field = field(
    "area",
    "string",
    "The file, without .json. For example indexer",
);
const ITEM: Field = field("item", "string", "The name of the item");
const ACTION: Field =
    field("action", "string", "skip: apply leaves it alone").one_of(Action::NAMES);
const FIELDS: Field = field(
    "fields",
    "array",
    "The settings that differ. Never a value. Empty for a new item",
);
const RUNS_PROGRAM: Field = field(
    "runs_program",
    "boolean",
    "It makes the app run a program or load code. Apply needs --allow-scripts for it",
);
const CHANGES_ACCESS: Field = field(
    "changes_access",
    "boolean",
    "It can weaken the access to the app, or decides where logins go. Apply needs --allow-access for it",
);
const REASON: Field = field(
    "reason",
    "string|null",
    "Why the item is not completely as the file says",
)
.one_of(Reason::NAMES);
const ITEM_WARNINGS: Field = field("warnings", "array", "What to know about this item");

const EXPORT_ITEM: &[Field] = &[
    SERVICE,
    field("path", "string", "The directory of this service"),
    field("files", "array", "Its files"),
    CHANGED,
    field("warnings", "array", "What was left out or hidden, and why"),
];

const DIFF_ITEM: &[Field] = &[
    SERVICE,
    AREA,
    ITEM,
    ACTION,
    FIELDS,
    RUNS_PROGRAM,
    CHANGES_ACCESS,
    REASON,
    ITEM_WARNINGS,
];

const APPLY_ITEM: &[Field] = &[
    SERVICE,
    AREA,
    ITEM,
    ACTION,
    FIELDS,
    RUNS_PROGRAM,
    CHANGES_ACCESS,
    REASON,
    ITEM_WARNINGS,
    CHANGED_IF_KNOWN,
    PROBLEM,
];

/// Keep the settings of the apps as files: export, diff, apply
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: ConfigCommand,
}

#[derive(Debug, clap::Subcommand)]
enum ConfigCommand {
    Export(Place),
    Diff(DiffArgs),
    Apply(ApplyArgs),
}

#[derive(Debug, clap::Args)]
struct Place {
    /// The directory with one directory for each service
    #[arg(long, value_name = "DIR")]
    dir: PathBuf,
    #[command(flatten)]
    scope: ManyServices,
}

#[derive(Debug, clap::Args)]
struct DiffArgs {
    #[command(flatten)]
    place: Place,
    #[command(flatten)]
    limit: Limit<{ apply::DEFAULT_LIMIT }>,
}

#[derive(Debug, clap::Args)]
struct ApplyArgs {
    #[command(flatten)]
    place: Place,
    /// Send the changes. Without it nothing is sent
    #[arg(long)]
    yes: bool,
    /// Also apply settings that make an app run a program. Only for files that you trust
    #[arg(long)]
    allow_scripts: bool,
    /// Also apply settings that can weaken the access to an app, or that decide where logins go. Only for files that you trust
    #[arg(long)]
    allow_access: bool,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        ConfigCommand::Export(place) => export::run(place, runtime),
        ConfigCommand::Diff(args) => apply::diff(&args.place, &args.limit, runtime),
        ConfigCommand::Apply(args) => apply::run(args, runtime),
    }
}

fn change_item(service: &str, change: &Change) -> Value {
    json!({
        "service": service,
        "area": change.area,
        "item": change.item,
        "action": change.action.as_str(),
        "fields": change.fields,
        "runs_program": change.runs_program,
        "changes_access": change.changes_access,
        "reason": change.reason.map(Reason::as_str),
        "warnings": change.warnings,
    })
}

/// `radarr  update  indexer Lab  priority`, with its warnings below it.
fn change_text(service: &str, change: &Change) -> String {
    let mut parts = vec![
        service.to_owned(),
        change.action.as_str().to_owned(),
        line(&format!("{} {}", change.area, change.item)),
    ];
    if !change.fields.is_empty() {
        parts.push(line(&change.fields.join(", ")));
    }
    parts.extend(change.runs_program.then(|| "RUNS A PROGRAM".to_owned()));
    parts.extend(change.changes_access.then(|| "CHANGES ACCESS".to_owned()));
    parts.extend(
        change
            .reason
            .map(|reason| format!("reason={}", reason.as_str())),
    );
    let warnings = change
        .warnings
        .iter()
        .map(|text| format!("\n  ! {}", line(text)));
    parts.join("  ") + &warnings.collect::<String>()
}
