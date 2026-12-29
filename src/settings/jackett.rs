//! The server settings and the indexers of Jackett. Both need the cookie of the admin login.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::directory::is_file_id;
use super::value::{
    compare, hidden, is_empty, is_marker, is_private_name, marker, normal, plain_secret,
};
use super::{
    Action, Change, Exported, Files, INDEXERS, Plan, Reason, STATE_COMMAND, Sent, Target,
    after_write, bad_file, object, only_in_app, read_back, runs_program, split, unknown_settings,
};
use crate::adapters::jackett::{JackettAdmin, management_login};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{Method, Request, segment};
use crate::core::runtime::Runtime;

const SERVER: &str = "/api/v2.0/server/config";
const LIST: &str = "/api/v2.0/indexers";

/// Facts about the server, and where it listens: after a change of those, mediactl and the other apps would lose it.
const NOT_SETTINGS: &[&str] = &[
    "notices",
    "app_version",
    "can_run_netcore",
    "port",
    "external",
    "local_bind_address",
    "basepathoverride",
];

/// The logins of Jackett itself. Without the key in the app, nothing would hold back the addresses that it goes to.
const OWN_LOGINS: [&str; 2] = ["api_key", "password"];

/// The settings that decide where a secret goes, and the secrets that go there.
const ADDRESSES: [(&[&str], &[&str]); 3] = [
    // The links of a search begin with it and carry the key.
    (&["baseurloverride"], &["api_key"]),
    (
        &["proxy_type", "proxy_url", "proxy_port"],
        &["proxy_username", "proxy_password"],
    ),
    (&["omdburl"], &["omdbkey"]),
];

/// Jackett sends the requests of its indexers through these, with their logins.
const INDEXER_ROUTE: [&str; 4] = ["proxy_type", "proxy_url", "proxy_port", "flaresolverrurl"];

/// Where the logins go that Jackett has or gets later, and whether another web page can use its API.
const ACCESS: [&str; 7] = [
    "baseurloverride",
    "cors",
    "flaresolverrurl",
    "omdburl",
    "proxy_port",
    "proxy_type",
    "proxy_url",
];

fn changes_access(name: &str) -> bool {
    ACCESS.contains(&name)
}

/// The texts of an indexer that are known to hold no login. Everything else counts as a secret, because Jackett has the
/// same type for a password, and each site has its own words.
const OPEN_TEXTS: [&str; 1] = ["sitelink"];

/// The restart after a change takes about a second.
const RESTART_STEP: Duration = Duration::from_secs(1);
const RESTART_STEPS: usize = 30;

type Fields = Map<String, Value>;

#[derive(Debug, Clone, Deserialize)]
struct Listed {
    id: String,
    #[serde(default)]
    r#type: String,
    #[serde(default)]
    configured: bool,
}

pub struct JackettSettings {
    client: JackettAdmin,
    live: JackettLive,
}

#[derive(Debug, Clone, Default)]
pub struct JackettLive {
    server: Fields,
    /// By ID. Also those of a file that Jackett knows but that are not configured yet.
    indexers: BTreeMap<String, Indexer>,
}

#[derive(Debug, Clone)]
struct Indexer {
    is_configured: bool,
    is_public: bool,
    items: Vec<Value>,
}

fn config_path(id: &str) -> String {
    format!("{LIST}/{}/config", segment(id))
}

impl JackettSettings {
    pub fn read(runtime: &Runtime, service: &Service, files: &Files) -> Result<Self> {
        // An answer holds the key, so the redactor must know it.
        runtime.secret(service, crate::core::app::Field::ApiKey)?;
        let client = management_login(runtime, service)?;
        let server = read_server(client.read(SERVER))?;
        let mut listed: Vec<Listed> = client.read(LIST).query("configured", true).json()?;
        listed.retain(|indexer| indexer.configured);
        let wanted: Vec<&str> = files
            .keys()
            .filter_map(|area| area.strip_prefix(INDEXERS)?.strip_prefix('/'))
            .filter(|id| !listed.iter().any(|indexer| indexer.id == *id))
            .collect();
        if !wanted.is_empty() {
            let others: Vec<Listed> = client.read(LIST).query("configured", false).json()?;
            listed.extend(
                others
                    .into_iter()
                    .filter(|indexer| wanted.contains(&indexer.id.as_str())),
            );
        }
        let mut indexers = BTreeMap::new();
        for indexer in listed {
            if !is_file_id(&indexer.id) {
                return Err(Error::new(
                    ErrorKind::BadResponse,
                    "Jackett has an indexer whose ID can't be a file name",
                ));
            }
            let items = client.read(&config_path(&indexer.id)).json()?;
            let is_public = indexer.r#type == "public";
            indexers.insert(
                indexer.id,
                Indexer {
                    is_configured: indexer.configured,
                    is_public,
                    items,
                },
            );
        }
        Ok(Self {
            client,
            live: JackettLive { server, indexers },
        })
    }
}

