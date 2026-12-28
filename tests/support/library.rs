//! Radarr and Sonarr with a small library, a queue and indexers. The answers are the recorded ones in `tests/fixtures`;
//! only the state between two calls is made here.

use std::fs;
use std::sync::Mutex;

use serde_json::{Value, json};

use super::apps::RADARR_KEY;
use super::home::Home;
use super::server::{FakeApp, Reply, Seen};

pub const VERSIONS: [&str; 2] = ["oldest", "latest"];

/// The answer that the real app gave, with its status.
pub fn recorded(app: &str, version: &str, name: &str) -> Reply {
    let directory = format!(
        "{}/tests/fixtures/{app}/{version}",
        env!("CARGO_MANIFEST_DIR")
    );
    let read = |name: &str| fs::read_to_string(format!("{directory}/{name}"));
    let body = read(name)
        .or_else(|_| read(&name.replace(".json", ".txt")))
        .unwrap_or_else(|_| panic!("there is no {name} of {app} {version}"));
    let index: Value = serde_json::from_str(&read("index.json").unwrap()).unwrap();
    let entry = index
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap();
    let status = u16::try_from(entry["status"].as_u64().unwrap()).unwrap();
    Reply::text(status, &body).header(
        "Content-Type",
        entry["content_type"].as_str().unwrap_or("text/plain"),
    )
}

pub fn recorded_json(app: &str, version: &str, name: &str) -> Value {
    let Reply::Answer { body, .. } = recorded(app, version, name) else {
        unreachable!("a recorded answer is an answer")
    };
    serde_json::from_slice(&body).unwrap()
}

/// The ID in the recorded queue of the download with this word in its name: `SHORT` is stuck, `STALLED` has no source and
/// `SLOW` is on its way.
pub fn queue_id(app: &str, version: &str, word: &str) -> String {
    let queue = recorded_json(app, version, "queue.json");
    let mut records = queue["records"].as_array().unwrap().iter();
    let item = records.find(|item| item["title"].as_str().unwrap().contains(word));
    item.unwrap()["id"].to_string()
}

pub struct Library {
    app: &'static str,
    version: &'static str,
    state: Mutex<State>,
}

pub struct State {
    /// Movies or series.
    pub items: Vec<Value>,
    pub queue: Vec<Value>,
    pub blocklist: Vec<Value>,
    pub episodes: Vec<Value>,
    pub profiles: Vec<Value>,
    pub root_folders: Vec<Value>,
    pub releases: Vec<Value>,
    /// Episode files. A movie holds its own.
    pub files: Vec<Value>,
    pub extra_files: Vec<Value>,
    pub media_management: Value,
    /// What happened to a movie or a season, as the app keeps it.
    pub events: Vec<Value>,
    /// How often the app answers a search with one that it started itself.
    pub own_searches: u32,
}

/// A file as both apps describe it. Give it the fields that matter to the test.
pub fn media_file(id: u32, quality: &str, languages: &[&str], more: &Value) -> Value {
    let languages: Vec<Value> = languages
        .iter()
        .map(|name| json!({"id": 1, "name": name}))
        .collect();
    let mut file = json!({
        "id": id,
        "relativePath": format!("file {id}.mkv"),
        "path": format!("/data/film/file {id}.mkv"),
        "size": 1_500_000_000,
        "dateAdded": "2026-06-01T10:00:00Z",
        "languages": languages,
        "quality": {"quality": {"id": 1, "name": quality, "source": "x", "resolution": 1080},
            "revision": {"version": 1, "real": 0, "isRepack": false}},
        "mediaInfo": {"videoCodec": "x264", "resolution": "1920x800", "audioLanguages": "eng"},
        "qualityCutoffNotMet": false,
    });
    for (name, value) in more.as_object().unwrap() {
        file[name] = value.clone();
    }
    file
}

/// Gives a movie of the library this file, as the version writes it.
pub fn give_file(movie: &mut Value, file: Value) {
    movie["hasFile"] = true.into();
    movie["sizeOnDisk"] = file["size"].clone();
    if movie.get("movieFileId").is_some() {
        movie["movieFileId"] = file["id"].clone();
    }
    movie["movieFile"] = file;
}

