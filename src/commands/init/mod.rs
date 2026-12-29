//! `init`: a wizard for people, flags for everybody else. Both fill the same plan.

mod plan;
mod wizard;

use serde_json::{Value, json};

use plan::Plan;

use super::doctor::{Check, check_services, checks_text};
use super::meta::{CHANGED, CommandMeta, Field as OutputField, Output, Scope, field};
use super::secret;
use crate::adapters::adapter;
use crate::core::app::{App, Field};
use crate::core::config::{Config, Service, is_service_name, normalize_url};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::Outcome;
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::secret::{Secret, SecretRef, Store, env_name};
use crate::discovery;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "init",
    description: "Create or extend the config. In a terminal it asks. Otherwise use --yes, --add and --secret-ref. Safe to run again: it changes no entry without --replace",
    mutating: true,
    scope: Scope::None,
    output: Output::Object(OUTPUT),
    example: &[
        "--add",
        "radarr=http://192.0.2.10:7878",
        "--secret-ref",
        "radarr.api_key=env:RADARR_API_KEY",
    ],
}];

const OUTPUT: &[OutputField] = &[
    CHANGED,
    field(
        "would_change",
        "boolean",
        "With --dry-run: whether the same call without it changes something. Else the same as changed",
    ),
    field(
        "ready",
        "boolean",
        "Whether every service works. false with --dry-run",
    ),
    field("path", "string", "The config file"),
    field(
        "services",
        "array",
        "Everything in the config: name, type, url",
    ),
    field(
        "missing",
        "array",
        "Secrets that are still needed: name, where, command, env",
    ),
    field(
        "checks",
        "array",
        "The same items as in doctor. Empty with --dry-run",
    ),
    field(
        "next_steps",
        "array",
        "What to do now, one text for each step",
    ),
];

const SECRET_REF_HELP: &str = r#"Where a secret is: env:VAR, file:/path, or a JSON object such as {"command":["op","read","..."]}. Never the secret itself"#;
const SECRETS_STDIN_HELP: &str =
    r#"Store the secrets of a JSON object on stdin: {"radarr.api_key":"..."}"#;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Add every app that discovery finds, without questions
    #[arg(short, long)]
    yes: bool,
    /// Add an app by its address. The name starts with the app, such as radarr-4k. Repeat for more
    #[arg(long, value_name = "NAME=URL")]
    add: Vec<String>,
    #[arg(long, value_name = "NAME.FIELD=REF", help = SECRET_REF_HELP)]
    secret_ref: Vec<String>,
    #[arg(long, help = SECRETS_STDIN_HELP)]
    secrets_stdin: bool,
    /// Read keys from the apps' own files on this machine, each time they are needed
    #[arg(long)]
    local_keys: bool,
    /// Do not look for apps
    #[arg(long)]
    no_discover: bool,
    /// Let --add, --secret-ref and --secrets-stdin change what is there
    #[arg(long)]
    replace: bool,
    /// Show what would be written, and write nothing
    #[arg(long)]
    dry_run: bool,
}

impl Args {
    /// Whether the flags say what to do, so that nothing has to be asked.
    fn is_unattended(&self) -> bool {
        self.yes || self.secrets_stdin || !self.add.is_empty() || !self.secret_ref.is_empty()
    }
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    if !args.is_unattended() && !runtime.interactive {
        return Err(Error::new(ErrorKind::InputRequired, "init has questions, and there is no terminal to ask").with_hint(
            "Look first: mediactl discover. Then run: mediactl init --yes, or mediactl init --add radarr=http://<address>:7878",
        ));
    }
    let current = runtime.optional_config()?;
    let plan = if args.is_unattended() {
        plan_from_flags(args, runtime, current)?
    } else {
        wizard::ask(runtime, current, args.no_discover)?
    };
    let applied = plan.apply(runtime, args.replace, args.dry_run)?;
    runtime.keep_names(&applied.config);
    let services: Vec<&Service> = applied.config.services().collect();
    let checks = if args.dry_run {
        Vec::new()
    } else {
        check_services(runtime, &services)
    };
    let wanting = wanting_login(runtime, &services, &checks);
    let missing = find_missing(runtime, &services, &applied.store, &wanting);
    outcome(args, runtime, &applied, &services, &checks, &missing)
}