fn read_server(request: Request<'_>) -> Result<Fields> {
    let server: Fields = request.json()?;
    if server.contains_key("api_key") {
        return Ok(server);
    }
    Err(Error::new(
        ErrorKind::BadResponse,
        "Jackett gave no server settings",
    ))
}

fn shown_server(server: &Fields) -> Fields {
    let settings = server
        .iter()
        .filter(|(name, _)| !NOT_SETTINGS.contains(&name.as_str()));
    settings
        .map(|(name, value)| (name.clone(), hidden(name, value)))
        .collect()
}

/// Whether the value of this item of an indexer can stand in a file. A kind that is new in Jackett can be anything.
fn is_open(item: &Value) -> bool {
    let id = item["id"].as_str().unwrap_or_default();
    !is_private_name(id)
        && match item["type"].as_str().unwrap_or_default() {
            "inputstring" => OPEN_TEXTS.contains(&id),
            "inputbool" | "inputselect" | "inputtags" | "inputcheckbox" => true,
            _ => false,
        }
}

impl Indexer {
    /// The items by ID. Texts and pictures for the web page are no settings.
    fn shown(&self) -> Fields {
        let mut shown = Fields::new();
        for item in &self.items {
            let kind = item["type"].as_str().unwrap_or_default();
            let Some(id) = item["id"].as_str().filter(|_| !kind.starts_with("display")) else {
                continue;
            };
            let value = &item["value"];
            let value = if is_empty(value) || value.is_boolean() {
                value.clone()
            } else if is_open(item) {
                hidden(id, value)
            } else {
                marker()
            };
            shown.insert(id.to_owned(), normal(&value));
        }
        shown
    }

    /// The settings that are hidden only because nobody can say what they are.
    fn unknown_texts(&self) -> Vec<String> {
        let shown = self.shown().into_iter();
        shown
            .filter(|(id, value)| {
                is_marker(value) && !is_private_name(id) && !OPEN_TEXTS.contains(&id.as_str())
            })
            .map(|(id, _)| id)
            .collect()
    }

    /// The first setting of the file that `shown` would hide. Jackett may have no value for it yet.
    fn plain_secret<'f>(&self, file: &'f Fields) -> Option<&'f str> {
        let is_hidden = |id: &str| {
            let mut items = self.items.iter();
            items.any(|item| item["id"] == id && !is_open(item))
        };
        let mut settings = file.iter();
        let found = settings.find(|(id, value)| {
            let is_told = !is_empty(value) && !value.is_boolean() && !is_marker(value);
            is_told && is_hidden(id)
        });
        found.map(|(id, _)| id.as_str())
    }

    /// Jackett logs in again when it saves an indexer, and it does not tell about a stored cookie.
    fn has_credentials(&self) -> bool {
        self.is_configured && (!self.is_public || self.shown().values().any(is_marker))
    }
}

pub fn check(files: &Files) -> Result<()> {
    for (area, content) in files {
        let mut names = object(area, content)?.keys();
        if area == "server"
            && let Some(name) = names.find(|name| NOT_SETTINGS.contains(&name.as_str()))
        {
            return Err(bad_file(area, &format!("mediactl does not set {name}")));
        }
    }
    let Some(server) = files.get("server") else {
        return Ok(());
    };
    let is_set = |name: &&str| server.get(*name).is_some_and(|value| !is_marker(value));
    match OWN_LOGINS.into_iter().find(is_set) {
        Some(name) => Err(bad_file(
            "server",
            &format!(
                "mediactl does not set or clear {name}. Leave it out, or write {{\"secret\": true}}"
            ),
        )),
        None => Ok(()),
    }
}