/// The app grabbed file 7 for these episodes, or for a movie without any.
pub fn grabbed_file_7(state: &mut State, episodes: &[u32]) {
    let data = json!({"fileId": "7"});
    let event = |id: u32, kind: &str, data: &Value| json!({"id": id, "eventType": kind, "downloadId": "ABC", "sourceTitle": "Film.2008.CAM-LAB", "data": data});
    state.events = vec![event(21, "grabbed", &json!({}))];
    for (id, episode) in (21..).zip(episodes) {
        let mut grab = event(id, "grabbed", &json!({}));
        grab["episodeId"] = (*episode).into();
        state.events.retain(|event| event["id"] != id);
        state.events.push(grab);
    }
    state
        .events
        .push(event(31, "downloadFolderImported", &data));
}

impl Library {
    pub fn new(app: &'static str, version: &'static str) -> Self {
        let list = |name: &str| -> Vec<Value> {
            let value = recorded_json(app, version, name);
            let items = value.get("records").unwrap_or(&value);
            items.as_array().unwrap().clone()
        };
        let is_radarr = app == "radarr";
        // The recording keeps two profiles. The items use this one.
        let mut profiles = list("qualityprofile.json");
        profiles.push(json!({"id": 6, "name": "HD - 720p/1080p"}));
        Self {
            app,
            version,
            state: Mutex::new(State {
                items: list(if is_radarr {
                    "movie-list.json"
                } else {
                    "series-list.json"
                }),
                queue: list("queue.json"),
                blocklist: Vec::new(),
                episodes: if is_radarr {
                    Vec::new()
                } else {
                    list("episodes.json")
                },
                profiles,
                root_folders: list("rootfolder.json"),
                releases: list("releases.json"),
                files: Vec::new(),
                extra_files: Vec::new(),
                media_management: recorded_json(app, version, "config-mediamanagement.json"),
                events: Vec::new(),
                own_searches: 0,
            }),
        }
    }

    /// Changes what the app has, before it starts.
    pub fn with(self, change: impl FnOnce(&mut State)) -> Self {
        change(&mut self.state.lock().unwrap());
        self
    }

    pub fn start(self) -> FakeApp {
        self.start_with(|_| None)
    }

    /// `first` can answer in place of the app.
    pub fn start_with(
        self,
        first: impl Fn(&Seen) -> Option<Reply> + Send + Sync + 'static,
    ) -> FakeApp {
        FakeApp::start(move |request| first(request).unwrap_or_else(|| self.reply(request)))
    }

    fn recorded(&self, name: &str) -> Reply {
        recorded(self.app, self.version, name)
    }

    pub fn reply(&self, request: &Seen) -> Reply {
        if request.header("x-api-key") != Some(RADARR_KEY) {
            return self.recorded("wrong-key.txt");
        }
        let path = request.path().strip_prefix("/api/v3/").unwrap_or("");
        let parts: Vec<&str> = path.split('/').collect();
        let mut state = self.state.lock().unwrap();
        let (item, id_field) = if self.app == "radarr" {
            ("movie", "tmdbId")
        } else {
            ("series", "tvdbId")
        };
        match (request.method.as_str(), parts.as_slice()) {
            ("GET", [name]) if *name == item => {
                let wanted = request.query(id_field);
                let is_wanted = |entry: &&Value| {
                    wanted
                        .as_ref()
                        .is_none_or(|id| is_number(&entry[id_field], id))
                };
                Reply::json(&state.items.iter().filter(is_wanted).cloned().collect())
            }
            ("GET", ["movie", "lookup"]) => match request.query("term").as_deref() {
                Some("big buck bunny") => self.recorded("movie-lookup.json"),
                _ => self.recorded("movie-lookup-empty.json"),
            },
            ("GET", ["movie", "lookup", "tmdb"]) => {
                self.look_up_movie(&request.query("tmdbId").unwrap())
            }
            ("GET", ["series", "lookup"]) => self.look_up_series(&request.query("term").unwrap()),
            ("GET", [name, id]) if *name == item => found(&state.items, id),
            ("POST", [name]) if *name == item => self.add(&mut state, id_field, request.json()),
            ("PUT", ["series", id]) => {
                let body = request.json();
                let entry = state
                    .items
                    .iter_mut()
                    .find(|entry| is_number(&entry["id"], id));
                *entry.unwrap() = body.clone();
                Reply::json(&body).status(202)
            }
            ("GET", ["episode"]) => {
                let fits = |entry: &&Value| {
                    ["seriesId", "seasonNumber"].iter().all(|name| {
                        request
                            .query(name)
                            .is_none_or(|value| is_number(&entry[*name], &value))
                    })
                };
                Reply::json(&state.episodes.iter().filter(fits).cloned().collect())
            }
            ("PUT", ["episode", "monitor"]) => {
                let body = request.json();
                let ids = body["episodeIds"].as_array().unwrap();
                for entry in &mut state.episodes {
                    if ids.contains(&entry["id"]) {
                        entry["monitored"] = body["monitored"].clone();
                    }
                }
                Reply::json(&json!([])).status(202)
            }
            ("GET", ["qualityprofile"]) => Reply::json(&json!(state.profiles)),
            ("GET", ["rootfolder"]) => Reply::json(&json!(state.root_folders)),
            ("GET", ["release"]) => Reply::json(&json!(state.releases)),
            ("POST", ["release"]) => {
                let body = request.json();
                let is_known = |entry: &Value| {
                    entry["guid"] == body["guid"] && entry["indexerId"] == body["indexerId"]
                };
                self.recorded(if state.releases.iter().any(is_known) {
                    "grab-ok.json"
                } else {
                    "grab-not-in-cache.json"
                })
            }
            ("GET", ["queue"]) => page(&state.queue, request),
            ("DELETE", ["queue", id]) => self.remove(&mut state, id, request),
            ("GET", ["blocklist"]) => page(&state.blocklist, request),
            ("GET", ["history", "since"]) => {
                // This call gives the oldest first.
                let mut records = recorded_json(self.app, self.version, "history.json")["records"]
                    .as_array()
                    .unwrap()
                    .clone();
                records.reverse();
                Reply::json(&json!(records))
            }
            ("GET", ["indexer"]) => self.recorded("indexer.json"),
            ("POST", ["indexer", "testall"]) => {
                self.recorded("indexer-testall-after-changed-put.json")
            }
            ("POST", ["command"]) => self.start_command(&mut state, request),
            (method, parts) => self.file_reply(&mut state, method, parts),
        }
    }

