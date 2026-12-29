//! What `init` is going to change, and how it is written in one step.

use serde_json::Value;

use super::{check_name, find_service, has_source};
use crate::adapters::adapter;
use crate::commands::secret;
use crate::core::app::App;
use crate::core::config::{Config, Service};
use crate::core::config_edit::ConfigEditor;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::ConfigLock;
use crate::core::runtime::Runtime;
use crate::core::secret::{Secret, SecretRef, Store, change_store, read_store};
use crate::discovery::{self, Found, LocalKey};

#[derive(Default)]
pub struct Plan {
    pub services: Vec<PlannedService>,
    /// `<service>.<field>`, and where its value is.
    pub references: Vec<(String, SecretRef)>,
    /// `<service>.<field>`, and the value for the secret store.
    pub secrets: Vec<(String, Secret)>,
}

pub struct PlannedService {
    pub name: String,
    pub app: App,
    pub url: String,
    /// The app refused a call without a login.
    pub needs_login: bool,
    /// Only for an app that does not give its log over HTTP.
    pub logs: Option<Value>,
    /// Key files that discovery found for exactly this app.
    pub local_keys: Vec<LocalKey>,
}

/// The state after the plan, or after a dry run what it would be.
pub struct Applied {
    pub config: Config,
    pub store: Store,
    pub would_change: bool,
}

impl Plan {
    pub fn add(&mut self, name: &str, app: App, url: &str, found: Option<&Found>) {
        self.services.push(PlannedService {
            name: name.to_owned(),
            app,
            url: url.to_owned(),
            needs_login: found.is_some_and(|found| found.needs_login),
            logs: found
                .filter(|_| !adapter(app).has_api_logs())
                .and_then(|found| found.source.logs()),
            local_keys: found
                .map(|found| found.local_keys.clone())
                .unwrap_or_default(),
        });
    }

    /// The name of an app that the config or this plan has already.
    pub fn known_name(&self, current: Option<&Config>, found: &Found) -> Option<String> {
        let is_known = |app: App, known: &str| {
            app == found.app
                && (found.url.as_deref() == Some(known)
                    || found.also_at.iter().any(|other| other == known))
        };
        let configured = current
            .map(Config::all_services)
            .unwrap_or_default()
            .iter()
            .find(|service| {
                is_known(service.app, &service.url)
                    || service
                        .also_known_as
                        .iter()
                        .any(|other| is_known(service.app, other))
            });
        let planned = || {
            self.services
                .iter()
                .find(|item| is_known(item.app, &item.url))
        };
        configured
            .map(|service| service.name.clone())
            .or_else(|| planned().map(|item| item.name.clone()))
    }

    /// Adds an app that answered, unless the config has it already. Returns its name in the config.
    pub fn add_found(&mut self, current: Option<&Config>, found: &Found) -> Option<String> {
        let url = found.url.as_deref().filter(|_| found.reachable)?;
        if let Some(name) = self.known_name(current, found) {
            return Some(name);
        }
        let is_free = |name: &str| {
            find_service(current, name).is_none()
                && self.services.iter().all(|item| item.name != name)
        };
        let name = std::iter::once(found.app.to_string())
            .chain((2..1000).map(|number| format!("{}-{number}", found.app)))
            .find(|name| is_free(name))?;
        self.add(&name, found.app, url, Some(found));
        Some(name)
    }

    /// Points at the key file of the app for each secret that has no other source.
    pub fn use_local_keys(&mut self, runtime: &Runtime, current: Option<&Config>) -> Result<()> {
        let references = self.local_keys(runtime, current)?;
        self.references.extend(references);
        Ok(())
    }

