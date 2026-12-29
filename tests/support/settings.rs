//! Fakes that keep their settings, so a test can write to them and read again. They start with the recorded answers of a
//! real app, and they keep a secret, mask it and refuse a request as the recorded answers show.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{Map, Value, json};

use super::apps::{
    ADMIN_PASSWORD, JACKETT_KEY, PLEX_TOKEN, RADARR_KEY, TDARR_KEY, TRANSMISSION_PASSWORD,
};
use super::home::Home;
use super::run::{Clock, Input, Run};
use super::server::{FakeApp, Reply, Seen};

pub const VERSIONS: [&str; 2] = ["oldest", "latest"];

pub const INDEXER_KEY: &str = "indexer-key-0123456789";
pub const CLIENT_PASSWORD: &str = "client-password-0123";
/// The admin password hash and the key in Jackett's answer to a write.
pub const JACKETT_HASH: &str = "0123456789abcdef-admin-password-hash";
pub const TRACKER_PASSWORD: &str = "lab-tracker-password";
pub const TRACKER_PASSKEY: &str = "lab-tracker-passkey";
/// Its ID says nothing to a program that does not know the site.
pub const TRACKER_SESSION: &str = "lab-tracker-session-0123";
pub const PROXY_PASSWORD: &str = "proxy-password-0123";
pub const WEBHOOK: &str = "https://chat.example.com/hooks/a1b2c3d4e5f6a7b8c9";

/// None of them may be in a file or in an output.
pub const STORED_SECRETS: &[&str] = &[
    INDEXER_KEY,
    CLIENT_PASSWORD,
    JACKETT_HASH,
    TRACKER_PASSWORD,
    TRACKER_PASSKEY,
    TRACKER_SESSION,
    PROXY_PASSWORD,
    WEBHOOK,
];

const MASK: &str = "********";

pub fn fixture(app: &str, version: &str, name: &str) -> Value {
    let path = format!(
        "{}/tests/fixtures/{app}/{version}/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"));
    serde_json::from_str(&text).unwrap()
}

/// A fake app and what it has stored.
pub struct Stateful<S> {
    pub app: FakeApp,
    state: Arc<Mutex<S>>,
}

impl<S: Send + 'static> Stateful<S> {
    fn start(state: S, answer: impl Fn(&mut S, &Seen) -> Reply + Send + Sync + 'static) -> Self {
        let state = Arc::new(Mutex::new(state));
        let shared = Arc::clone(&state);
        let app = FakeApp::start(move |request| answer(&mut shared.lock().unwrap(), request));
        Self { app, state }
    }

    pub fn state(&self) -> MutexGuard<'_, S> {
        self.state.lock().unwrap()
    }
}

// Radarr and Sonarr

pub struct ArrState {
    title: String,
    version: &'static str,
    app: &'static str,
    pub areas: BTreeMap<String, Value>,
    /// The real values behind the masks, as `indexer/1/apiKey`.
    pub secrets: BTreeMap<String, String>,
    /// Items whose test fails when they are enabled.
    pub broken: BTreeSet<String>,
    /// Items that the app calls doubtful, but saves with `forceSave`.
    pub doubtful: BTreeSet<String>,
    /// The next writes are answered with this instead.
    pub write_answer: Option<Reply>,
}

const ARR_AREAS: [&str; 14] = [
    "tag",
    "customformat",
    "qualityprofile",
    "qualitydefinition",
    "releaseprofile",
    "delayprofile",
    "rootfolder",
    "downloadclient",
    "indexer",
    "notification",
    "config-naming",
    "config-mediamanagement",
    "config-indexer",
    "config-downloadclient",
];

pub fn arr(app: &'static str, version: &'static str) -> Stateful<ArrState> {
    let areas = ARR_AREAS
        .iter()
        .map(|area| ((*area).to_owned(), fixture(app, version, area)));
    let state = ArrState {
        title: format!("{}{}", app[..1].to_uppercase(), &app[1..]),
        version,
        app,
        areas: areas.collect(),
        secrets: BTreeMap::from([
            ("indexer/1/apiKey".to_owned(), INDEXER_KEY.to_owned()),
            ("indexer/2/apiKey".to_owned(), JACKETT_KEY.to_owned()),
            (
                "downloadclient/1/password".to_owned(),
                CLIENT_PASSWORD.to_owned(),
            ),
        ]),
        broken: BTreeSet::new(),
        doubtful: BTreeSet::new(),
        write_answer: None,
    };
    Stateful::start(state, ArrState::answer)
}

