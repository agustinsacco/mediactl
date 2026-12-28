//! The questions that a person gets. They only fill the plan: saving and testing is the same for everybody.

use super::plan::Plan;
use super::{check_name, find_service, has_source, service_url};
use crate::core::app::App;
use crate::core::config::Config;
use crate::core::error::Result;
use crate::core::output::line;
use crate::core::runtime::Runtime;
use crate::core::secret::read_store;
use crate::discovery;

pub fn ask(runtime: &Runtime, current: Option<&Config>, no_discover: bool) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut found_any = false;
    if !no_discover {
        runtime.note("Looking for media apps on this machine...");
        for found in discovery::discover(runtime, &[])? {
            let Some(url) = found.url.as_deref().filter(|_| found.reachable) else {
                continue;
            };
            found_any = true;
            let already = current.is_some_and(|config| {
                config.all_services().iter().any(|service| {
                    service.app == found.app
                        && (service.url == url || found.also_at.contains(&service.url))
                })
            });
            if already {
                runtime.note(&format!("{} at {url} is configured.", found.app.title()));
            } else if confirm(
                runtime,
                &format!("Add {} at {url}?", found.app.title()),
                true,
            )? {
                plan.add_found(current, &found);
            }
        }
        if !found_any {
            runtime.note("Found none.");
        }
    }
    while confirm(
        runtime,
        "Add an app at another address?",
        !found_any && plan.services.is_empty(),
    )? {
        ask_service(runtime, current, &mut plan)?;
    }
    ask_secrets(runtime, current, &mut plan)?;
    Ok(plan)
}

/// `y`, `n`, or Enter for the default.
fn confirm(runtime: &Runtime, question: &str, default: bool) -> Result<bool> {
    let choices = if default { "[Y/n]" } else { "[y/N]" };
    loop {
        match runtime
            .prompt(&format!("{question} {choices}"))?
            .to_lowercase()
            .as_str()
        {
            "" => return Ok(default),
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => runtime.note("Answer y or n."),
        }
    }
}

fn ask_service(runtime: &Runtime, current: Option<&Config>, plan: &mut Plan) -> Result<()> {
    let names = App::ALL.map(App::as_str).join(", ");
    let app = loop {
        let answer = runtime.prompt(&format!("Which app? ({names})"))?;
        match App::parse(&answer.to_lowercase()) {
            Some(app) => break app,
            None => runtime.note("Type one of the names."),
        }
    };
    let port = crate::adapters::adapter(app).port();
    let url = loop {
        let answer = runtime.prompt(&format!("Address, for example http://192.0.2.10:{port}:"))?;
        match service_url(app, &answer) {
            Ok(url) => break url,
            Err(error) => runtime.note(&error.message),
        }
    };
    let name = loop {
        let answer = runtime.prompt(&format!("Name [{app}]:"))?;
        let name = if answer.is_empty() {
            app.to_string()
        } else {
            answer
        };
        let is_taken = find_service(current, &name).is_some()
            || plan.services.iter().any(|item| item.name == name);
        match check_name(&name) {
            Err(error) => runtime.note(&error.message),
            Ok(()) if is_taken => runtime.note("This name is in use. Take another one."),
            Ok(()) => break name,
        }
    };
    plan.add(&name, app, &url, None);
    if let Some(added) = plan.services.last_mut() {
        added.needs_login =
            discovery::identify(runtime, app, &url).is_some_and(|found| found.needs_login);
    }
    Ok(())
}

/// Asks for the secrets of each new service, and for the required ones that are missing in the old ones.
fn ask_secrets(runtime: &Runtime, current: Option<&Config>, plan: &mut Plan) -> Result<()> {
    let store = read_store(&runtime.config_file()?)?;
    let mut offered = Plan {
        services: Vec::new(),
        ..Plan::default()
    };
    std::mem::swap(&mut offered.services, &mut plan.services);
    offered.use_local_keys(runtime, current)?;
    std::mem::swap(&mut offered.services, &mut plan.services);

    let new = plan.services.iter().map(|item| {
        (
            item.name.clone(),
            item.app,
            item.url.clone(),
            true,
            item.needs_login,
        )
    });
    let old = current
        .into_iter()
        .flat_map(Config::services)
        .map(|item| (item.name.clone(), item.app, item.url.clone(), false, false));
    let targets: Vec<(String, App, String, bool, bool)> = new.chain(old).collect();
    for (name, app, url, is_new, needs_login) in targets {
        for item in app
            .secret_fields()
            .iter()
            .filter(|item| is_new || item.required)
        {
            let label = format!("{name}.{}", item.field);
            let is_set = match find_service(current, &name) {
                Some(service) => has_source(runtime, service, item.field, &store),
                None => {
                    store.contains_key(&label)
                        || runtime
                            .env
                            .get(&crate::core::secret::env_name(&name, item.field.as_str()))
                            .is_some()
                }
            };
            if is_set {
                continue;
            }
            let local = offered.references.iter().find(|(other, _)| *other == label);
            if let Some((_, reference)) = local {
                let place = line(&reference.place().unwrap_or_default());
                if confirm(
                    runtime,
                    &format!("Read {label} from {place}, and send it to {url}?"),
                    true,
                )? {
                    plan.references.push((label, reference.clone()));
                    continue;
                }
            }
            runtime.note(item.place);
            let optional = if item.required || needs_login {
                "Enter to do it later"
            } else {
                "optional, Enter to skip"
            };
            if let Some(value) = runtime.prompt_secret(&format!("{label} ({optional}):"))? {
                match crate::commands::secret::check_value(&label, value.expose()) {
                    Ok(()) => plan.secrets.push((label, value)),
                    Err(error) => runtime.note(&error.message),
                }
            }
        }
    }
    Ok(())
}