impl JackettLive {
    fn export(&self) -> Exported {
        let mut warnings = Vec::new();
        let mut server = shown_server(&self.server);
        // `check` takes only a marker for them, and a Jackett without an admin password has none.
        server.retain(|name, value| !OWN_LOGINS.contains(&name.as_str()) || is_marker(value));
        let mut files = Files::from([("server".to_owned(), Value::Object(server))]);
        for (id, indexer) in self
            .indexers
            .iter()
            .filter(|(_, indexer)| indexer.is_configured)
        {
            files.insert(format!("{INDEXERS}/{id}"), Value::Object(indexer.shown()));
            let unknown = indexer.unknown_texts();
            if !unknown.is_empty() {
                warnings.push(format!(
                    "{INDEXERS}/{id}: mediactl does not know whether {} is private, so it is treated as a secret",
                    unknown.join(", ")
                ));
            }
        }
        Exported { files, warnings }
    }

    fn plan(&self, files: &Files) -> Result<Plan> {
        let mut plan = Plan::default();
        // The server first: an indexer can need FlareSolverr or the proxy.
        if let Some(content) = files.get("server") {
            self.plan_server(object("server", content)?, &mut plan)?;
        }
        for (area, content) in files.iter().filter(|(area, _)| area.starts_with(INDEXERS)) {
            let id = area.rsplit('/').next().unwrap_or_default();
            self.plan_indexer(area, id, object(area, content)?, &mut plan)?;
        }
        let prefix = format!("{INDEXERS}/");
        let in_files: Vec<&str> = files
            .keys()
            .filter_map(|area| area.strip_prefix(&prefix))
            .collect();
        let configured = self
            .indexers
            .iter()
            .filter(|(_, indexer)| indexer.is_configured);
        let in_app = configured.map(|(id, _)| id.as_str());
        plan.warnings
            .extend(only_in_app(INDEXERS, in_app, &in_files));
        Ok(plan)
    }

    fn plan_server(&self, file: &Fields, plan: &mut Plan) -> Result<()> {
        const AREA: &str = "server";
        let live = shown_server(&self.server);
        let mut found = compare(file, &live).map_err(|problem| bad_file(AREA, &problem))?;
        plan.warnings.extend(unknown_settings(AREA, &found.unknown));
        let mut left_out = std::mem::take(&mut found.missing_secrets);
        for (address, secrets) in ADDRESSES {
            let is_moved = address.iter().any(|name| found.changed.contains_key(*name));
            // A secret that the file clears does not go anywhere.
            let stays = |name: &&str| {
                live.get(*name).is_some_and(is_marker) && !found.changed.contains_key(*name)
            };
            if is_moved && secrets.iter().any(stays) {
                let moved = address
                    .iter()
                    .filter(|name| found.changed.remove(**name).is_some());
                left_out.extend(moved.map(|name| (*name).to_owned()));
            }
        }
        if !left_out.is_empty() {
            let mut change = Change::new(AREA, AREA, Action::Skip).skipped(Reason::SecretNeeded);
            change.fields = left_out;
            change.changes_access = change.fields.iter().any(|name| changes_access(name));
            change.warn(
                "Jackett has a secret for the old address, or none at all. Change this in Jackett",
            );
            plan.changes.push(change);
        }
        let route = self.plan_route(&mut found.changed, plan);
        let mut changes = split(AREA, AREA, found.changed, runs_program, changes_access);
        if let Some(change) = changes.iter_mut().find(|change| change.changes_access) {
            change.warnings.extend(route);
        }
        plan.changes.extend(changes);
        Ok(())
    }

    /// Holds a new route for the requests of the indexers back while one of them has a login. Gives the warning for a
    /// route that stays in `changed`.
    fn plan_route(&self, changed: &mut Fields, plan: &mut Plan) -> Option<String> {
        const AREA: &str = "server";
        // Without FlareSolverr no request goes to it.
        let is_new = |name: &&str| {
            let value = changed.get(*name);
            value.is_some_and(|value| *name != "flaresolverrurl" || !is_empty(value))
        };
        let moved: Vec<&str> = INDEXER_ROUTE.into_iter().filter(is_new).collect();
        if moved.is_empty() {
            return None;
        }
        let indexers = self.indexers.values();
        let count = indexers.filter(|indexer| indexer.has_credentials()).count();
        if count == 0 {
            return Some(format!(
                "Jackett sends the requests of its indexers through {}",
                moved.join(", ")
            ));
        }
        let mut change = Change::new(AREA, AREA, Action::Skip).skipped(Reason::StoredCredentials);
        for name in moved {
            changed.remove(name);
            change.fields.push(name.to_owned());
        }
        change.changes_access = true;
        change.warn(format!(
            "The logins of {count} indexers would go through the new address. Change this in Jackett"
        ));
        plan.changes.push(change);
        None
    }

