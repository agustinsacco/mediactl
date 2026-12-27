use std::path::Path;

use serde_json::{Value, json};

use super::meta::{CHANGED, CommandMeta, Field as OutputField, Output, Scope, field};
use crate::core::app::{App, Field};
use crate::core::config::{Config, Service};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::ConfigLock;
use crate::core::output::{Outcome, columns, list};
use crate::core::runtime::Runtime;
use crate::core::secret::{self, SecretRef, Store};

const MAX_SECRET_BYTES: usize = 64 << 10;

pub const METADATA: &[CommandMeta] = &[
    CommandMeta {
        name: "secret set",
        description: "Store one secret in a private file. Asks without echo, or reads stdin. Never takes the value as an argument",
        mutating: true,
        scope: Scope::One(&App::ALL),
        output: Output::Object(&[
            field("name", "string", "<service>.<field>"),
            CHANGED,
            field("path", "string", "The file that holds it"),
        ]),
        example: &["radarr.api_key"],
    },
    CommandMeta {
        name: "secret list",
        description: "Show where each secret comes from. Never shows a value, and runs no command",
        mutating: false,
        scope: Scope::Many(&App::ALL),
        output: Output::List {
            item: LIST_ITEM,
            also: &[],
        },
        example: &[],
    },
    CommandMeta {
        name: "secret rm",
        description: "Remove one secret from the private file",
        mutating: true,
        scope: Scope::One(&App::ALL),
        output: Output::Object(&[
            field("name", "string", "<service>.<field>"),
            CHANGED,
            field("path", "string", "The file that held it"),
        ]),
        example: &["radarr.api_key"],
    },
];

const LIST_ITEM: &[OutputField] = &[
    field("service", "string", "The name in the config"),
    field("field", "string", "For example api_key, or headers.<name>"),
    field(
        "required",
        "boolean",
        "Whether the app can't work without it",
    ),
    field("source", "string|null", "null when it is not set")
        .one_of(&["config", "env", "file", "command", "store"]),
    field(
        "place",
        "string|null",
        "The variable, the file or the program",
    ),
];

/// Store, list and remove secrets
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: SecretCommand,
}

#[derive(Debug, clap::Subcommand)]
enum SecretCommand {
    Set(Name),
    List,
    Rm(Name),
}

#[derive(Debug, clap::Args)]
struct Name {
    #[arg(
        value_name = "SERVICE.FIELD",
        help = "<service>.<field>, for example radarr.api_key"
    )]
    name: String,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        SecretCommand::Set(name) => set(&name.name, runtime),
        SecretCommand::List => show(runtime),
        SecretCommand::Rm(name) => remove(&name.name, runtime),
    }
}

/// Splits `radarr.api_key`. The error does not repeat the text: it could be the secret itself.
pub fn split_name(text: &str) -> Result<(&str, Field)> {
    text.split_once('.')
        .and_then(|(service, field)| Some((service, Field::parse(field)?)))
        .ok_or_else(|| {
            let fields = Field::ALL.map(Field::as_str).join(", ");
            Error::usage("The name must be <service>.<field>")
                .with_hint(format!("Fields: {fields}"))
        })
}

/// The service of a secret name, also a disabled one. The field must belong to its app.
pub fn find<'c>(config: &'c Config, text: &str) -> Result<(&'c Service, Field)> {
    let (name, field) = split_name(text)?;
    let service = config
        .all_services()
        .iter()
        .find(|service| service.name == name)
        .ok_or_else(|| {
            Error::not_configured("There is no service with this name in the config")
                .with_hint("Add it first: mediactl init --add <name>=<url>")
        })?;
    if service.app.secret_field(field).is_none() {
        let fields: Vec<&str> = service
            .app
            .secret_fields()
            .iter()
            .map(|item| item.field.as_str())
            .collect();
        let hint = if fields.is_empty() {
            format!("{} needs no secret", service.app.title())
        } else {
            format!("It has: {}", fields.join(", "))
        };
        return Err(
            Error::usage(format!("{} has no {field}", service.app.title())).with_hint(hint),
        );
    }
    Ok((service, field))
}

/// A stored value would never be used while the config names another place.
pub fn refuse_configured(service: &Service, field: Field, config_file: &Path) -> Result<()> {
    if !service.secrets.contains_key(&field) {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::Conflict,
        format!(
            "The config already says where {}.{field} comes from",
            service.name
        ),
    )
    .with_hint(format!(
        "Remove {field} of {} from {} first",
        service.name,
        config_file.display()
    )))
}

/// Refuses what can't be a credential. The error never repeats it.
pub fn check_value(name: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::new(
            ErrorKind::InputRequired,
            format!("There is no value for {name}"),
        )
        .with_hint(format!(
            "Type it, or give it on stdin: mediactl secret set {name} < file"
        )));
    }
    if value.len() > MAX_SECRET_BYTES || value.contains(char::is_control) {
        return Err(Error::usage(format!(
            "The value for {name} must be one line of text"
        )));
    }
    Ok(())
}

