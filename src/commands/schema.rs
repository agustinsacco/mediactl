use std::any::TypeId;
use std::path::PathBuf;

use clap::ArgAction;
use serde_json::{Map, Value, json};

use super::meta::{CommandMeta, Field, Output, Scope};
use crate::adapters::adapter;
use crate::cli;
use crate::core::app::App;
use crate::core::error::{EXIT_CHANGES_PENDING, EXIT_PROBLEMS_FOUND, Error, ErrorKind, Result};
use crate::core::output::Outcome;
use crate::core::runtime::Runtime;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "schema",
    description: "Describe every command as JSON: arguments, output fields, errors, and whether it changes something. Follows The CLI Spec v0.2",
    mutating: false,
    scope: Scope::None,
    output: Output::Any,
    example: &["secret", "set"],
}];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Only this command or group
    command: Vec<String>,
}

pub fn run(args: &Args, _runtime: &Runtime) -> Result<Outcome> {
    let path = args.command.join(" ");
    let group = format!("{path} ");
    let selected: Vec<&CommandMeta> = cli::metadata()
        .filter(|meta| path.is_empty() || meta.name == path || meta.name.starts_with(&group))
        .collect();
    if selected.is_empty() {
        return Err(Error::usage("There is no command with this name")
            .with_hint("mediactl schema without a name lists all of them"));
    }
    let root = cli::command();
    let data = json!({
        "clispec": "0.2",
        "name": "mediactl",
        "version": env!("CARGO_PKG_VERSION"),
        "description": root.get_about().map(ToString::to_string),
        "output": { "tty": "text", "piped": "json" },
        "command_layout": "flat",
        "global_args": root.get_arguments().filter_map(argument).collect::<Vec<_>>(),
        "commands": selected.iter().map(|meta| command(&root, meta)).collect::<Vec<_>>(),
        "errors": ErrorKind::ALL.map(error),
        "outcomes": [
            { "code": EXIT_PROBLEMS_FOUND, "name": "problems_found", "description": "The report is complete and found problems" },
            { "code": EXIT_CHANGES_PENDING, "name": "changes_pending", "description": "`config diff` found something that `config apply` would change" },
        ],
        "service_types": App::ALL.map(service_type),
    });
    let text = format!("{data:#}");
    Ok(Outcome::new(data, text))
}

fn command(root: &clap::Command, meta: &CommandMeta) -> Value {
    let definition = meta
        .name
        .split(' ')
        .try_fold(root, |command, word| command.find_subcommand(word));
    let args: Vec<Value> = definition
        .map(|command| {
            command
                .get_arguments()
                .filter(|arg| !arg.is_global_set())
                .filter_map(argument)
                .collect()
        })
        .unwrap_or_default();
    let (is_list, fields, envelope) = match meta.output {
        Output::Object(fields) | Output::Document(fields) => (false, fields, &[][..]),
        Output::List { item, also } => (true, item, also),
        Output::Any => (false, &[][..], &[][..]),
    };
    // An addition to the specification, which has only one `mutating` for each command.
    let read_only = args
        .iter()
        .map(|arg| &arg["name"])
        .find(|name| *name == "--read-only");
    json!({
        "name": meta.name,
        "description": meta.description,
        "mutating": meta.mutating,
        "read_only_with": read_only,
        "scope": scope(meta.scope),
        "args": args,
        // For a list, these are the fields of one item. That is what the specification asks for.
        "is_list": is_list,
        "piped_output": if matches!(meta.output, Output::Document(_)) { "text" } else { "json" },
        "output_fields": fields.iter().map(output_field).collect::<Vec<_>>(),
        "envelope_fields": envelope.iter().map(output_field).collect::<Vec<_>>(),
        "example": { "args": meta.example },
    })
}

fn scope(scope: Scope) -> Value {
    let names = |apps: &[App]| apps.iter().map(|app| app.as_str()).collect::<Vec<_>>();
    match scope {
        Scope::None => Value::Null,
        Scope::One(apps) => json!({ "services": "one", "types": names(apps) }),
        Scope::Many(apps) => json!({ "services": "many", "types": names(apps) }),
    }
}

fn argument(arg: &clap::Arg) -> Option<Value> {
    // Every program has these, and they give no structured output.
    if matches!(arg.get_id().as_str(), "help" | "version") {
        return None;
    }
    let name = match arg.get_long() {
        Some(long) => format!("--{long}"),
        None => arg.get_id().to_string(),
    };
    let mut entry = Map::from_iter([
        ("name".to_owned(), json!(name)),
        ("type".to_owned(), json!(type_name(arg))),
        ("required".to_owned(), json!(arg.is_required_set())),
        (
            "description".to_owned(),
            json!(arg.get_help().map(ToString::to_string).unwrap_or_default()),
        ),
    ]);
    if let Some(short) = arg.get_short() {
        entry.insert("short".into(), json!(format!("-{short}")));
    }
    if arg.get_action().takes_values() {
        let values: Vec<String> = arg
            .get_possible_values()
            .iter()
            .map(|value| value.get_name().to_owned())
            .collect();
        if !values.is_empty() {
            entry.insert("enum".into(), json!(values));
        }
        if let [default] = arg.get_default_values() {
            entry.insert("default".into(), json!(default.to_string_lossy()));
        }
    }
    Some(entry.into())
}

fn type_name(arg: &clap::Arg) -> &'static str {
    let parser = arg.get_value_parser().type_id();
    let is_one_of = |types: &[TypeId]| types.iter().any(|known| parser == *known);
    let is_integer = is_one_of(&[
        TypeId::of::<u16>(),
        TypeId::of::<u32>(),
        TypeId::of::<u64>(),
        TypeId::of::<i64>(),
        TypeId::of::<usize>(),
    ]);
    let is_list = matches!(arg.get_action(), ArgAction::Append)
        || arg
            .get_num_args()
            .is_some_and(|count| count.max_values() > 1);
    if !arg.get_action().takes_values() {
        "boolean"
    } else if is_list {
        if is_integer { "integer[]" } else { "string[]" }
    } else if is_integer {
        "integer"
    } else if is_one_of(&[TypeId::of::<PathBuf>()]) {
        "path"
    } else {
        "string"
    }
}

fn output_field(field: &Field) -> Value {
    let mut entry =
        json!({ "name": field.name, "type": field.kind, "description": field.description });
    if !field.values.is_empty() {
        entry["enum"] = json!(field.values);
    }
    entry
}

fn error(kind: ErrorKind) -> Value {
    json!({
        "kind": kind.as_str(),
        "exit_code": kind.exit_code(),
        "retryable": kind.retryable(),
        "description": kind.description(),
    })
}

fn service_type(app: App) -> Value {
    let needs: Vec<Value> = app
        .secret_fields()
        .iter()
        .map(|item| json!({ "field": item.field.as_str(), "required": item.required, "where": item.place }))
        .collect();
    let adapter = adapter(app);
    json!({
        "type": app.as_str(),
        "title": app.title(),
        "default_port": adapter.port(),
        "default_path": adapter.path(),
        "needs": needs,
    })
}
