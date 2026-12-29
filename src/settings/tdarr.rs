//! The global settings and the libraries of Tdarr. mediactl never starts work in Tdarr: it does not lift a pause, and it
//! does not turn on the processing of a library.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

use super::value::{compare, hidden, holds_marker, is_empty, restored};
use super::{
    Action, Change, Exported, Files, Plan, Reason, STATE_COMMAND, Sent, Target, after_write,
    bad_file, object, objects, only_in_app, read_back, repeated, runs_program, split, text,
    unknown_settings,
};
use crate::adapters::tdarr::TdarrClient;
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::Method;
use crate::core::runtime::Runtime;

const GLOBAL: &str = "SettingsGlobalJSONDB";
const LIBRARIES: &str = "LibrarySettingsJSONDB";
const FLOWS: &str = "FlowsJSONDB";
const GLOBAL_ID: &str = "globalsettings";

/// What the server is doing now, what its web page shows, and the switches of `encode pause`.
const NOT_GLOBAL_SETTINGS: &[&str] = &[
    "_id",
    "homePath",
    "serverEngine",
    "runningDocker",
    "pauseAllNodes",
    "softPauseAllNodes",
    "lastQueueUpdateTime",
    "logsLoading",
    "pluginSearchLoading",
    "pluginCurrentSha",
    "pluginLatestKnownSha",
    "selectedLibrary",
    "dropdownShow",
    "nodeOverviewColumns",
    "searchResultColumns",
    // Without it everybody can use the server. A file must not do that.
    "localAuth",
];

/// The server then sends the files of the libraries to a node that can't read them itself.
const UNMAPPED_NODES: &str = "enableUnmappedNodes";

const NOT_LIBRARY_SETTINGS: &[&str] = &[
    "createdAt",
    "navItemSelected",
    "scanButtons",
    "scanFound",
    "sizeDiff",
    "totalHealthCheckCount",
    "totalTranscodeCount",
];

/// The switches that start work on the files of a library.
const PROCESSING: [&str; 3] = ["processLibrary", "processTranscodes", "processHealthChecks"];

/// What the encoder and the plugins do, and to which files. A node runs them with these settings.
const ENCODING: &[&str] = &[
    "preset",
    "ffmpeg",
    "handbrake",
    "pluginIDs",
    "flowId",
    "decisionMaker",
    "folder",
    "output",
];

fn is_encoding(name: &str) -> bool {
    ENCODING.contains(&name) || name.starts_with("folderToFolder") || runs_program(name)
}

type Document = Map<String, Value>;

pub struct TdarrSettings {
    client: TdarrClient,
    live: TdarrLive,
}

#[derive(Debug, Clone, Default)]
pub struct TdarrLive {
    global: Document,
    libraries: Vec<Document>,
    flows: BTreeSet<String>,
}

fn all(client: &TdarrClient, collection: &str) -> Result<Vec<Document>> {
    let body = json!({ "data": { "collection": collection, "mode": "getAll" } });
    client.read_with_body("cruddb", &body).json()
}

fn read_global(client: &TdarrClient) -> Result<Document> {
    let mut documents = all(client, GLOBAL)?.into_iter();
    documents
        .find(|document| document.get("_id").and_then(Value::as_str) == Some(GLOBAL_ID))
        .ok_or_else(|| Error::new(ErrorKind::BadResponse, "Tdarr gave no global settings"))
}

