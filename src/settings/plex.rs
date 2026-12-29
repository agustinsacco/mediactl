//! The preferences and the libraries of Plex. Only the preferences that Plex shows to its owner are settings: the hidden
//! ones identify the server, and Plex refuses some of them even with their own value.

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::value::{compare, hidden, is_empty, is_marker};
use super::{
    Action, Change, Exported, Files, Plan, Reason, STATE_COMMAND, Sent, Target, after_write,
    bad_file, object, objects, only_in_app, read_back, repeated, runs_program, split, text,
    unknown_settings,
};
use crate::adapters::plex::{PlexClient, container};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{Method, segment};
use crate::core::runtime::Runtime;

const PREFS: &str = "/:/prefs";
const SECTIONS: &str = "/library/sections";

/// Who is in one of these networks needs no login. A file must not say that.
const NETWORKS_WITHOUT_LOGIN: &str = "allowedNetworks";

/// Where Plex sends its clients, how they connect, and what they may do without a login or from outside. Clients send
/// their tokens to each address of `customConnections`. The versions that were seen hide those from `allowedHttpOrigins`
/// on, so there no file can set them.
const ACCESS: [&str; 20] = [
    "allowMediaDeletion",
    "ButlerDatabaseBackupPath",
    "customConnections",
    "DisableTLSv1_0",
    "DlnaEnabled",
    "LanNetworksBandwidth",
    "RelayEnabled",
    "secureConnections",
    "TreatWanIpAsLocal",
    "WebHooksEnabled",
    "allowedHttpOrigins",
    "allowMediaDeletionLanOnly",
    "ConfigurationUrl",
    "enableLocalSecurity",
    "EnablePinAuth",
    "LogTokensForDebug",
    "ManualPortMappingMode",
    "MediaServerManagerAllowHttp",
    "PlexWebAuthUrl",
    "PlexWebDesktopUrl",
];

fn changes_access(name: &str) -> bool {
    ACCESS.contains(&name) || name.starts_with("customCertificate")
}

#[derive(Debug, Clone, Deserialize)]
pub struct Preference {
    id: String,
    value: Value,
    /// Hidden when Plex does not say.
    #[serde(default = "yes")]
    hidden: bool,
}

const fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Preferences {
    #[serde(rename = "Setting")]
    items: Vec<Preference>,
}

