use serde_json::{Value, json};

use super::Place;
use crate::commands::{many_list, problem_text};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, line};
use crate::core::runtime::{Runtime, in_parallel};
use crate::settings::directory::{ExportDirectory, Texts};
use crate::settings::{self, APPS, Exported, Files};

/// One service, ready to be written.
struct Ready {
    texts: Texts,
    warnings: Vec<String>,
}

struct Written {
    files: Vec<String>,
    warnings: Vec<String>,
    changed: bool,
}

pub fn run(place: &Place, runtime: &Runtime) -> Result<Outcome> {
    let services = runtime
        .config()?
        .select_many(&APPS, &place.scope.services)?;
    register_every_secret(runtime)?;
    let exported = in_parallel(&services, |service| {
        settings::read(runtime, service, &Files::new())?.export()
    });
    let mut ready = Vec::new();
    for (service, exported) in services.iter().zip(exported) {
        ready.push(match exported {
            Ok(exported) => Ok(checked(runtime, service, exported)?),
            Err(error) => Err(error),
        });
    }
    if let Some(Err(first)) = ready.first()
        && ready.iter().all(Result::is_err)
    {
        return Err(first.clone());
    }
    let directory = ExportDirectory::open(&place.dir)?;
    for (service, _) in services
        .iter()
        .zip(&ready)
        .filter(|(_, ready)| ready.is_ok())
    {
        directory.check(&service.name)?;
    }
    let results: Vec<Result<Written>> = services
        .iter()
        .zip(ready)
        .map(|(service, ready)| {
            let ready = ready?;
            Ok(Written {
                changed: directory.write(service, &ready.texts)?,
                files: ready.texts.into_keys().collect(),
                warnings: ready.warnings,
            })
        })
        .collect();
    outcome(place, &services, &results)
}

/// The search finds only what the redactor knows. A secret that can't be read could be in a file unseen, so that is an
/// error, also for a service that is not exported.
fn register_every_secret(runtime: &Runtime) -> Result<()> {
    for service in runtime.config()?.all_services() {
        for item in service.app.secret_fields() {
            runtime.secret(service, item.field)?;
        }
        if !service.headers.is_empty() {
            // The client reads the headers.
            runtime.http(service)?;
        }
    }
    Ok(())
}

/// Writes the files as text, and looks for a secret in them. A hit stops everything before the first file is written.
fn checked(runtime: &Runtime, service: &Service, exported: Exported) -> Result<Ready> {
    let mut texts = Texts::new();
    for (area, content) in exported.files {
        let name = format!("{area}.json");
        let text = format!("{content:#}\n");
        if runtime.redactor.finds_secret(&text) {
            let place = place_of_secret(runtime, &content, String::new());
            return Err(Error::new(
                ErrorKind::Conflict,
                format!("A secret of your config is in {}/{name} at {}, so nothing was written", service.name, line(&place)),
            )
            .with_hint("Take it out of that setting in the app, or give the secret a value that is not an ordinary word"));
        }
        texts.insert(name, text);
    }
    Ok(Ready {
        texts,
        warnings: exported.warnings,
    })
}

/// The path of keys to the value that holds the secret, without the value. A key that is the secret is not named.
fn place_of_secret(runtime: &Runtime, value: &Value, place: String) -> String {
    let holds = |value: &Value| runtime.redactor.finds_secret(&value.to_string());
    let below = match value {
        Value::Object(fields) => fields
            .iter()
            .find(|(_, item)| holds(item))
            .map(|(key, item)| (key.clone(), item)),
        Value::Array(items) => items
            .iter()
            .position(holds)
            .map(|index| (index.to_string(), &items[index])),
        _ => None,
    };
    match below {
        Some((key, item)) => {
            let dot = if place.is_empty() { "" } else { "." };
            place_of_secret(runtime, item, format!("{place}{dot}{key}"))
        }
        None if place.is_empty() => "the top".to_owned(),
        None => place,
    }
}

fn outcome(place: &Place, services: &[&Service], results: &[Result<Written>]) -> Result<Outcome> {
    let mut items = Vec::new();
    let mut text = Vec::new();
    for (service, result) in services.iter().zip(results) {
        let path = place.dir.join(&service.name).display().to_string();
        match result {
            Ok(written) => {
                let done = if written.changed {
                    "exported"
                } else {
                    "no change"
                };
                let mut lines = vec![format!(
                    "{}  {done}  {} files  {}",
                    service.name,
                    written.files.len(),
                    line(&path)
                )];
                lines.extend(
                    written
                        .warnings
                        .iter()
                        .map(|warning| format!("  ! {}", line(warning))),
                );
                text.push(lines.join("\n"));
                items.push(json!({
                    "service": service.name,
                    "path": path,
                    "files": written.files,
                    "changed": written.changed,
                    "warnings": written.warnings,
                }));
            }
            Err(error) => text.push(format!("{}  FAILED\n{}", service.name, problem_text(error))),
        }
    }
    let total = items.len();
    let data = many_list(services, results, items, total)?;
    let outcome = Outcome::new(data, text.join("\n"));
    let failed = results.iter().filter(|result| result.is_err()).count();
    if failed == 0 {
        return Ok(outcome);
    }
    Ok(outcome.with_error(Error::new(
        ErrorKind::Partial,
        format!("{failed} of {} services were not exported", services.len()),
    )))
}