/// Splits `NAME=VALUE` at the first `=`. The error does not repeat the text.
fn split_pair<'a>(text: &'a str, form: &str) -> Result<(&'a str, &'a str)> {
    text.split_once('=')
        .filter(|(name, value)| !name.is_empty() && !value.is_empty())
        .ok_or_else(|| Error::usage(format!("The value must have the form {form}")))
}

fn plan_from_flags(args: &Args, runtime: &Runtime, current: Option<&Config>) -> Result<Plan> {
    let mut plan = Plan::default();
    // First everything that can be wrong without a request.
    let added: Vec<(&str, &str)> = args
        .add
        .iter()
        .map(|text| split_pair(text, "--add NAME=URL"))
        .collect::<Result<_>>()?;
    for text in &args.secret_ref {
        let (name, reference) = split_pair(text, "--secret-ref NAME.FIELD=REF")?;
        secret::split_name(name)?;
        plan.references
            .push((name.to_owned(), SecretRef::from_flag(reference)?));
    }
    if args.secrets_stdin {
        plan.secrets = read_secrets(runtime)?;
    }
    for (name, address) in added {
        let app = match find_service(current, name) {
            // This works while the app is down, too.
            Some(service) => service.app,
            None => detect_app(runtime, name, address)?,
        };
        plan.add(name, app, &service_url(app, address)?, None);
    }
    if args.yes && !args.no_discover {
        for found in discovery::discover(runtime, &[])? {
            plan.add_found(current, &found);
        }
    }
    if args.local_keys {
        plan.use_local_keys(runtime, current)?;
    }
    Ok(plan)
}

fn find_service<'c>(config: Option<&'c Config>, name: &str) -> Option<&'c Service> {
    config?
        .all_services()
        .iter()
        .find(|service| service.name == name)
}

/// Adds the path of the app when the address has none, for example the RPC path of Transmission.
fn service_url(app: App, address: &str) -> Result<String> {
    let url = normalize_url(address)?;
    let has_path = url
        .splitn(4, '/')
        .nth(3)
        .is_some_and(|path| !path.is_empty());
    Ok(if has_path {
        url
    } else {
        format!("{url}{}", adapter(app).path())
    })
}

fn check_name(name: &str) -> Result<()> {
    if is_service_name(name) {
        return Ok(());
    }
    Err(Error::usage(
        "The name of a service must start with a letter, and has only a-z, 0-9 and \"-\"",
    ))
}

/// The app that the name starts with, else the one that answers at the address.
fn detect_app(runtime: &Runtime, name: &str, address: &str) -> Result<App> {
    check_name(name)?;
    if let Some(app) = App::from_service_name(name) {
        return Ok(app);
    }
    normalize_url(address)?;
    let answers = in_parallel(&App::ALL, |app| {
        let url = service_url(*app, address).ok()?;
        discovery::identify(runtime, *app, &url).map(|_| *app)
    });
    answers.into_iter().flatten().next().ok_or_else(|| {
        Error::usage(format!(
            "No app that mediactl knows answers at the address of {name}"
        ))
        .with_hint(format!(
            "Start the name with the app, for example radarr-{name}"
        ))
    })
}