/// The item with this name in a list of items.
pub fn named<'v>(items: &'v Value, name: &str) -> &'v Value {
    let items = items.as_array().unwrap();
    let keys = ["name", "label", "path", "title", "_id"];
    let is_it = |item: &&Value| keys.iter().any(|key| item[*key] == name);
    items
        .iter()
        .find(is_it)
        .unwrap_or_else(|| panic!("no {name} in {items:?}"))
}

/// The value of a field of a connection, as the app has it.
pub fn field<'v>(item: &'v Value, name: &str) -> &'v Value {
    let fields = item["fields"].as_array().unwrap();
    let found = fields.iter().find(|field| field["name"] == name);
    &found.unwrap_or_else(|| panic!("no {name} in {fields:?}"))["value"]
}

impl ArrState {
    pub fn item(&self, area: &str, name: &str) -> Value {
        named(&self.areas[area], name).clone()
    }

    pub fn has(&self, area: &str, name: &str) -> bool {
        self.areas[area]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["name"] == name)
    }

    /// The secret that the app has for this field.
    pub fn secret(&self, area: &str, name: &str, field: &str) -> Option<&str> {
        let id = &self.item(area, name)["id"];
        self.secrets
            .get(&format!("{area}/{id}/{field}"))
            .map(String::as_str)
    }

    /// Adds an item as if somebody made it in the app.
    pub fn add(&mut self, area: &str, mut item: Value) -> i64 {
        let items = self.areas.get_mut(area).unwrap().as_array_mut().unwrap();
        let id = items
            .iter()
            .filter_map(|item| item["id"].as_i64())
            .max()
            .unwrap_or(0)
            + 1;
        item["id"] = id.into();
        items.push(item);
        id
    }

    pub fn remove(&mut self, area: &str, name: &str) {
        let items = self.areas.get_mut(area).unwrap().as_array_mut().unwrap();
        items.retain(|item| item["name"] != name && item["label"] != name && item["path"] != name);
    }

    pub fn set(&mut self, area: &str, name: &str, key: &str, value: Value) {
        let content = self.areas.get_mut(area).unwrap();
        match content {
            Value::Array(items) => {
                let item = items
                    .iter_mut()
                    .find(|item| item["name"] == name || item["path"] == name);
                item.unwrap()[key] = value;
            }
            single => single[key] = value,
        }
    }

    pub fn set_field(&mut self, area: &str, name: &str, field: &str, key: &str, value: Value) {
        let items = self.areas.get_mut(area).unwrap().as_array_mut().unwrap();
        let item = items.iter_mut().find(|item| item["name"] == name).unwrap();
        let mut fields = item["fields"].as_array_mut().unwrap().iter_mut();
        fields.find(|item| item["name"] == field).unwrap()[key] = value;
    }

    fn answer(&mut self, request: &Seen) -> Reply {
        if request.header("x-api-key") != Some(RADARR_KEY) {
            return Reply::text(401, "");
        }
        let path = request.path().trim_start_matches("/api/v3/");
        if path == "system/status" {
            return Reply::json(&json!({"version": "5.14.0.9383", "appName": self.title}));
        }
        let path = path.replacen("config/", "config-", 1);
        let (area, id) = path.split_once('/').unwrap_or((&path, ""));
        if !self.areas.contains_key(area) {
            return Reply::json(&json!({"message": "NotFound"})).status(404);
        }
        match request.method.as_str() {
            "GET" => Reply::json(&self.shown(area)),
            _ if self.write_answer.is_some() => self.write_answer.clone().unwrap(),
            "PUT" => self.write(area, Some(id.parse().unwrap()), request),
            "POST" => self.write(area, None, request),
            other => panic!("mediactl never sends {other}"),
        }
    }

    /// The app keeps the custom formats in every quality profile complete by itself.
    fn shown(&self, area: &str) -> Value {
        let mut content = self.areas[area].clone();
        if area == "qualityprofile" {
            for profile in content.as_array_mut().unwrap() {
                let items = profile["formatItems"].as_array_mut().unwrap();
                let formats = self.areas["customformat"].as_array().unwrap();
                items.retain(|item| formats.iter().any(|format| format["id"] == item["format"]));
                for format in formats {
                    if !items.iter().any(|item| item["format"] == format["id"]) {
                        items.push(
                            json!({"format": format["id"], "name": format["name"], "score": 0}),
                        );
                    }
                }
            }
        }
        content
    }

    fn write(&mut self, area: &str, id: Option<i64>, request: &Seen) -> Reply {
        let body = request.json();
        if let Some(problem) = self.problem(area, &body) {
            return Reply::json(
                &json!([{"propertyName": "x", "errorMessage": problem, "severity": "error"}]),
            )
            .status(400);
        }
        let name = body["name"].as_str().unwrap_or_default().to_owned();
        let is_on = |(key, value): (&String, &Value)| {
            (key.starts_with("enable") || key.starts_with("on")) && *value == true
        };
        if body.as_object().unwrap().iter().any(is_on) {
            if self.broken.contains(&name) {
                return Reply::json(&fixture(
                    self.app,
                    self.version,
                    "indexer-create-test-fails",
                ))
                .status(400);
            }
            if self.doubtful.contains(&name) && request.query("forceSave").is_none() {
                let answer = json!([{"isWarning": true, "propertyName": "", "errorMessage": "No results", "severity": "warning"}]);
                return Reply::json(&answer).status(400);
            }
        }
        if area.starts_with("config-") {
            self.areas.insert(area.to_owned(), body.clone());
            return Reply::json(&body).status(202);
        }
        let place = |items: &Value, id: i64| {
            items
                .as_array()
                .unwrap()
                .iter()
                .position(|item| item["id"] == id)
                .unwrap()
        };
        let (id, status) = match id {
            Some(id) => {
                assert_eq!(body["id"], id, "the app refuses another ID in the body");
                (id, 202)
            }
            None => (self.add(area, json!({})), 201),
        };
        let index = place(&self.areas[area], id);
        let before = self.areas[area][index].clone();
        let mut item = self.template(area, &body, &before);
        let fields = item.as_object_mut().unwrap();
        fields.extend(body.as_object().unwrap().clone());
        fields.insert("id".into(), id.into());
        // It answers with the whole description of each field, also of one that came without it.
        for part in item["specifications"].as_array_mut().into_iter().flatten() {
            for field in part["fields"].as_array_mut().unwrap() {
                field["privacy"] = "normal".into();
            }
        }
        if area == "delayprofile" && status == 201 {
            let count = self.areas[area].as_array().unwrap().len();
            item["order"] = (count - 1).into();
        }
        if !body["fields"].is_null() {
            item["fields"] = self.stored_fields(area, id, &body, &before);
        }
        self.areas.get_mut(area).unwrap()[index] = item.clone();
        Reply::json(&item).status(status)
    }

    /// Rules of the app that a wrong request would break.
    fn problem(&self, area: &str, body: &Value) -> Option<String> {
        let ids = |area: &str| -> BTreeSet<i64> {
            self.areas[area]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|item| item["id"].as_i64())
                .collect()
        };
        let tags = body["tags"].as_array().into_iter().flatten();
        if !tags
            .into_iter()
            .all(|tag| tag.as_i64().is_some_and(|tag| ids("tag").contains(&tag)))
        {
            return Some("Unknown tag".into());
        }
        for (key, target) in [
            ("downloadClientId", "downloadclient"),
            ("indexerId", "indexer"),
        ] {
            if !body[key].is_null()
                && !body[key]
                    .as_i64()
                    .is_some_and(|id| id == 0 || ids(target).contains(&id))
            {
                return Some(format!("Unknown {key}"));
            }
        }
        if area != "qualityprofile" {
            return None;
        }
        let qualities = |profile: &Value| -> BTreeSet<i64> {
            let items = profile["items"].as_array().unwrap().iter();
            let all = items.flat_map(|item| {
                std::iter::once(item).chain(item["items"].as_array().into_iter().flatten())
            });
            all.filter_map(|item| item["quality"]["id"].as_i64())
                .collect()
        };
        if qualities(body) != qualities(&self.areas[area][0]) {
            return Some("Must contain all qualities".into());
        }
        let formats: BTreeSet<i64> = body["formatItems"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["format"].as_i64())
            .collect();
        if formats != ids("customformat") {
            return Some(
                "All Custom Formats and no extra ones need to be present inside your Profile!"
                    .into(),
            );
        }
        let is_cutoff =
            |item: &Value| item["id"] == body["cutoff"] || item["quality"]["id"] == body["cutoff"];
        let has_cutoff = body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| is_cutoff(item) && item["allowed"] == true);
        (!has_cutoff).then(|| "Cutoff must be an allowed quality or group".into())
    }

    /// What the app adds by itself to an item of this kind.
    fn template(&self, area: &str, body: &Value, before: &Value) -> Value {
        if before.as_object().is_some_and(|item| item.len() > 1) || body["implementation"].is_null()
        {
            return before.clone();
        }
        let own = self.areas[area].as_array().unwrap();
        let recorded = fixture(self.app, self.version, area);
        let mut all = own.iter().chain(recorded.as_array().unwrap());
        let same = all.find(|item| {
            item["implementation"] == body["implementation"]
                && item["fields"][0]["type"].is_string()
        });
        same.cloned().unwrap_or_else(|| json!({}))
    }

    /// Keeps a secret that comes back masked, and never gives one out.
    fn stored_fields(&mut self, area: &str, id: i64, body: &Value, before: &Value) -> Value {
        let mut fields = self.template(area, body, before)["fields"].clone();
        if fields.is_null() {
            fields = body["fields"].clone();
        }
        for field in fields.as_array_mut().unwrap() {
            let sent = body["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|sent| sent["name"] == field["name"]);
            let mut value = sent.map_or(Value::Null, |sent| sent["value"].clone());
            let place = format!("{area}/{id}/{}", field["name"].as_str().unwrap());
            if matches!(field["privacy"].as_str(), Some("apiKey" | "password")) {
                match value.as_str() {
                    Some(MASK) if self.secrets.contains_key(&place) => {}
                    Some(secret) if !secret.is_empty() => {
                        self.secrets.insert(place, secret.to_owned());
                        value = MASK.into();
                    }
                    _ => {
                        self.secrets.remove(&place);
                    }
                }
            }
            let field = field.as_object_mut().unwrap();
            if value.is_null() {
                field.remove("value");
            } else {
                field.insert("value".into(), value);
            }
        }
        fields
    }
}