#[derive(Deserialize)]
struct Sections {
    #[serde(rename = "Directory", default)]
    items: Vec<Section>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Section {
    title: String,
    r#type: String,
    agent: String,
    scanner: String,
    language: String,
    #[serde(rename = "Location", default)]
    locations: Vec<Location>,
}

#[derive(Debug, Clone, Deserialize)]
struct Location {
    path: String,
}

pub struct PlexSettings {
    client: PlexClient,
    live: PlexLive,
}

#[derive(Debug, Clone)]
pub struct PlexLive {
    preferences: Vec<Preference>,
    sections: Vec<Section>,
}

impl PlexSettings {
    pub fn read(runtime: &Runtime, service: &Service) -> Result<Self> {
        let client = PlexClient::new(runtime, service)?;
        let live = PlexLive {
            preferences: container::<Preferences>(client.read(PREFS))?.items,
            sections: container::<Sections>(client.read(SECTIONS))?.items,
        };
        Ok(Self { client, live })
    }
}

impl Section {
    fn shown(&self) -> Map<String, Value> {
        let mut locations: Vec<&str> = self
            .locations
            .iter()
            .map(|location| location.path.as_str())
            .collect();
        locations.sort_unstable();
        let fields = [
            ("title", json!(self.title)),
            ("type", json!(self.r#type)),
            ("agent", json!(self.agent)),
            ("scanner", json!(self.scanner)),
            ("language", json!(self.language)),
            ("locations", json!(locations)),
        ];
        fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect()
    }
}

pub fn check(files: &Files) -> Result<()> {
    const AREA: &str = "libraries";
    if let Some(content) = files.get("prefs") {
        for (name, value) in object("prefs", content)? {
            if name == NETWORKS_WITHOUT_LOGIN {
                return Err(bad_file("prefs", &format!("mediactl does not set {name}")));
            }
            let is_simple = !value.is_null() && !value.is_array() && !value.is_object();
            if !is_simple && !is_marker(value) {
                return Err(bad_file("prefs", &format!("{name} needs a simple value")));
            }
        }
    }
    let Some(content) = files.get(AREA) else {
        return Ok(());
    };
    let mut titles = Vec::new();
    for library in objects(AREA, content)? {
        for key in ["title", "type", "agent", "scanner", "language"] {
            text(AREA, library, key)?;
        }
        let locations = library.get("locations").and_then(Value::as_array);
        if !locations.is_some_and(|paths| !paths.is_empty() && paths.iter().all(Value::is_string)) {
            return Err(bad_file(AREA, "locations must be a list of paths"));
        }
        titles.push(text(AREA, library, "title")?);
    }
    match repeated(titles) {
        Some(title) => Err(bad_file(AREA, &format!("{title} is there twice"))),
        None => Ok(()),
    }
}

impl PlexLive {
    fn shown_preferences(&self) -> Map<String, Value> {
        let shown = self
            .preferences
            .iter()
            .filter(|preference| !preference.hidden && preference.id != NETWORKS_WITHOUT_LOGIN);
        shown
            .map(|preference| {
                (
                    preference.id.clone(),
                    hidden(&preference.id, &preference.value),
                )
            })
            .collect()
    }

    fn export(&self) -> Result<Exported> {
        if let Some(title) = repeated(self.sections.iter().map(|section| section.title.as_str())) {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!("Plex has two libraries with the name {title}"),
            )
            .with_hint("Give one of them another name in Plex"));
        }
        let mut sections: Vec<&Section> = self.sections.iter().collect();
        sections.sort_by(|one, other| one.title.cmp(&other.title));
        let libraries = sections
            .iter()
            .map(|section| Value::Object(section.shown()))
            .collect();
        let mut preferences = self.preferences.iter();
        let has_networks = preferences.any(|preference| {
            preference.id == NETWORKS_WITHOUT_LOGIN && !is_empty(&preference.value)
        });
        let warning = format!(
            "prefs: {NETWORKS_WITHOUT_LOGIN} is left out, because it says who needs no login"
        );
        Ok(Exported {
            files: Files::from([
                ("prefs".to_owned(), Value::Object(self.shown_preferences())),
                ("libraries".to_owned(), libraries),
            ]),
            warnings: has_networks.then_some(warning).into_iter().collect(),
        })
    }

    fn plan(&self, files: &Files) -> Result<Plan> {
        let mut plan = Plan::default();
        if let Some(content) = files.get("prefs") {
            let found = compare(object("prefs", content)?, &self.shown_preferences())
                .map_err(|problem| bad_file("prefs", &problem))?;
            plan.warnings
                .extend(unknown_settings("prefs", &found.unknown));
            for name in &found.missing_secrets {
                let mut change =
                    Change::new("prefs", name, Action::Skip).skipped(Reason::SecretNeeded);
                change.changes_access = changes_access(name);
                plan.changes.push(change);
            }
            for (name, value) in found.changed {
                // Each is a request of its own.
                let changed = Map::from_iter([(name.clone(), value)]);
                plan.changes
                    .extend(split("prefs", &name, changed, runs_program, changes_access));
            }
        }
        if let Some(content) = files.get("libraries") {
            self.plan_libraries(&objects("libraries", content)?, &mut plan)?;
        }
        Ok(plan)
    }