fn id_of(document: &Document) -> &str {
    document
        .get("_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

impl TdarrSettings {
    pub fn read(runtime: &Runtime, service: &Service) -> Result<Self> {
        let client = TdarrClient::new(runtime, service)?;
        let live = TdarrLive {
            global: read_global(&client)?,
            libraries: all(&client, LIBRARIES)?,
            flows: all(&client, FLOWS)?
                .iter()
                .map(|flow| id_of(flow).to_owned())
                .collect(),
        };
        Ok(Self { client, live })
    }
}

fn is_global_setting(name: &str) -> bool {
    !NOT_GLOBAL_SETTINGS.contains(&name) && !name.starts_with("autoUpdater")
}

fn shown(document: &Document, is_setting: impl Fn(&str) -> bool) -> Document {
    document
        .iter()
        .filter(|(name, _)| is_setting(name))
        .map(|(name, value)| (name.clone(), hidden(name, value)))
        .collect()
}

pub fn check(files: &Files) -> Result<()> {
    const AREA: &str = "libraries";
    let refused = |area: &str, name: &str| bad_file(area, &format!("mediactl does not set {name}"));
    if let Some(content) = files.get("global") {
        let mut names = object("global", content)?.keys();
        if let Some(name) = names.find(|name| !is_global_setting(name)) {
            return Err(refused("global", name));
        }
    }
    let Some(content) = files.get(AREA) else {
        return Ok(());
    };
    let libraries = objects(AREA, content)?;
    for library in &libraries {
        for key in ["_id", "name"] {
            text(AREA, library, key)?;
        }
        for switch in PROCESSING {
            if !library.get(switch).is_none_or(Value::is_boolean) {
                return Err(bad_file(AREA, &format!("{switch} must be true or false")));
            }
        }
        let mut names = library.keys();
        if let Some(name) = names.find(|name| NOT_LIBRARY_SETTINGS.contains(&name.as_str())) {
            return Err(refused(AREA, name));
        }
    }
    match repeated(libraries.into_iter().map(id_of)) {
        Some(id) => Err(bad_file(AREA, &format!("{id} is there twice"))),
        None => Ok(()),
    }
}

impl TdarrLive {
    fn shown_global(&self) -> Document {
        shown(&self.global, is_global_setting)
    }

    fn library(&self, id: &str) -> Option<&Document> {
        self.libraries.iter().find(|library| id_of(library) == id)
    }

    fn export(&self) -> Exported {
        let mut libraries: Vec<&Document> = self.libraries.iter().collect();
        libraries.sort_by_key(|library| id_of(library));
        let libraries = libraries
            .into_iter()
            .map(|library| Value::Object(shown_library(library)))
            .collect();
        Exported {
            files: Files::from([
                ("global".to_owned(), Value::Object(self.shown_global())),
                ("libraries".to_owned(), libraries),
            ]),
            warnings: Vec::new(),
        }
    }

    fn plan(&self, files: &Files) -> Result<Plan> {
        let mut plan = Plan::default();
        if let Some(content) = files.get("global") {
            let found = compare(object("global", content)?, &self.shown_global())
                .map_err(|problem| bad_file("global", &problem))?;
            plan.warnings
                .extend(unknown_settings("global", &found.unknown));
            let (hidden, open): (Document, Document) = found
                .changed
                .into_iter()
                .partition(|(_, value)| holds_marker(value));
            let missing: Vec<String> = found
                .missing_secrets
                .into_iter()
                .chain(hidden.into_iter().map(|(name, _)| name))
                .collect();
            if !missing.is_empty() {
                let mut change =
                    Change::new("global", "global", Action::Skip).skipped(Reason::SecretNeeded);
                change.fields = missing;
                plan.changes.push(change);
            }
            let changes_access = |name: &str| name == UNMAPPED_NODES;
            plan.changes.extend(split(
                "global",
                "global",
                open,
                runs_program,
                changes_access,
            ));
        }
        if let Some(content) = files.get("libraries") {
            let libraries = objects("libraries", content)?;
            for file in &libraries {
                self.plan_library(file, &mut plan)?;
            }
            let in_files: Vec<&str> = libraries.iter().map(|library| id_of(library)).collect();
            let in_app = self.libraries.iter().map(id_of);
            plan.warnings
                .extend(only_in_app("libraries", in_app, &in_files));
        }
        Ok(plan)
    }

    fn plan_library(&self, file: &Document, plan: &mut Plan) -> Result<()> {
        const AREA: &str = "libraries";
        let id = text(AREA, file, "_id")?;
        let name = text(AREA, file, "name")?;
        let live = self.library(id);
        if let Some(flow) = file
            .get("flowId")
            .and_then(Value::as_str)
            .filter(|flow| !flow.is_empty())
            && live.is_none_or(|live| live.get("flowId").and_then(Value::as_str) != Some(flow))
            && !self.flows.contains(flow)
        {
            return Err(Error::new(
                ErrorKind::NotFound,
                format!("The library {name} uses the flow {flow}, and Tdarr does not have it"),
            )
            .with_hint("Import the flow in Tdarr first"));
        }
        let mut wanted = file.clone();
        let is_on =
            |switch: &str| live.is_some_and(|live| live.get(switch) == Some(&Value::Bool(true)));
        let mut off = Vec::new();
        for switch in PROCESSING {
            if wanted.get(switch) == Some(&Value::Bool(true)) && !is_on(switch) {
                off.push(switch);
                wanted.remove(switch);
            }
        }
        if !off.is_empty() {
            plan.warnings.push(format!(
                "library {name}: {} stays off. Turn it on in Tdarr when you want it",
                off.join(", ")
            ));
        }
        let Some(live) = live else {
            for switch in PROCESSING {
                wanted.insert(switch.into(), false.into());
            }
            let is_set = |value: &Value| !is_empty(value) && *value != false;
            let encodes = wanted
                .iter()
                .any(|(name, value)| is_encoding(name) && is_set(value));
            let mut change = Change::create(AREA, id, wanted);
            change.runs_program = encodes;
            plan.changes
                .push(if holds_marker(&Value::Object(file.clone())) {
                    change.skipped(Reason::SecretNeeded)
                } else {
                    change
                });
            return Ok(());
        };
        let before = shown_library(live);
        let found = compare(&wanted, &before)
            .map_err(|problem| bad_file(AREA, &format!("{name}: {problem}")))?;
        plan.warnings
            .extend(unknown_settings(&format!("library {name}"), &found.unknown));
        let is_known = found
            .changed
            .iter()
            .all(|(key, value)| restored_part(key, value, &before, live).is_some());
        if found.changed.is_empty() && found.missing_secrets.is_empty() {
            return Ok(());
        }
        if is_known && found.missing_secrets.is_empty() {
            plan.changes
                .extend(split(AREA, id, found.changed, is_encoding, |_| false));
            return Ok(());
        }
        let mut change = Change::update(AREA, id, found.changed);
        change.fields.extend(found.missing_secrets);
        change.runs_program = change.fields.iter().any(|name| is_encoding(name));
        plan.changes.push(change.skipped(Reason::SecretNeeded));
        Ok(())
    }
}

fn shown_library(library: &Document) -> Document {
    shown(library, |name| !NOT_LIBRARY_SETTINGS.contains(&name))
}

fn restored_part(key: &str, value: &Value, before: &Document, live: &Document) -> Option<Value> {
    restored(
        value,
        before.get(key).unwrap_or(&Value::Null),
        live.get(key).unwrap_or(&Value::Null),
    )
}

impl Target for TdarrSettings {
    fn export(&self) -> Result<Exported> {
        Ok(self.live.export())
    }

    fn plan(&self, _runtime: &Runtime, files: &Files) -> Result<Plan> {
        self.live.plan(files)
    }

    fn send(&mut self, _runtime: &Runtime, change: &Change) -> Result<Sent> {
        let is_global = change.area == "global";
        let (collection, id) = if is_global {
            (GLOBAL, GLOBAL_ID)
        } else {
            (LIBRARIES, change.item.as_str())
        };
        let mode = if change.action == Action::Create {
            "insert"
        } else {
            "update"
        };
        let stale = || Error::internal(format!("The plan for the library {id} does not fit Tdarr"));
        let mut document = change.wanted.clone();
        if !is_global && change.action == Action::Update {
            let live = self.live.library(id).ok_or_else(stale)?;
            let before = shown_library(live);
            for (key, value) in &mut document {
                *value = restored_part(key, value, &before, live).ok_or_else(stale)?;
            }
        }
        let body = json!({ "data": { "collection": collection, "mode": mode, "docID": id, "obj": document } });
        self.client
            .write(Method::POST, "cruddb")
            .json_body(&body)
            .state_command(STATE_COMMAND)
            .send()?;
        let nothing = Document::new();
        let read = |live: &TdarrLive| {
            let document = if is_global {
                Some(&live.global)
            } else {
                live.library(id)
            };
            document.unwrap_or(&nothing).clone()
        };
        let before = read(&self.live);
        // Tdarr answers 200 without a word, whatever it did.
        if is_global {
            self.live.global = after_write(read_global(&self.client))?;
        } else {
            self.live.libraries = after_write(all(&self.client, LIBRARIES))?;
        }
        read_back(App::Tdarr, &document, &before, &read(&self.live))
    }
}
