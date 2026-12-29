use serde_json::{Map, Value, json};

use super::meta::{CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::{ManyServices, problem, problem_text};
use crate::adapters::{Report, adapter};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::output::{Outcome, fact, line, list};
use crate::core::runtime::{Runtime, in_parallel};

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "status",
    description: "Show what every service is doing now, with its warnings. A service that is down is in the list, with its problem",
    mutating: false,
    scope: Scope::Many(&App::ALL),
    output: Output::List {
        item: ITEM,
        also: &[field("ok", "boolean", "Whether every service answered")],
    },
    example: &["--output", "text"],
}];

const ITEM: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("type", "string", "The app"),
    field(
        "up",
        "boolean",
        "Whether the app answered and accepted the credential",
    ),
    field("version", "string|null", "null when it is not known"),
    field(
        "version_note",
        "string|null",
        "Why the version is not known, when there is a reason: Jackett tells it only after a login with its admin password, and doctor does that",
    ),
    field(
        "facts",
        "object",
        "Numbers of this app, such as queued, free_bytes, streams or active_jobs",
    ),
    field("warnings", "array", "Texts, mostly the app's own"),
    PROBLEM,
];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    scope: ManyServices,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let services = runtime
        .config()?
        .select_many(&App::ALL, &args.scope.services)?;
    // The services are independent: one that is down must not hide the others.
    let reports = in_parallel(&services, |service| {
        adapter(service.app).report(runtime, service)
    });
    let ok = reports.iter().all(Result::is_ok);
    let pairs = || services.iter().zip(&reports);
    let items: Vec<Value> = pairs()
        .map(|(service, report)| item(service, report))
        .collect();
    let text: Vec<String> = pairs()
        .map(|(service, report)| lines(service, report))
        .collect();
    let mut data = list(items, services.len());
    data["ok"] = ok.into();
    Ok(Outcome::new(data, text.join("\n")))
}

fn item(service: &Service, report: &Result<Report>) -> Value {
    let known = report.as_ref().ok();
    json!({
        "service": service.name,
        "type": service.app.as_str(),
        "up": report.is_ok(),
        "version": known.and_then(|report| report.version.as_deref()),
        "version_note": known.and_then(|report| report.version_note.as_deref()),
        "facts": known.map_or_else(Map::new, |report| report.facts.clone()),
        "warnings": known.map_or(&[][..], |report| &report.warnings),
        "problem": problem(report),
    })
}

fn lines(service: &Service, report: &Result<Report>) -> String {
    match report {
        Err(error) => format!("{}  DOWN\n{}", service.name, problem_text(error)),
        Ok(report) => {
            let mut parts = vec![service.name.clone(), "up".to_owned()];
            parts.extend(report.version.as_deref().map(line));
            parts.extend(
                report
                    .facts
                    .iter()
                    .filter(|(_, value)| !value.is_null() && **value != json!([]))
                    .map(|(key, value)| fact(key, value)),
            );
            let mut lines = vec![parts.join("  ")];
            lines.extend(
                report
                    .version_note
                    .as_deref()
                    .map(|note| format!("  version not known: {}", line(note))),
            );
            lines.extend(
                report
                    .warnings
                    .iter()
                    .map(|text| format!("  ! {}", line(text))),
            );
            lines.join("\n")
        }
    }
}