fn read_secrets(runtime: &Runtime) -> Result<Vec<(String, Secret)>> {
    // The input holds secrets, so no message repeats it.
    let form = || {
        Error::usage("stdin must hold a JSON object of texts")
            .with_hint(r#"Example: {"radarr.api_key":"..."}"#)
    };
    let store: Store = serde_json::from_str(&runtime.read_stdin()?).map_err(|_| form())?;
    let mut secrets = Vec::new();
    for (name, value) in store {
        let value = Secret::new(&value, &runtime.redactor);
        secret::split_name(&name)?;
        secret::check_value(&name, value.expose())?;
        secrets.push((name, value));
    }
    Ok(secrets)
}

/// Whether something gives a value for this field, without reading it. A new service has no entry in the config yet.
fn has_source(
    runtime: &Runtime,
    name: &str,
    service: Option<&Service>,
    field: Field,
    store: &Store,
) -> bool {
    service.is_some_and(|service| service.secrets.contains_key(&field))
        || store.contains_key(&format!("{name}.{field}"))
        || runtime.env.get(&env_name(name, field.as_str())).is_some()
}

/// The names of the services that can run without a login, but want one. A dry run has no checks, so it looks at the
/// app without a credential.
fn wanting_login(runtime: &Runtime, services: &[&Service], checks: &[Check]) -> Vec<String> {
    let wants = in_parallel(services, |service| {
        let is_optional = service
            .app
            .secret_fields()
            .iter()
            .all(|item| !item.required);
        is_optional
            && match checks.iter().find(|check| check.service == service.name) {
                Some(check) => check.needs_login(),
                None => discovery::identify(runtime, service.app, &service.url)
                    .is_some_and(|found| found.needs_login),
            }
    });
    let wanting = services.iter().zip(wants).filter(|(_, wants)| *wants);
    wanting.map(|(service, _)| service.name.clone()).collect()
}

/// The required secrets without a value, and the login of an app that turned out to want one.
fn find_missing(
    runtime: &Runtime,
    services: &[&Service],
    store: &Store,
    wanting_login: &[String],
) -> Vec<Value> {
    let mut missing = Vec::new();
    for service in services {
        let fields = service.app.secret_fields();
        let wants_login = wanting_login.contains(&service.name);
        for item in fields.iter().filter(|item| item.required || wants_login) {
            if has_source(runtime, &service.name, Some(service), item.field, store) {
                continue;
            }
            let name = format!("{}.{}", service.name, item.field);
            missing.push(json!({
                "name": name,
                "where": item.place,
                "command": format!("mediactl secret set {name}"),
                "env": env_name(&service.name, item.field.as_str()),
            }));
        }
    }
    missing
}

fn next_steps(
    services: &[&Service],
    checks: &[Check],
    missing: &[Value],
    dry_run: bool,
) -> Vec<String> {
    if services.is_empty() {
        return vec![
            "Nothing is configured. Add an app: mediactl init --add radarr=http://<address>:7878"
                .into(),
        ];
    }
    if dry_run {
        return vec!["Run the same command without --dry-run".into()];
    }
    if !missing.is_empty() {
        let text = |item: &Value, key: &str| item[key].as_str().unwrap_or_default().to_owned();
        let set = missing
            .iter()
            .map(|item| format!("{}   ({})", text(item, "command"), text(item, "where")));
        return set.chain(["mediactl doctor".to_owned()]).collect();
    }
    if checks.iter().all(|check| check.result.is_ok()) {
        vec!["mediactl status".into()]
    } else {
        vec!["Fix the problems above, then run: mediactl doctor".into()]
    }
}

fn outcome(
    args: &Args,
    runtime: &Runtime,
    applied: &plan::Applied,
    services: &[&Service],
    checks: &[Check],
    missing: &[Value],
) -> Result<Outcome> {
    let path = runtime.config_file()?;
    let steps = next_steps(services, checks, missing, args.dry_run);
    let changed = applied.would_change && !args.dry_run;
    let list: Vec<Value> = services
        .iter()
        .map(|service| json!({ "name": service.name, "type": service.app.as_str(), "url": service.url }))
        .collect();
    let headline = match (args.dry_run, applied.would_change) {
        (true, true) => "Would write",
        (_, false) => "No change to",
        (false, true) => "Saved",
    };
    let mut lines = vec![format!("{headline} {}", path.display())];
    if args.dry_run {
        lines.extend(
            services
                .iter()
                .map(|service| format!("{}  {}", service.name, service.url)),
        );
    } else if !checks.is_empty() {
        lines.push(checks_text(checks));
    }
    lines.push("Next:".into());
    lines.extend(steps.iter().map(|step| format!("  {step}")));
    let data = json!({
        "changed": changed,
        "would_change": applied.would_change,
        "ready": !checks.is_empty() && checks.iter().all(|check| check.result.is_ok()),
        "path": path,
        "services": list,
        "missing": missing,
        "checks": checks.iter().map(Check::to_value).collect::<Vec<_>>(),
        "next_steps": steps,
    });
    Ok(Outcome::new(data, lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_without_a_path_gets_the_one_of_the_app() {
        for (app, address, expected) in [
            (
                App::Transmission,
                "http://h:9091",
                "http://h:9091/transmission/rpc",
            ),
            (
                App::Transmission,
                "http://h:9091/",
                "http://h:9091/transmission/rpc",
            ),
            (
                App::Transmission,
                "http://h/custom/rpc",
                "http://h/custom/rpc",
            ),
            (App::Radarr, "http://h:7878/radarr/", "http://h:7878/radarr"),
        ] {
            assert_eq!(service_url(app, address).unwrap(), expected);
        }
    }
}