    fn start_command(&self, state: &mut State, request: &Seen) -> Reply {
        let mut answer = recorded_json(self.app, self.version, "command-search.json");
        answer["name"] = request.json()["name"].clone();
        if state.own_searches > 0 {
            state.own_searches -= 1;
            answer["id"] = 99.into();
            answer["trigger"] = "unspecified".into();
        }
        Reply::json(&answer).status(201)
    }

    /// What the app says about media files, and the deletion of one.
    fn file_reply(&self, state: &mut State, method: &str, parts: &[&str]) -> Reply {
        match (method, parts) {
            ("GET", ["qualitydefinition"]) => self.recorded("qualitydefinition.json"),
            ("GET", ["language"]) => Reply::json(&json!([
                {"id": -2, "name": "Original", "nameLower": "original"},
                {"id": 0, "name": "Unknown", "nameLower": "unknown"},
                {"id": 1, "name": "English", "nameLower": "english"},
                {"id": 2, "name": "French", "nameLower": "french"},
            ])),
            ("GET", ["config", "mediamanagement"]) => Reply::json(&state.media_management),
            ("GET", ["extrafile"]) if self.app == "radarr" => {
                Reply::json(&json!(state.extra_files))
            }
            ("GET", ["history", "movie" | "series"]) => Reply::json(&json!(state.events)),
            ("POST", ["history", "failed", _]) => Reply::json(&json!({})),
            ("GET", ["episodefile"]) => Reply::json(&json!(state.files)),
            ("GET", ["episodefile", id]) => found(&state.files, id),
            ("DELETE", ["moviefile" | "episodefile", id]) => delete_file(state, id),
            _ => not_found(),
        }
    }