// Transmission

pub struct TransmissionState {
    /// The connection ends without an answer to a change.
    pub drops_writes: bool,
    is_json_rpc: bool,
    settable: BTreeSet<String>,
    pub session: Map<String, Value>,
}

pub fn transmission(version: &'static str) -> Stateful<TransmissionState> {
    let is_json_rpc = version == "latest";
    let (answer, content, facts) = if is_json_rpc {
        ("jsonrpc-session-get", "result", "settable_jsonrpc")
    } else {
        ("session-get", "arguments", "settable_old_protocol")
    };
    let settable = fixture("transmission", version, "facts")[facts].clone();
    let settable = settable
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, fact)| fact["set"] == true);
    let state = TransmissionState {
        drops_writes: false,
        is_json_rpc,
        settable: settable.map(|(name, _)| name.clone()).collect(),
        session: fixture("transmission", version, answer)[content]
            .as_object()
            .unwrap()
            .clone(),
    };
    Stateful::start(state, TransmissionState::answer)
}

impl TransmissionState {
    fn answer(&mut self, request: &Seen) -> Reply {
        const SESSION: &str = "session-0000000000000001";
        if request.header("authorization") != Some("Basic YWRtaW46dHJhbnNtaXNzaW9uLXBhc3Mvd29yZA==")
        {
            return Reply::text(401, "<h1>401: Unauthorized</h1>");
        }
        if request.header("x-transmission-session-id") != Some(SESSION) {
            let refused = Reply::text(409, "<h1>409: Conflict</h1>")
                .header("X-Transmission-Session-Id", SESSION);
            return if self.is_json_rpc {
                refused.header("X-Transmission-Rpc-Version", "6.0.1")
            } else {
                refused
            };
        }
        let call = request.json();
        let result = match call["method"].as_str().unwrap() {
            "session_get" | "session-get" => Value::Object(self.session.clone()),
            "session_set" | "session-set" if self.drops_writes => return Reply::dropped(),
            "session_set" | "session-set" => {
                let arguments = if self.is_json_rpc {
                    &call["params"]
                } else {
                    &call["arguments"]
                };
                for (name, value) in arguments.as_object().unwrap() {
                    // It says "success" also when it does not take the value.
                    let is_known = name != "encryption"
                        || matches!(value.as_str(), Some("required" | "preferred" | "tolerated"));
                    if self.settable.contains(name) && is_known {
                        self.session.insert(name.clone(), value.clone());
                    }
                }
                json!({})
            }
            other => panic!("mediactl does not need {other}"),
        };
        Reply::json(&if self.is_json_rpc {
            json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
        } else {
            json!({"result": "success", "arguments": result})
        })
    }
}