    fn plan_libraries(&self, files: &[&Map<String, Value>], plan: &mut Plan) -> Result<()> {
        const AREA: &str = "libraries";
        self.export()?;
        let mut titles = Vec::new();
        for file in files {
            let title = text(AREA, file, "title")?;
            titles.push(title);
            let Some(live) = self.sections.iter().find(|section| section.title == title) else {
                plan.changes
                    .push(Change::create(AREA, title, (*file).clone()));
                continue;
            };
            let mut file = (*file).clone();
            if let Some(paths) = file.get_mut("locations").and_then(Value::as_array_mut) {
                paths.sort_by(|one, other| one.as_str().cmp(&other.as_str()));
            }
            let found =
                compare(&file, &live.shown()).map_err(|problem| bad_file(AREA, &problem))?;
            plan.warnings
                .extend(unknown_settings(title, &found.unknown));
            if !found.changed.is_empty() {
                let mut change =
                    Change::update(AREA, title, found.changed).skipped(Reason::UnsupportedChange);
                change.warn("Change this library in Plex. A library that loses a folder also loses what Plex knows about its files");
                plan.changes.push(change);
            }
        }
        let in_app = self.sections.iter().map(|section| section.title.as_str());
        plan.warnings.extend(only_in_app(AREA, in_app, &titles));
        Ok(())
    }
}

/// `path?name=value`. A space is `%20`: a `+` could end up as a plus sign in the path of a library.
fn with_query<'q>(path: &str, pairs: impl IntoIterator<Item = (&'q str, &'q Value)>) -> String {
    let pair = |(name, value): (&str, &Value)| {
        let value = match value {
            Value::Bool(on) => u8::from(*on).to_string(),
            Value::String(text) => segment(text),
            other => segment(&other.to_string()),
        };
        format!("{}={value}", segment(name))
    };
    let pairs: Vec<String> = pairs.into_iter().map(pair).collect();
    format!("{path}?{}", pairs.join("&"))
}

impl Target for PlexSettings {
    fn export(&self) -> Result<Exported> {
        self.live.export()
    }

    fn plan(&self, _runtime: &Runtime, files: &Files) -> Result<Plan> {
        self.live.plan(files)
    }

    fn send(&mut self, _runtime: &Runtime, change: &Change) -> Result<Sent> {
        if change.area == "libraries" {
            let fields = [
                ("name", "title"),
                ("type", "type"),
                ("agent", "agent"),
                ("scanner", "scanner"),
                ("language", "language"),
            ];
            let fields = fields.map(|(name, key)| (name, &change.wanted[key]));
            let locations = change.wanted["locations"].as_array().into_iter().flatten();
            let locations = locations.map(|path| ("location", path));
            let path = with_query(SECTIONS, fields.into_iter().chain(locations));
            self.client
                .write(Method::POST, &path)
                .state_command(STATE_COMMAND)
                .send()?;
            // Plex answers with nothing that says whether it made the library.
            self.live.sections =
                after_write(container::<Sections>(self.client.read(SECTIONS)))?.items;
            let mut titles = self.live.sections.iter().map(|section| &section.title);
            return if titles.any(|title| *title == change.item) {
                Ok(Sent::Done)
            } else {
                Err(Error::new(
                    ErrorKind::Rejected,
                    format!("Plex did not make the library {}", change.item),
                ))
            };
        }
        let wanted = change.wanted.iter();
        let path = with_query(PREFS, wanted.map(|(name, value)| (name.as_str(), value)));
        self.client
            .write(Method::PUT, &path)
            .state_command(STATE_COMMAND)
            .send()?;
        let before = self.live.shown_preferences();
        self.live.preferences =
            after_write(container::<Preferences>(self.client.read(PREFS)))?.items;
        let wanted = change
            .wanted
            .iter()
            .map(|(name, value)| (name.clone(), hidden(name, value)))
            .collect();
        read_back(App::Plex, &wanted, &before, &self.live.shown_preferences())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recordings name the preferences that Plex hides. A preference that is on the list and that a new Plex shows is
    /// then no surprise.
    #[test]
    fn the_preferences_that_change_the_access_are_known_to_plex() {
        let facts: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/plex/latest/facts.json"))
                .unwrap();
        let hidden = facts["prefs_summary"]["hidden"].as_array().unwrap();
        for name in &ACCESS[10..] {
            assert!(hidden.iter().any(|id| id == name), "{name}");
        }
        for name in ["customCertificateKey", "customCertificateDomain"] {
            assert!(changes_access(name), "{name}");
        }
        assert!(!changes_access("FriendlyName"));
    }
}