fn set(name: &str, runtime: &Runtime) -> Result<Outcome> {
    split_name(name)?;
    let config_file = runtime.config_file()?;
    let (service, field) = find(runtime.config()?, name)?;
    refuse_configured(service, field, &config_file)?;
    let value = if runtime.interactive {
        let place = service
            .app
            .secret_field(field)
            .map_or("", |item| item.place);
        runtime.note(place);
        let answer = runtime.prompt_secret(&format!("{name}:"))?;
        answer.map_or_else(String::new, |secret| secret.expose().to_owned())
    } else {
        let input = runtime.read_stdin()?;
        let line = input.strip_suffix('\n').unwrap_or(&input);
        line.strip_suffix('\r').unwrap_or(line).to_owned()
    };
    runtime.redactor.add(&value);
    check_value(name, &value)?;
    let lock = ConfigLock::acquire(&config_file)?;
    let changed = secret::change_store(&lock, &config_file, |store| {
        store.insert(name.to_owned(), value);
    })?;
    let variable = secret::env_name(&service.name, field.as_str());
    if runtime.env.get(&variable).is_some() {
        runtime.note(&format!(
            "The variable {variable} is set, and it wins over the stored value."
        ));
    }
    let done = if changed { "Stored" } else { "No change to" };
    Ok(outcome(name, changed, &config_file, done))
}

fn remove(name: &str, runtime: &Runtime) -> Result<Outcome> {
    // A secret can outlive its service, so only the form of the name is checked.
    split_name(name)?;
    let config_file = runtime.config_file()?;
    let store = secret::read_store(&config_file)?;
    let changed = store.contains_key(name) && {
        let lock = ConfigLock::acquire(&config_file)?;
        secret::change_store(&lock, &config_file, |store| {
            store.remove(name);
        })?
    };
    let done = if changed {
        "Removed"
    } else {
        "There is no stored"
    };
    Ok(outcome(name, changed, &config_file, done))
}

fn outcome(name: &str, changed: bool, config_file: &Path, done: &str) -> Outcome {
    let path = secret::store_path(config_file);
    Outcome::new(
        json!({ "name": name, "changed": changed, "path": path }),
        format!("{done} {name} ({})", path.display()),
    )
}

/// One line of `secret list`.
struct Entry {
    service: String,
    field: String,
    required: bool,
    source: Option<&'static str>,
    place: Option<String>,
}

fn show(runtime: &Runtime) -> Result<Outcome> {
    let config = runtime.config()?;
    let config_file = runtime.config_file()?;
    let mut store = secret::read_store(&config_file)?;
    let store_path = secret::store_path(&config_file).display().to_string();
    let mut entries = Vec::new();
    for service in config.all_services() {
        entries.extend(entries_of(service, runtime, &mut store, &store_path));
    }
    // What is left belongs to no service, for example after a service got another name.
    entries.extend(store.into_keys().map(|name| {
        let (service, field) = name.split_once('.').unwrap_or((&name, ""));
        Entry {
            service: service.to_owned(),
            field: field.to_owned(),
            required: false,
            source: Some("store"),
            place: Some(store_path.clone()),
        }
    }));
    let rows: Vec<Vec<String>> = entries
        .iter()
        .map(|entry| {
            let missing = if entry.required { "MISSING" } else { "not set" };
            vec![
                format!("{}.{}", entry.service, entry.field),
                entry.source.unwrap_or(missing).to_owned(),
                entry.place.clone().unwrap_or_default(),
            ]
        })
        .collect();
    let items: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "service": entry.service,
                "field": entry.field,
                "required": entry.required,
                "source": entry.source,
                "place": entry.place,
            })
        })
        .collect();
    let total = items.len();
    Ok(Outcome::new(list(items, total), columns(&rows)))
}

fn entries_of(
    service: &Service,
    runtime: &Runtime,
    store: &mut Store,
    store_path: &str,
) -> Vec<Entry> {
    let entry = |field: &str, required, source, place| Entry {
        service: service.name.clone(),
        field: field.to_owned(),
        required,
        source,
        place,
    };
    let from_ref = |field: &str, required, reference: &SecretRef| {
        entry(field, required, Some(reference.kind()), reference.place())
    };
    let fields = service.app.secret_fields().iter().map(|item| {
        let field = item.field.as_str();
        let stored = store.remove(&format!("{}.{field}", service.name)).is_some();
        let variable = secret::env_name(&service.name, field);
        if let Some(reference) = service.secrets.get(&item.field) {
            from_ref(field, item.required, reference)
        } else if runtime.env.get(&variable).is_some() {
            entry(field, item.required, Some("env"), Some(variable))
        } else if stored {
            entry(
                field,
                item.required,
                Some("store"),
                Some(store_path.to_owned()),
            )
        } else {
            entry(field, item.required, None, None)
        }
    });
    let mut entries: Vec<Entry> = fields.collect();
    let headers = service.headers.iter();
    entries.extend(
        headers.map(|(name, reference)| from_ref(&format!("headers.{name}"), true, reference)),
    );
    entries
}