// Jackett

pub struct JackettState {
    version: &'static str,
    pub server: Value,
    /// By ID: the entry of the list, and the configuration.
    pub indexers: BTreeMap<String, (Value, Value)>,
    /// How many requests it does not answer after a change of the server, because it starts again.
    pub away_after_write: usize,
    /// Answers 204 to a change of an indexer, and keeps the old values.
    pub keeps_indexers: bool,
    /// The login does not outlive a change of the server.
    pub forgets_login: bool,
    is_logged_out: bool,
    away: usize,
}

pub fn jackett(version: &'static str) -> Stateful<JackettState> {
    let mut server = fixture("jackett", version, "server-config");
    server["api_key"] = JACKETT_KEY.into();
    let mut indexers = BTreeMap::new();
    let listed = fixture("jackett", version, "indexers-configured");
    let mut config = fixture("jackett", version, "indexer-config");
    let session =
        json!({"id": "mam_id", "type": "inputstring", "name": "mam_id", "value": TRACKER_SESSION});
    config.as_array_mut().unwrap().push(session);
    indexers.insert("mediactl-lab".to_owned(), (listed[0].clone(), config));
    // A public indexer without a login, once in use and once not.
    for (id, is_configured) in [("open-one", true), ("open-two", false)] {
        let entry = json!({"id": id, "name": id, "type": "public", "configured": is_configured});
        let config = json!([
            {"id": "sitelink", "type": "inputstring", "name": "Site Link", "value": "https://open.example.com/"},
            {"id": "sort", "type": "inputselect", "name": "Sort", "value": "added", "options": {"added": "created", "size": "size"}},
            {"id": "info", "type": "displayinfo", "name": "Info", "value": "Text for the web page"}
        ]);
        indexers.insert(id.to_owned(), (entry, config));
    }
    let state = JackettState {
        version,
        server,
        indexers,
        away_after_write: 0,
        away: 0,
        keeps_indexers: false,
        forgets_login: false,
        is_logged_out: false,
    };
    Stateful::start(state, JackettState::answer)
}