    fn plan_indexer(&self, area: &str, id: &str, file: &Fields, plan: &mut Plan) -> Result<()> {
        let Some(indexer) = self.indexers.get(id) else {
            plan.changes
                .push(Change::new(area, id, Action::Skip).skipped(Reason::UnknownItem));
            return Ok(());
        };
        if let Some(name) = indexer.plain_secret(file) {
            return Err(bad_file(area, &plain_secret(name)));
        }
        let found = compare(file, &indexer.shown()).map_err(|problem| bad_file(area, &problem))?;
        plan.warnings.extend(unknown_settings(area, &found.unknown));
        if !indexer.is_configured {
            let change = Change::create(area, id, found.changed);
            let is_complete = found.missing_secrets.is_empty() && !file.values().any(is_marker);
            plan.changes.push(if is_complete {
                change
            } else {
                change.skipped(Reason::SecretNeeded)
            });
            return Ok(());
        }
        if found.changed.is_empty() && found.missing_secrets.is_empty() {
            return Ok(());
        }
        let mut change = Change::update(area, id, found.changed);
        change.fields.extend(found.missing_secrets);
        let is_kept = indexer.has_credentials() || file.values().any(is_marker);
        plan.changes.push(if is_kept {
            change.skipped(Reason::StoredCredentials)
        } else {
            change
        });
        Ok(())
    }
}

impl JackettSettings {
    fn send_server(&mut self, runtime: &Runtime, change: &Change) -> Result<Sent> {
        let mut body = self.live.server.clone();
        for (name, value) in &body {
            // They go back to Jackett as it gave them. An error could repeat one.
            if let Some(text) = value
                .as_str()
                .filter(|text| is_private_name(name) && text.len() >= 8)
            {
                runtime.redactor.add(text);
            }
        }
        body.extend(change.wanted.clone());
        self.client
            .write(Method::POST, SERVER)
            .json_body(&body)
            .state_command(STATE_COMMAND)
            .send()?;
        let before = shown_server(&self.live.server);
        self.live.server = self.wait_for_restart(runtime)?;
        let now = shown_server(&self.live.server);
        read_back(App::Jackett, &change.wanted, &before, &now)
    }

    /// Jackett can restart after its answer, so the first look comes after a pause.
    fn wait_for_restart(&self, runtime: &Runtime) -> Result<Fields> {
        let mut last = Error::new(
            ErrorKind::Unreachable,
            "Jackett did not come back after the change",
        );
        for _ in 0..RESTART_STEPS {
            if !runtime.pause(RESTART_STEP) {
                break;
            }
            // The loop tries again. Retries of the request would make each step longer.
            match read_server(self.client.read(SERVER).without_retries()) {
                Ok(server) => return Ok(server),
                Err(error) if error.kind.retryable() => last = error,
                Err(error) => return after_write(Err(error)),
            }
        }
        Err(Error::new(
            ErrorKind::UnknownOutcome,
            format!(
                "Jackett took the settings, and then it was not there again: {}",
                last.message
            ),
        )
        .with_hint(format!("Look before you try again: {STATE_COMMAND}")))
    }

    fn send_indexer(&mut self, change: &Change) -> Result<Sent> {
        let id = change.item.as_str();
        let stale = || {
            Error::internal(format!(
                "The plan for the indexer {id} does not fit Jackett"
            ))
        };
        let path = config_path(id);
        let indexer = self.live.indexers.get_mut(id).ok_or_else(stale)?;
        let mut items = indexer.items.clone();
        for item in &mut items {
            let new = item["id"]
                .as_str()
                .and_then(|id| change.wanted.get(id))
                .cloned();
            if let (Some(new), Some(fields)) = (new, item.as_object_mut()) {
                fields.insert("value".into(), new);
            }
        }
        self.client
            .write(Method::POST, &path)
            .json_body(&items)
            .state_command(STATE_COMMAND)
            .send()?;
        let before = indexer.shown();
        indexer.items = after_write(self.client.read(&path).json())?;
        indexer.is_configured = true;
        read_back(App::Jackett, &change.wanted, &before, &indexer.shown())
    }
}

impl Target for JackettSettings {
    fn export(&self) -> Result<Exported> {
        Ok(self.live.export())
    }

    fn plan(&self, _runtime: &Runtime, files: &Files) -> Result<Plan> {
        self.live.plan(files)
    }

    fn send(&mut self, runtime: &Runtime, change: &Change) -> Result<Sent> {
        if change.area == "server" {
            self.send_server(runtime, change)
        } else {
            self.send_indexer(change)
        }
    }
}
