use serde_json::{Value, json};

use super::{ApplyArgs, Place, change_item, change_text};
use crate::commands::{Limit, any_changed, has_changed, many_list, problem, problem_text};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{EXIT_CHANGES_PENDING, Error, ErrorKind, Result};
use crate::core::output::{Outcome, line};
use crate::core::runtime::{Runtime, in_parallel};
use crate::settings::directory::{exported_services, load};
use crate::settings::{self, APPS, Action, Change, Files, Plan, Reason, Sent, Target};

pub const DEFAULT_LIMIT: usize = 500;

/// A service with its files, and the app as it is now.
struct Planned<'s> {
    service: &'s Service,
    /// `Err` when the app could not be read.
    app: Result<(Box<dyn Target>, Plan)>,
}

struct All<'s> {
    services: Vec<Planned<'s>>,
    warnings: Vec<String>,
}

/// Reads and checks all files, then reads all apps, then compares. A mistake in a file stops everything, before
/// anything is sent.
fn plan<'r>(place: &Place, runtime: &'r Runtime) -> Result<All<'r>> {
    let selected = runtime
        .config()?
        .select_many(&APPS, &place.scope.services)?;
    let is_named = !place.scope.services.is_empty();
    let mut with_files: Vec<(&Service, Files)> = Vec::new();
    let mut warnings = Vec::new();
    for service in &selected {
        match load(&place.dir, service)? {
            Some(files) => with_files.push((service, files)),
            None if is_named => return Err(no_export(place, &service.name)),
            None => warnings.push(format!(
                "There is no export of {} in the directory",
                service.name
            )),
        }
    }
    if with_files.is_empty() {
        return Err(no_export(place, "any configured service"));
    }
    if !is_named {
        let is_unknown = |name: &String| !selected.iter().any(|service| service.name == *name);
        for name in exported_services(&place.dir)?
            .into_iter()
            .filter(is_unknown)
        {
            warnings.push(format!(
                "The directory has settings for {name}, and no such service is in use here"
            ));
        }
    }
    for (service, files) in &with_files {
        settings::check(service.app, files).map_err(|error| in_service(service, error))?;
    }
    // Jackett can restart, and the tests of the other apps need it.
    with_files.sort_by_key(|(service, _)| service.app == App::Jackett);
    let apps = in_parallel(&with_files, |(service, files)| {
        settings::read(runtime, service, files)
    });
    let mut services = Vec::new();
    for ((service, files), app) in with_files.iter().zip(apps) {
        let app = match app {
            Ok(target) => {
                let plan = target.plan(runtime, files);
                let plan = plan.map_err(|error| in_service(service, error))?;
                warnings.extend(
                    plan.warnings
                        .iter()
                        .map(|text| format!("{}: {text}", service.name)),
                );
                Ok((target, plan))
            }
            Err(error) => Err(error),
        };
        services.push(Planned { service, app });
    }
    Ok(All { services, warnings })
}

fn in_service(service: &Service, error: Error) -> Error {
    Error {
        message: format!("{}: {}", service.name, error.message),
        ..error
    }
}

fn no_export(place: &Place, name: &str) -> Error {
    Error::new(
        ErrorKind::NotFound,
        format!("There is no export of {name} in {}", place.dir.display()),
    )
    .with_hint("Make one with: mediactl config export --dir <directory>")
}

impl All<'_> {
    fn changes(&self) -> impl Iterator<Item = (&str, &Change)> {
        self.services.iter().flat_map(|planned| {
            let plan = planned.app.as_ref().ok().map(|(_, plan)| plan);
            let changes = plan.into_iter().flat_map(|plan| &plan.changes);
            changes.map(|change| (planned.service.name.as_str(), change))
        })
    }
}

fn warning_lines(warnings: &[String]) -> impl Iterator<Item = String> {
    warnings.iter().map(|text| format!("! {}", line(text)))
}

/// The list with `services` and `warnings`, and the lines of the services that failed.
fn listed(
    services: &[&Service],
    results: &[Result<()>],
    warnings: &[String],
    items: Vec<Value>,
    total: usize,
) -> Result<(Value, Vec<String>)> {
    let mut data = many_list(services, results, items, total)?;
    data["warnings"] = warnings.into();
    let failed = services
        .iter()
        .zip(results)
        .filter_map(|(service, result)| {
            let error = result.as_ref().err()?;
            Some(format!("{}  FAILED\n{}", service.name, problem_text(error)))
        });
    Ok((data, failed.collect()))
}

pub fn diff(place: &Place, limit: &Limit<DEFAULT_LIMIT>, runtime: &Runtime) -> Result<Outcome> {
    let all = plan(place, runtime)?;
    let services: Vec<&Service> = all.services.iter().map(|planned| planned.service).collect();
    let results: Vec<Result<()>> = all
        .services
        .iter()
        .map(|planned| planned.app.as_ref().map(|_| ()).map_err(Clone::clone))
        .collect();
    let (changes, total) = limit.cut(all.changes().collect());
    let items = changes
        .iter()
        .map(|(service, change)| change_item(service, change))
        .collect();
    let (data, failed) = listed(&services, &results, &all.warnings, items, total)?;
    let mut lines: Vec<String> = changes
        .iter()
        .map(|(service, change)| change_text(service, change))
        .collect();
    if changes.len() < total {
        lines.push(format!(
            "{} more. Add --limit for more",
            total - changes.len()
        ));
    }
    if total == 0 && failed.is_empty() {
        lines.push("No difference".to_owned());
    }
    lines.extend(failed);
    lines.extend(warning_lines(&all.warnings));
    let outcome = Outcome::new(data, lines.join("\n"));
    Ok(if total == 0 {
        outcome
    } else {
        outcome.with_exit(EXIT_CHANGES_PENDING)
    })
}