impl JackettState {
    /// The value of an item of an indexer.
    pub fn value(&self, indexer: &str, item: &str) -> Value {
        let items = self.indexers[indexer].1.as_array().unwrap();
        items.iter().find(|entry| entry["id"] == item).unwrap()["value"].clone()
    }

    fn answer(&mut self, request: &Seen) -> Reply {
        if self.away > 0 {
            self.away -= 1;
            return Reply::dropped();
        }
        let form: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("password", ADMIN_PASSWORD)
            .finish();
        let cookie = "Jackett=cookie-0123456789; path=/; httponly";
        let is_logged_in = !self.is_logged_out
            && request
                .header("cookie")
                .is_some_and(|text| text.contains("Jackett=cookie-0123456789"));
        match (request.method.as_str(), request.path()) {
            ("GET", "/UI/Login") if request.query("cookiesChecked").is_none() => {
                return Reply::redirect("/UI/TestCookie")
                    .header("Set-Cookie", "TestCookie=1; path=/");
            }
            ("GET", "/UI/Login") => return Reply::text(200, "<html>login</html>"),
            ("POST", "/UI/Dashboard") if request.body == form.as_bytes() => {
                return Reply::redirect("/UI/Dashboard").header("Set-Cookie", cookie);
            }
            _ if !is_logged_in => return Reply::redirect("/UI/Login"),
            _ => {}
        }
        let path = request.path().trim_start_matches("/api/v2.0/").to_owned();
        match (request.method.as_str(), path.as_str()) {
            ("GET", "server/config") => Reply::json(&self.server),
            ("POST", "server/config") => {
                let body = request.json();
                assert_eq!(
                    body["api_key"], JACKETT_KEY,
                    "Jackett would take another key"
                );
                self.server
                    .as_object_mut()
                    .unwrap()
                    .extend(body.as_object().unwrap().clone());
                self.away = self.away_after_write;
                self.is_logged_out = self.forgets_login;
                let mut answer = fixture("jackett", self.version, "server-config-post-cache_ttl");
                answer["APIKey"] = JACKETT_KEY.into();
                answer["AdminPassword"] = JACKETT_HASH.into();
                Reply::json(&answer)
            }
            ("GET", "indexers") => {
                let is_configured = request.query("configured").as_deref() == Some("true");
                let entries = self.indexers.values().map(|(entry, _)| entry.clone());
                Reply::json(
                    &entries
                        .filter(|entry| entry["configured"] == is_configured)
                        .collect(),
                )
            }
            (method, path) => {
                let id = path
                    .trim_start_matches("indexers/")
                    .trim_end_matches("/config");
                let Some((entry, config)) = self.indexers.get_mut(id) else {
                    return Reply::text(500, "");
                };
                if method == "POST" {
                    if !self.keeps_indexers {
                        *config = request.json();
                    }
                    entry["configured"] = true.into();
                    return Reply::text(204, "");
                }
                Reply::json(config)
            }
        }
    }
}

