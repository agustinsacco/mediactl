use serde_json::{Value, json};

use super::meta::{CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::{ManyServices, problem, problem_text};
use crate::adapters::{adapter, is_older};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{EXIT_PROBLEMS_FOUND, Error, ErrorKind, Result};
use crate::core::output::{Outcome, columns, list};
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::secret;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "doctor",
    description: "Test every configured service: address, credential, version, file permissions. Exits 20 when a test fails",
    mutating: false,
    scope: Scope::Many(&App::ALL),
    output: Output::List {
        item: ITEM,
        also: ALSO,
    },
    example: &["--service", "radarr"],
}];

const ITEM: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("type", "string", "The app"),
    field("url", "string", "The address that was tested"),
    field(
        "ok",
        "boolean",
        "Whether the address and the credential work",
    ),
    field(
        "version",
        "string|null",
        "null when the app did not tell it. A Jackett with an admin password needs that password in the config",
    ),
    field(
        "warnings",
        "array",
        "Things to improve: kind (weak_secret, old_version), message",
    ),
    PROBLEM,
];

const ALSO: &[Field] = &[
    field("ok", "boolean", "Whether every test passed"),
    field("files", "array", "The files of mediactl: path, ok, problem"),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(flatten)]
    scope: ManyServices,
}

/// The test of one service.
pub struct Check {
    pub service: String,
    pub app: App,
    url: String,
    warnings: Vec<(&'static str, String)>,
    pub result: Result<Option<String>>,
}

impl Check {
    fn new(runtime: &Runtime, service: &Service) -> Self {
        let result = adapter(service.app).check(runtime, service);
        let mut warnings = weak_secrets(runtime, service);
        let oldest = adapter(service.app).oldest_supported();
        if let Ok(Some(version)) = &result
            && is_older(version, oldest)
        {
            let title = service.app.title();
            warnings.push((
                "old_version",
                format!("{title} {version} is older than {oldest}, the oldest version that mediactl supports"),
            ));
        }
        Self {
            service: service.name.clone(),
            app: service.app,
            url: service.url.clone(),
            warnings,
            result,
        }
    }

    pub fn to_value(&self) -> Value {
        let warnings: Vec<Value> = self
            .warnings
            .iter()
            .map(|(kind, message)| json!({ "kind": kind, "message": message }))
            .collect();
        json!({
            "service": self.service,
            "type": self.app.as_str(),
            "url": self.url,
            "ok": self.result.is_ok(),
            "version": self.result.as_ref().ok().cloned().flatten(),
            "warnings": warnings,
            "problem": problem(&self.result),
        })
    }

    pub fn needs_login(&self) -> bool {
        matches!(&self.result, Err(error) if error.kind == ErrorKind::Auth)
    }
}

fn weak_secrets(runtime: &Runtime, service: &Service) -> Vec<(&'static str, String)> {
    service
        .app
        .secret_fields()
        .iter()
        .filter(|item| item.field.is_hidden())
        .filter(|item| {
            // A secret that can't be read is the problem of the test itself.
            matches!(runtime.secret(service, item.field), Ok(Some(secret)) if secret.is_weak())
        })
        .map(|item| {
            let message = format!(
                "{} is shorter than 6 characters. It is easy to guess, and it can't be hidden everywhere in the output",
                item.field
            );
            ("weak_secret", message)
        })
        .collect()
}

/// Tests the services at the same time. `init` uses it too.
pub fn check_services(runtime: &Runtime, services: &[&Service]) -> Vec<Check> {
    in_parallel(services, |service| Check::new(runtime, service))
}

/// One line for each test, then the problems and warnings.
pub fn checks_text(checks: &[Check]) -> String {
    let rows: Vec<Vec<String>> = checks
        .iter()
        .map(|check| {
            let version = check.result.as_ref().ok().and_then(Option::as_deref);
            vec![
                if check.result.is_ok() { "ok" } else { "FAIL" }.to_owned(),
                check.service.clone(),
                version.unwrap_or("-").to_owned(),
                check.url.clone(),
            ]
        })
        .collect();
    let mut lines = vec![columns(&rows)];
    for check in checks {
        let warnings = check
            .warnings
            .iter()
            .map(|(_, message)| format!("  ! {message}"));
        let problem = check.result.as_ref().err().map(problem_text);
        let notes: Vec<String> = problem.into_iter().chain(warnings).collect();
        if !notes.is_empty() {
            lines.push(format!("{}:", check.service));
            lines.extend(notes);
        }
    }
    lines.join("\n")
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let config_file = runtime.config_file()?;
    // Reading the config checks who can change it. An unsafe one ends the command, because it must not be used.
    let services = runtime
        .config()?
        .select_many(&App::ALL, &args.scope.services)?;
    let store = secret::read_store(&config_file).map(drop);
    let store_path = secret::store_path(&config_file);
    let mut files = vec![json!({ "path": config_file, "ok": true, "problem": null })];
    if store.is_err() || store_path.exists() {
        files.push(json!({ "path": store_path, "ok": store.is_ok(), "problem": problem(&store) }));
    }
    let checks = check_services(runtime, &services);
    let ok = store.is_ok() && checks.iter().all(|check| check.result.is_ok());

    let mut data = list(checks.iter().map(Check::to_value).collect(), checks.len());
    data["ok"] = ok.into();
    data["files"] = files.into();
    let store_problem = store
        .as_ref()
        .err()
        .map(|error: &Error| format!("\nfiles:\n{}", problem_text(error)));
    let text = checks_text(&checks) + &store_problem.unwrap_or_default();
    Ok(Outcome::new(data, text).with_exit(if ok { 0 } else { EXIT_PROBLEMS_FOUND }))
}