    fn look_up_movie(&self, tmdb_id: &str) -> Reply {
        let known = recorded_json(self.app, self.version, "movie-lookup.json");
        match known
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| is_number(&entry["tmdbId"], tmdb_id))
        {
            Some(entry) => Reply::json(entry),
            // Checked in both versions: not a 404.
            None => Reply::json(&json!({
                "message": format!("Movie with tmdbId {tmdb_id} was not found, it may have been removed from TMDb."),
            }))
            .status(500),
        }
    }

    fn look_up_series(&self, term: &str) -> Reply {
        let known = recorded_json(self.app, self.version, "series-lookup.json");
        let Some(id) = term.strip_prefix("tvdb:") else {
            return self.recorded(if term == "pioneer one" {
                "series-lookup.json"
            } else {
                "series-lookup-empty.json"
            });
        };
        let is_wanted = |entry: &&Value| is_number(&entry["tvdbId"], id);
        Reply::json(
            &known
                .as_array()
                .unwrap()
                .iter()
                .filter(is_wanted)
                .cloned()
                .collect(),
        )
    }

    fn add(&self, state: &mut State, id_field: &str, mut body: Value) -> Reply {
        let has = |list: &[Value], name: &str, value: &Value| {
            list.iter().any(|entry| entry[name] == *value)
        };
        if has(&state.items, id_field, &body[id_field]) {
            return self.recorded("add-existing.json");
        }
        if !has(&state.profiles, "id", &body["qualityProfileId"]) {
            return self.recorded("add-bad-profile.json");
        }
        // The oldest version accepts any folder.
        if self.version == "latest" && !has(&state.root_folders, "path", &body["rootFolderPath"]) {
            return self.recorded("add-bad-root.json");
        }
        body["id"] = 44.into();
        body["path"] = format!("{}/new", body["rootFolderPath"].as_str().unwrap()).into();
        state.items.push(body.clone());
        Reply::json(&body).status(201)
    }

    /// Like the app: every item of the same download goes, and only what the app grabbed itself is blocked.
    fn remove(&self, state: &mut State, id: &str, request: &Seen) -> Reply {
        let Some(item) = state
            .queue
            .iter()
            .find(|entry| is_number(&entry["id"], id))
            .cloned()
        else {
            return self.recorded("queue-delete-unknown.json");
        };
        let is_same = |entry: &Value| entry["downloadId"] == item["downloadId"];
        let episodes: Vec<Value> = state
            .queue
            .iter()
            .filter(|entry| is_same(entry))
            .map(|entry| entry["episodeId"].clone())
            .collect();
        state.queue.retain(|entry| !is_same(entry));
        if request.query("blocklist").as_deref() == Some("true") && item["grabbedElsewhere"] != true
        {
            let id = state.blocklist.len() + 1;
            let mut entry =
                recorded_json(self.app, self.version, "blocklist.json")["records"][0].clone();
            entry["id"] = id.into();
            entry["sourceTitle"] = item["title"].clone();
            if self.app == "radarr" {
                entry["movieId"] = item["movieId"].clone();
            } else {
                entry["seriesId"] = item["seriesId"].clone();
                entry["episodeIds"] = episodes.into();
            }
            state.blocklist.insert(0, entry);
        }
        self.recorded("queue-delete-blocklist.txt")
    }
}

/// Whether this is the number that a path or a query names.
fn is_number(value: &Value, text: &str) -> bool {
    text.parse::<u64>().is_ok_and(|number| *value == number)
}

/// Like the app: an empty answer, and the item stays without a file.
fn delete_file(state: &mut State, id: &str) -> Reply {
    let is_file = |file: &Value| is_number(&file["id"], id);
    let known = state.files.iter().any(is_file)
        || state.items.iter().any(|item| is_file(&item["movieFile"]));
    if !known {
        return not_found();
    }
    state.files.retain(|file| !is_file(file));
    for item in &mut state.items {
        if is_file(&item["movieFile"]) {
            item["movieFile"] = Value::Null;
            item["hasFile"] = false.into();
        }
    }
    for episode in &mut state.episodes {
        if is_number(&episode["episodeFileId"], id) {
            episode["episodeFileId"] = 0.into();
        }
    }
    Reply::text(200, "")
}

fn not_found() -> Reply {
    Reply::json(&json!({"message": "NotFound"})).status(404)
}

fn found(items: &[Value], id: &str) -> Reply {
    items
        .iter()
        .find(|entry| is_number(&entry["id"], id))
        .map_or_else(not_found, Reply::json)
}

fn page(items: &[Value], request: &Seen) -> Reply {
    let number = |name: &str, default: usize| {
        request
            .query(name)
            .map_or(default, |text| text.parse().unwrap())
    };
    let (page, size) = (number("page", 1), number("pageSize", 10));
    let records: Vec<&Value> = items.iter().skip((page - 1) * size).take(size).collect();
    Reply::json(
        &json!({"page": page, "pageSize": size, "totalRecords": items.len(), "records": records}),
    )
}

/// A config with these services: name and address. They all have the same key, and one second of patience.
pub fn home(services: &[(&str, &str)]) -> Home {
    let text: Vec<String> = services
        .iter()
        .map(|(name, url)| {
            format!("[services.{name}]\nurl = \"{url}\"\ntimeout_seconds = 1\napi_key = \"{RADARR_KEY}\"\n")
        })
        .collect();
    Home::with_config(&text.concat())
}

/// The requests that can change something.
pub fn writes(app: &FakeApp) -> Vec<String> {
    app.seen()
        .iter()
        .filter(|request| request.method != "GET")
        .map(|request| request.line().replace("/api/v3/", ""))
        .collect()
}