// Plex

pub struct PlexState {
    pub preferences: Value,
    pub sections: Value,
    refused: BTreeSet<String>,
    /// Plex answers 200 to a change of these preferences, or to a new library with this name, and does nothing.
    pub deaf: BTreeSet<String>,
    /// It takes one write, and then it does not answer.
    pub stops_after_write: bool,
    is_stopped: bool,
}

pub fn plex(version: &'static str) -> Stateful<PlexState> {
    let refused = &fixture("plex", version, "facts")["prefs_refused_with_their_own_value"];
    let state = PlexState {
        preferences: fixture("plex", version, "prefs"),
        sections: fixture("plex", version, "sections"),
        refused: refused.as_object().unwrap().keys().cloned().collect(),
        deaf: BTreeSet::new(),
        stops_after_write: false,
        is_stopped: false,
    };
    Stateful::start(state, PlexState::answer)
}

impl PlexState {
    pub fn add_preference(&mut self, id: &str, value: &str) {
        let all = self.preferences["MediaContainer"]["Setting"].as_array_mut();
        let new = json!({"id": id, "value": value, "hidden": false, "type": "text"});
        all.unwrap().push(new);
    }

    pub fn preference(&mut self, id: &str) -> &mut Value {
        let all = self.preferences["MediaContainer"]["Setting"]
            .as_array_mut()
            .unwrap();
        &mut all.iter_mut().find(|item| item["id"] == id).unwrap()["value"]
    }

