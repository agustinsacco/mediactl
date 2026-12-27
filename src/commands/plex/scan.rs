use serde_json::{Value, json};

use super::connect;
use crate::adapters::plex::library::Library;
use crate::commands::meta::{CHANGED, CommandMeta, Field, Output, PROBLEM, Scope, field};
use crate::commands::{OneService, problem, problem_text};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, line, list};
use crate::core::runtime::Runtime;

pub const META: CommandMeta = CommandMeta {
    name: "plex scan",
    description: "Make Plex look for new and changed files in every library, or in the named ones. Does not wait for the end",
    mutating: true,
    scope: Scope::One(super::APPS),
    output: Output::List {
        item: ITEM,
        also: &[CHANGED],
    },
    example: &["Movies"],
};

const ITEM: &[Field] = &[
    field("library", "string", "The name of the library"),
    field("key", "string", "Its number in Plex"),
    field(
        "changed",
        "boolean|null",
        "Whether the scan was started. null when Plex gave no clear answer",
    ),
    PROBLEM,
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The name or the number of a library. Without one, every library
    #[arg(value_name = "LIBRARY")]
    libraries: Vec<String>,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let (service, client) = connect(runtime, args.scope.service.as_deref())?;
    // Every name is checked first, so a wrong one changes nothing.
    let libraries = select(client.libraries()?, &args.libraries, &service.name)?;
    let results: Vec<Result<()>> = libraries
        .iter()
        .map(|library| client.scan(library))
        .collect();
    let started = results.iter().filter(|result| result.is_ok()).count();
    if started == 0
        && let Some(Err(first)) = results.first()
    {
        return Err(first.clone());
    }
    let pairs = || libraries.iter().zip(&results);
    let items: Vec<Value> = pairs()
        .map(|(library, result)| item(library, result))
        .collect();
    let mut text: Vec<String> = pairs()
        .map(|(library, result)| shown(library, result))
        .collect();
    if text.is_empty() {
        text.push("Plex has no libraries".to_owned());
    }
    let mut data = list(items, libraries.len());
    data["changed"] = (started > 0).into();
    let outcome = Outcome::new(data, text.join("\n"));
    if started == results.len() {
        return Ok(outcome);
    }
    let failed = results.len() - started;
    Ok(outcome.with_error(Error::new(
        ErrorKind::Partial,
        format!("{failed} of {} libraries are not scanned", results.len()),
    )))
}

fn select(all: Vec<Library>, wanted: &[String], service: &str) -> Result<Vec<Library>> {
    let is_named = |library: &Library, name: &String| {
        library.key == *name || library.title.to_lowercase() == name.to_lowercase()
    };
    let is_known = |name: &String| all.iter().any(|library| is_named(library, name));
    if !wanted.iter().all(is_known) {
        let titles: Vec<String> = all.iter().map(|library| line(&library.title)).collect();
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("{service} has no library with this name. Nothing was scanned"),
        )
        .with_hint(format!("Libraries: {}", titles.join(", "))));
    }
    Ok(all
        .into_iter()
        .filter(|library| wanted.is_empty() || wanted.iter().any(|name| is_named(library, name)))
        .collect())
}

fn item(library: &Library, result: &Result<()>) -> Value {
    let changed = match result {
        Ok(()) => Some(true),
        Err(error) if error.kind == ErrorKind::UnknownOutcome => None,
        Err(_) => Some(false),
    };
    json!({
        "library": library.title,
        "key": library.key,
        "changed": changed,
        "problem": problem(result),
    })
}

fn shown(library: &Library, result: &Result<()>) -> String {
    let title = line(&library.title);
    match result {
        Ok(()) => format!("{title}  scan started"),
        Err(error) => format!("{title}  FAILED\n{}", problem_text(error)),
    }
}