pub fn run(args: &ApplyArgs, runtime: &Runtime) -> Result<Outcome> {
    if !args.yes {
        return Err(Error::new(
            ErrorKind::InputRequired,
            "This changes settings in the apps, and --yes is not there. Nothing was sent",
        )
        .with_hint("Look at the changes with mediactl config diff, then add --yes"));
    }
    let mut all = plan(&args.place, runtime)?;
    if !args.allow_scripts {
        all.skip(Reason::RunsProgram, |change| change.runs_program);
    }
    if !args.allow_access {
        all.skip(Reason::ChangesAccess, |change| change.changes_access);
    }
    let shown: Vec<String> = all
        .changes()
        .map(|(service, change)| change_text(service, change))
        .collect();
    if !shown.is_empty() {
        runtime.note(&format!("The plan:\n{}", shown.join("\n")));
    }
    let mut done = Done::default();
    let mut services = Vec::new();
    let mut results = Vec::new();
    for planned in all.services {
        services.push(planned.service);
        results.push(
            planned
                .app
                .map(|(target, plan)| done.send_all(runtime, planned.service, target, plan)),
        );
    }
    let total = done.items.len();
    let (mut data, failed) = listed(&services, &results, &all.warnings, done.items, total)?;
    data["changed"] = any_changed(done.changed).into();
    if total == 0 && failed.is_empty() {
        done.lines.push("No difference".to_owned());
    }
    let is_partial = done.incomplete > 0 || !failed.is_empty();
    let mut lines = done.lines;
    let message = format!(
        "{} of {total} items are not as the files say, and {} services could not be read",
        done.incomplete,
        failed.len()
    );
    lines.extend(failed);
    lines.extend(warning_lines(&all.warnings));
    let outcome = Outcome::new(data, lines.join("\n"));
    if !is_partial {
        return Ok(outcome);
    }
    Ok(outcome.with_error(
        Error::new(ErrorKind::Partial, message)
            .with_hint("Each item has its reason and its problem"),
    ))
}

impl All<'_> {
    /// Leaves out what needs a flag that is not there.
    fn skip(&mut self, reason: Reason, needs_flag: impl Fn(&Change) -> bool) {
        let plans = self
            .services
            .iter_mut()
            .filter_map(|planned| planned.app.as_mut().ok());
        for change in plans.flat_map(|(_, plan)| &mut plan.changes) {
            if needs_flag(change) && change.action != Action::Skip {
                change.action = Action::Skip;
                change.reason = Some(reason);
            }
        }
    }
}

#[derive(Default)]
struct Done {
    items: Vec<Value>,
    lines: Vec<String>,
    changed: Vec<Option<bool>>,
    /// Items that are not as the file says.
    incomplete: usize,
}

impl Done {
    fn send_all(
        &mut self,
        runtime: &Runtime,
        service: &Service,
        mut target: Box<dyn Target>,
        plan: Plan,
    ) {
        let mut is_stopped = false;
        for mut change in plan.changes {
            let mut result = Ok(());
            let mut changed = Some(false);
            if change.action != Action::Skip && is_stopped {
                change.reason = Some(Reason::Stopped);
            } else if change.action != Action::Skip {
                let sent = target.send(runtime, &change);
                changed = has_changed(&sent);
                result = match sent {
                    Ok(Sent::Done) => Ok(()),
                    Ok(Sent::Partly(error)) => Err(error),
                    Ok(Sent::Disabled(error)) => {
                        change.reason = Some(Reason::TestFailed);
                        change.warnings.push(
                            "It is saved, but switched off, because its test failed".to_owned(),
                        );
                        // Checked in both versions: it keeps the empty list of categories in memory.
                        if service.app == App::Radarr && change.area == "indexer" {
                            change.warnings.push(
                                "Radarr can remember the failed test of an indexer. Fix the cause, restart Radarr, then apply again".to_owned(),
                            );
                        }
                        Err(error)
                    }
                    Err(error) => {
                        is_stopped = is_app_gone(error.kind);
                        Err(error)
                    }
                };
            }
            self.add(&service.name, &change, changed, &result);
        }
    }

    fn add(&mut self, service: &str, change: &Change, changed: Option<bool>, result: &Result<()>) {
        self.changed.push(changed);
        self.incomplete += usize::from(changed != Some(true) || result.is_err());
        let mut item = change_item(service, change);
        item["changed"] = json!(changed);
        item["problem"] = problem(result);
        self.items.push(item);
        let done = match changed {
            Some(true) if result.is_ok() => "done",
            Some(true) => "PARTLY DONE",
            Some(false) => "NOT DONE",
            None => "NOT KNOWN",
        };
        let mut text = format!("{done}  {}", change_text(service, change));
        if let Err(error) = result {
            text = format!("{text}\n{}", problem_text(error));
        }
        self.lines.push(text);
    }
}

/// The next request would fail in the same way, or the state of the app is not known.
const fn is_app_gone(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::Unreachable
            | ErrorKind::Timeout
            | ErrorKind::Auth
            | ErrorKind::Tls
            | ErrorKind::UnknownOutcome
    )
}