    fn answer(&mut self, request: &Seen) -> Reply {
        if request.header("x-plex-token") != Some(PLEX_TOKEN) {
            return Reply::text(401, "<html><title>Unauthorized</title></html>");
        }
        if self.is_stopped {
            return Reply::dropped();
        }
        self.is_stopped = self.stops_after_write && request.method != "GET";
        let query = request
            .target
            .split_once('?')
            .map_or("", |(_, query)| query);
        let query: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        match (request.method.as_str(), request.path()) {
            ("GET", "/:/prefs") => Reply::json(&self.preferences),
            ("GET", "/library/sections") => Reply::json(&self.sections),
            ("PUT", "/:/prefs") => {
                let all = self.preferences["MediaContainer"]["Setting"]
                    .as_array_mut()
                    .unwrap();
                for (name, text) in query {
                    if self.refused.contains(&name) {
                        return Reply::text(403, "");
                    }
                    let Some(item) = all.iter_mut().find(|item| item["id"] == *name) else {
                        return Reply::text(400, "");
                    };
                    if self.deaf.contains(&name) {
                        continue;
                    }
                    item["value"] = match item["value"] {
                        Value::Bool(_) => (text == "1").into(),
                        Value::Number(_) => text.parse::<i64>().unwrap().into(),
                        _ => text.into(),
                    };
                }
                Reply::text(200, "")
            }
            ("POST", "/library/sections") => {
                let value = |key: &str| {
                    query
                        .iter()
                        .find(|(name, _)| name == key)
                        .unwrap()
                        .1
                        .clone()
                };
                if self.deaf.contains(&value("name")) {
                    return Reply::text(200, "");
                }
                let paths = query
                    .iter()
                    .filter(|(name, _)| name == "location")
                    .map(|(_, path)| json!({"path": path}));
                let section = json!({
                    "key": "9", "title": value("name"), "type": value("type"), "agent": value("agent"),
                    "scanner": value("scanner"), "language": value("language"), "Location": paths.collect::<Vec<_>>()
                });
                self.sections["MediaContainer"]["Directory"]
                    .as_array_mut()
                    .unwrap()
                    .push(section);
                Reply::text(201, "")
            }
            _ => Reply::text(404, ""),
        }
    }
}

// Tdarr

pub struct TdarrState {
    pub collections: BTreeMap<String, Value>,
    /// Answers 200 to a write, and does nothing.
    pub is_deaf: bool,
}

pub const TDARR_GLOBAL: &str = "SettingsGlobalJSONDB";
pub const TDARR_LIBRARIES: &str = "LibrarySettingsJSONDB";

pub fn tdarr(version: &'static str) -> Stateful<TdarrState> {
    let collections = BTreeMap::from([
        (
            TDARR_GLOBAL.to_owned(),
            fixture("tdarr", version, "settings-global"),
        ),
        (
            TDARR_LIBRARIES.to_owned(),
            fixture("tdarr", version, "libraries"),
        ),
        (
            "FlowsJSONDB".to_owned(),
            json!([{"_id": "lab-flow", "name": "Lab"}]),
        ),
    ]);
    Stateful::start(
        TdarrState {
            collections,
            is_deaf: false,
        },
        TdarrState::answer,
    )
}

impl TdarrState {
    pub fn global(&mut self) -> &mut Value {
        &mut self.collections.get_mut(TDARR_GLOBAL).unwrap()[0]
    }

    pub fn libraries(&mut self) -> &mut Vec<Value> {
        self.collections
            .get_mut(TDARR_LIBRARIES)
            .unwrap()
            .as_array_mut()
            .unwrap()
    }

    fn answer(&mut self, request: &Seen) -> Reply {
        if request.header("x-api-key") != Some(TDARR_KEY) {
            return Reply::text(401, "Unauthorized");
        }
        assert_eq!(request.target, "/api/v2/cruddb");
        let body = request.json();
        let data = &body["data"];
        let documents = self
            .collections
            .get_mut(data["collection"].as_str().unwrap())
            .unwrap();
        let documents = documents.as_array_mut().unwrap();
        match data["mode"].as_str().unwrap() {
            "getAll" => return Reply::json(&json!(documents)),
            _ if self.is_deaf => {}
            "insert" => {
                assert!(!documents.iter().any(|item| item["_id"] == data["docID"]));
                documents.push(data["obj"].clone());
            }
            "update" => {
                let found = documents
                    .iter_mut()
                    .find(|item| item["_id"] == data["docID"])
                    .unwrap();
                found
                    .as_object_mut()
                    .unwrap()
                    .extend(data["obj"].as_object().unwrap().clone());
            }
            other => panic!("mediactl never sends {other}"),
        }
        Reply::text(200, "")
    }
}