    /// The secrets without another source, each with the key file of its app that holds it.
    pub fn local_keys(
        &self,
        runtime: &Runtime,
        current: Option<&Config>,
    ) -> Result<Vec<(String, SecretRef)>> {
        let home = runtime.env.home()?;
        let store = read_store(&runtime.config_file()?)?;
        let mut references = Vec::new();
        let configured = current.map(Config::all_services).unwrap_or_default();
        let new = self
            .services
            .iter()
            .filter(|item| find_service(current, &item.name).is_none());
        let targets = configured
            .iter()
            .map(|service| (&service.name, service.app, &service.url, &[][..]))
            .chain(new.map(|item| (&item.name, item.app, &item.url, item.local_keys.as_slice())));
        for (name, app, url, found) in targets {
            // The common places belong to an app on this machine, not to one with the same type elsewhere.
            let common = if found.is_empty() && discovery::is_loopback(url) {
                discovery::local_keys(adapter(app), Some(url), None, Some(&home))
            } else {
                found.to_vec()
            };
            for key in common.into_iter().filter(|key| key.readable) {
                let label = format!("{name}.{}", key.field);
                let has_reference = self.references.iter().any(|(other, _)| *other == label);
                let has_value = self.secrets.iter().any(|(other, _)| *other == label);
                let service = find_service(current, name);
                let has_other = has_source(runtime, name, service, key.field, &store);
                if !has_reference && !has_value && !has_other {
                    references.push((label, key.reference));
                }
            }
        }
        Ok(references)
    }

    /// Checks the whole plan before the first write, so a conflict changes nothing.
    pub fn apply(&self, runtime: &Runtime, replace: bool, dry_run: bool) -> Result<Applied> {
        let path = runtime.config_file()?;
        let is_empty =
            self.services.is_empty() && self.references.is_empty() && self.secrets.is_empty();
        // Without a change there is no reason to create a directory.
        let lock = if dry_run || is_empty {
            None
        } else {
            Some(ConfigLock::acquire(&path)?)
        };
        let mut editor = ConfigEditor::open(&path)?;
        for service in &self.services {
            service.write(&mut editor, replace)?;
        }
        for (name, reference) in &self.references {
            write_reference(&mut editor, name, reference, replace)?;
        }
        let config = editor.result()?;
        let mut store = read_store(&path)?;
        let before = store.clone();
        for (name, value) in &self.secrets {
            let (service, field) = secret::find(&config, name)?;
            secret::refuse_configured(service, field, &path)?;
            if store.get(name).is_some_and(|old| old != value.expose()) && !replace {
                return Err(conflict(format!(
                    "There is already another value for {name}"
                )));
            }
            store.insert(name.clone(), value.expose().to_owned());
        }
        let would_change = editor.is_changed() || store != before;
        if let Some(lock) = &lock {
            editor.save(lock)?;
            change_store(lock, &path, |current| current.clone_from(&store))?;
        }
        Ok(Applied {
            config,
            store,
            would_change,
        })
    }
}

impl PlannedService {
    fn write(&self, editor: &mut ConfigEditor, replace: bool) -> Result<()> {
        check_name(&self.name)?;
        let config = editor.result()?;
        if let Some(existing) = find_service(Some(&config), &self.name) {
            self.check_existing(existing, replace)?;
            if existing.url == self.url {
                return Ok(());
            }
        }
        editor.set_service(&self.name, self.app, &self.url)?;
        let has_logs =
            find_service(Some(&config), &self.name).is_some_and(|service| service.logs.is_some());
        match &self.logs {
            Some(logs) if !has_logs => editor.set_logs(&self.name, logs),
            _ => Ok(()),
        }
    }

    fn check_existing(&self, existing: &Service, replace: bool) -> Result<()> {
        if existing.app != self.app {
            return Err(conflict(format!(
                "{} is already {}",
                self.name,
                existing.app.title()
            )));
        }
        if existing.url != self.url && !replace {
            return Err(conflict(format!(
                "{} is already set to {}",
                self.name, existing.url
            )));
        }
        Ok(())
    }
}

fn write_reference(
    editor: &mut ConfigEditor,
    name: &str,
    reference: &SecretRef,
    replace: bool,
) -> Result<()> {
    let config = editor.result()?;
    let (service, field) = secret::find(&config, name)?;
    match service.secrets.get(&field) {
        Some(old) if old == reference => Ok(()),
        Some(_) if !replace => Err(conflict(format!("{name} already has a source"))),
        _ => editor.set_secret(&service.name, field, reference),
    }
}

fn conflict(message: String) -> Error {
    Error::new(ErrorKind::Conflict, message)
        .with_hint("Use --replace to change it, or another name.")
}