/// The config for these fakes.
pub fn service(name: &str, app: &str, fake: &FakeApp) -> String {
    let url = &fake.url;
    let head = format!("[services.{name}]\ntype = \"{app}\"\ntimeout_seconds = 1\n");
    let rest = match app {
        "transmission" => format!(
            "url = \"{url}/transmission/rpc\"\nusername = \"admin\"\npassword = \"{TRANSMISSION_PASSWORD}\"\n"
        ),
        "jackett" => format!(
            "url = \"{url}\"\nalso_known_as = [\"http://jackett:9117\"]\napi_key = \"{JACKETT_KEY}\"\nadmin_password = \"{ADMIN_PASSWORD}\"\n"
        ),
        "plex" => format!("url = \"{url}\"\ntoken = \"{PLEX_TOKEN}\"\n"),
        "tdarr" => format!("url = \"{url}\"\napi_key = \"{TDARR_KEY}\"\n"),
        _ => format!("url = \"{url}\"\napi_key = \"{RADARR_KEY}\"\n"),
    };
    head + &rest
}

/// A home with these services, and the directory D of the exports.
pub struct Lab {
    pub home: Home,
    pub directory: PathBuf,
}

impl Lab {
    pub fn new(services: &[String]) -> Self {
        let home = Home::with_config(&services.concat());
        let directory = home.directory.path().join("d");
        Self { home, directory }
    }

    /// `config <command> --dir D <more>`. No run may ever show a secret that an app has.
    pub fn run(&self, command: &str, more: &[&str]) -> Run {
        // A pause ends at once, so a test does not wait for an app that starts again.
        let clock = Clock::at("2026-06-15T12:00:00Z").with_pauses(100);
        let argv = [
            &["config", command, "--dir", self.directory.to_str().unwrap()],
            more,
        ]
        .concat();
        let run = self.home.run_with(
            &argv,
            Input {
                clock: Some(&clock),
                ..Input::default()
            },
        );
        for secret in STORED_SECRETS {
            assert!(
                !run.out.contains(secret) && !run.err.contains(secret),
                "{argv:?} showed {secret}"
            );
        }
        run
    }

    pub fn export(&self) {
        let run = self.run("export", &[]);
        assert_eq!(run.code, 0, "{}", run.err);
    }

    pub fn apply(&self, more: &[&str]) -> Run {
        self.run("apply", &[&["--yes"], more].concat())
    }

    /// The items of a diff.
    pub fn diff(&self) -> Vec<Value> {
        let run = self.run("diff", &[]);
        let items = run.json["items"]
            .as_array()
            .unwrap_or_else(|| panic!("{}", run.err))
            .clone();
        assert_eq!(
            run.code,
            if items.is_empty() { 0 } else { 21 },
            "{}",
            run.err
        );
        items
    }

    fn path(&self, file: &str) -> PathBuf {
        self.directory.join(format!("{file}.json"))
    }

    /// `file` is `radarr/indexer`.
    pub fn read(&self, file: &str) -> Value {
        serde_json::from_str(&fs::read_to_string(self.path(file)).unwrap()).unwrap()
    }

    pub fn write(&self, file: &str, content: &Value) {
        fs::write(self.path(file), content.to_string()).unwrap();
    }

    pub fn edit(&self, file: &str, change: impl FnOnce(&mut Value)) {
        let mut content = self.read(file);
        change(&mut content);
        self.write(file, &content);
    }

    /// Puts D back to what `tree` gave.
    pub fn restore(&self, tree: &BTreeMap<String, Vec<u8>>) {
        fs::remove_dir_all(&self.directory).unwrap();
        for (name, bytes) in tree {
            let path = self.directory.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
    }

    /// Every file and its bytes, by its path below D.
    pub fn tree(&self) -> BTreeMap<String, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut open = vec![self.directory.clone()];
        while let Some(directory) = open.pop() {
            for entry in fs::read_dir(directory).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path.is_dir() && !path.is_symlink() {
                    open.push(path);
                } else {
                    let name = path
                        .strip_prefix(&self.directory)
                        .unwrap()
                        .display()
                        .to_string();
                    found.insert(name, fs::read(path).unwrap_or_default());
                }
            }
        }
        found
    }
}

/// The requests that change something. Transmission and Tdarr also read with POST.
pub fn writes(app: &FakeApp) -> Vec<String> {
    let is_write = |line: &String| {
        !line.starts_with("GET ")
            && !line.starts_with("POST /UI/Dashboard")
            && !line.contains("\"getAll\"")
            && !line.contains("session_get")
            && !line.contains("session-get")
            && !line.ends_with("/transmission/rpc")
    };
    app.lines().into_iter().filter(is_write).collect()
}
