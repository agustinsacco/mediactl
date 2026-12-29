//! A Tdarr that remembers what was changed, and a Plex that plays. Built from the recordings in `tests/fixtures`.

use std::fs;
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};

use super::apps::{PLEX_TOKEN, TDARR_KEY};
use super::server::{FakeApp, Reply, Seen};

pub const NODE: &str = "lab-node";
pub const OTHER_NODE: &str = "other-node";
pub const FILE: &str = "/media/tdarr/long.mkv";

fn text(app: &str, version: &str, name: &str) -> String {
    let root = env!("CARGO_MANIFEST_DIR");
    let path = format!("{root}/tests/fixtures/{app}/{version}/{name}");
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

pub fn fixture(app: &str, version: &str, name: &str) -> Value {
    serde_json::from_str(&text(app, version, name)).unwrap()
}

/// Kills the program that asks, before or after the request with this number took effect.
pub struct Killer {
    at: usize,
    is_after: bool,
    /// The test sets it when the program has started.
    pub process: AtomicI32,
    requests: AtomicUsize,
}

impl Killer {
    pub fn new(at: usize, is_after: bool) -> Self {
        Self {
            at,
            is_after,
            process: AtomicI32::new(0),
            requests: AtomicUsize::new(0),
        }
    }

    fn around(&self, answer: impl FnOnce() -> Reply) -> Reply {
        if self.requests.fetch_add(1, Ordering::SeqCst) != self.at {
            return answer();
        }
        if self.is_after {
            answer();
        }
        while self.process.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        kill(
            Pid::from_raw(self.process.load(Ordering::SeqCst)),
            Signal::SIGKILL,
        )
        .unwrap();
        Reply::dropped()
    }
}

pub struct TdarrState {
    version: &'static str,
    pub nodes: Value,
    pub settings: Value,
    pub staged: Vec<Value>,
    pub files: Vec<Value>,
    /// The paths of files that are not at their place on the disk.
    pub away: Vec<String>,
    pub jobs: Vec<Value>,
    /// The names of all reports. Only the recorded one has a text.
    pub reports: Vec<String>,
    pub libraries: Value,
    pub statistics: Value,
    pub killer: Option<Arc<Killer>>,
    /// Answers for a path instead of the normal one.
    pub broken: Vec<(&'static str, Reply)>,
    /// It changes the state, and this is its answer.
    pub lost: Vec<(&'static str, Reply)>,
    /// Says "OK" to a change of a node, and does nothing.
    pub is_deaf: bool,
    /// The same for the switch for all nodes.
    pub is_switch_deaf: bool,
    /// After the first change of a node, the list of nodes gets this answer.
    pub nodes_after_change: Option<Reply>,
}

pub struct FakeTdarr {
    pub app: FakeApp,
    state: Arc<Mutex<TdarrState>>,
}

impl FakeTdarr {
    /// Two nodes. `lab-node` encodes `long.mkv`, and `other-node` another file. `broken.mkv` has failed.
    pub fn new(version: &'static str) -> Self {
        let mut nodes = fixture("tdarr", version, "nodes-busy.json");
        nodes.as_object_mut().unwrap().remove("no-such-node");
        // The recording is from the first seconds of the encode.
        for node in nodes.as_object_mut().unwrap().values_mut() {
            for worker in node["workers"].as_object_mut().unwrap().values_mut() {
                worker["ETA"] = "2:46:36".into();
            }
        }
        let node = nodes.as_object().unwrap().values().next().unwrap().clone();
        let mut other = node.clone();
        other["_id"] = "other-id".into();
        other["nodeName"] = OTHER_NODE.into();
        let (_, mut worker) = first(&node["workers"]);
        worker["_id"] = "other-worker".into();
        worker["file"] = "/media/tdarr/other.mkv".into();
        worker["job"]["jobId"] = "other-job".into();
        other["workers"] = json!({ "other-worker": worker });
        nodes["other-id"] = other;

        let staged = fixture("tdarr", version, "staged-busy.json")[0].clone();
        assert_eq!(staged["status"], "processing");
        let mut files = fixture("tdarr", version, "files.json");
        for file in files.as_array_mut().unwrap() {
            if file["_id"] == FILE {
                file["TranscodeDecisionMaker"] = "Queued".into();
            }
        }
        let state = Arc::new(Mutex::new(TdarrState {
            version,
            nodes,
            settings: fixture("tdarr", version, "settings-global.json")[0].clone(),
            staged: vec![staged],
            files: files.as_array().unwrap().clone(),
            away: Vec::new(),
            jobs: fixture("tdarr", version, "jobs-db.json")
                .as_array()
                .unwrap()
                .clone(),
            reports: serde_json::from_value(fixture("tdarr", version, "reports-of-file.json"))
                .unwrap(),
            libraries: fixture("tdarr", version, "libraries.json"),
            statistics: fixture("tdarr", version, "statistics.json"),
            killer: None,
            broken: Vec::new(),
            lost: Vec::new(),
            is_deaf: false,
            is_switch_deaf: false,
            nodes_after_change: None,
        }));
        let shared = Arc::clone(&state);
        let app = FakeApp::start(move |request| {
            let killer = shared.lock().unwrap().killer.clone();
            let answer = || shared.lock().unwrap().answer(request);
            match killer {
                Some(killer) => killer.around(answer),
                None => answer(),
            }
        });
        Self { app, state }
    }

    pub fn state(&self) -> MutexGuard<'_, TdarrState> {
        self.state.lock().unwrap()
    }

    /// The requests that change something, without the reads.
    pub fn changes(&self) -> Vec<String> {
        let is_change = |line: &String| {
            !line.starts_with("GET ")
                && [
                    "/update-node",
                    "/cancel-worker-item",
                    "/transcode-user-verdict",
                    "\"mode\":\"update\"",
                ]
                .iter()
                .any(|part| line.contains(part))
        };
        self.app.lines().into_iter().filter(is_change).collect()
    }

    pub fn node_id(&self) -> String {
        let state = self.state();
        let nodes = state.nodes.as_object().unwrap();
        let (id, _) = nodes
            .iter()
            .find(|(_, node)| node["nodeName"] == NODE)
            .unwrap();
        id.clone()
    }

    /// The job is in a flow like the one of the lab, and this many of its plugins have ended.
    pub fn use_flow(&self, ended: i64) {
        let names = [
            "inputFile",
            "ffmpegCommandExecute",
            "customFunction",
            "customFunction",
            "replaceOriginalFile",
        ];
        let plugin = |(index, name): (i64, &str)| {
            let run = json!({ "successTime": 1_798_412_900_000 + index, "outputNumber": 1 });
            let runs = if index < ended { vec![run] } else { Vec::new() };
            json!({ "id": format!("lab::{index}"), "pluginName": name, "sourceRepo": "Community", "runs": runs })
        };
        let edge = |index: i64| json!({ "source": format!("lab::{index}"), "sourceHandle": "1", "target": format!("lab::{}", index + 1) });
        let plugins: Vec<Value> = (0..).zip(names).map(plugin).collect();
        let edges: Vec<Value> = (0..4).map(edge).collect();
        let item = &mut self.state().staged[0];
        item["workerGenus"] = "flow".into();
        item["flowPluginHandler"] = json!({ "flowPluginStates": plugins, "flowEdges": edges });
    }

    pub fn set_eta(&self, eta: &str) {
        let id = self.node_id();
        let mut state = self.state();
        let workers = state.nodes[&id]["workers"].as_object_mut().unwrap();
        for worker in workers.values_mut() {
            worker["ETA"] = eta.into();
        }
    }

    pub fn give_node_a_new_id(&self, new: &str) {
        let old = self.node_id();
        let mut state = self.state();
        let nodes = state.nodes.as_object_mut().unwrap();
        let mut node = nodes.remove(&old).unwrap();
        node["_id"] = new.into();
        nodes.insert(new.to_owned(), node);
    }

    pub fn is_paused(&self, name: &str) -> bool {
        let state = self.state();
        let nodes = state.nodes.as_object().unwrap();
        let node = nodes
            .values()
            .find(|node| node["nodeName"] == name)
            .unwrap();
        node["nodePaused"].as_bool().unwrap()
    }

    /// Some seconds later: cancelled workers are gone, and their items say so. Checked on the real app.
    pub fn let_cancelled_workers_report(&self) {
        let mut state = self.state();
        let mut gone = Vec::new();
        for node in state.nodes.as_object_mut().unwrap().values_mut() {
            let workers = node["workers"].as_object_mut().unwrap();
            workers.retain(|_, worker| {
                let is_cancelled = worker["isCancelled"] == true;
                if is_cancelled {
                    gone.push(worker["job"]["jobId"].clone());
                }
                !is_cancelled
            });
        }
        for item in &mut state.staged {
            if gone.contains(&item["job"]["jobId"]) {
                item["status"] = "transcodeCancelled".into();
            }
        }
    }

    pub fn file_status(&self, id: &str) -> String {
        let state = self.state();
        let file = state.files.iter().find(|file| file["_id"] == id).unwrap();
        file["TranscodeDecisionMaker"].as_str().unwrap().to_owned()
    }
}

fn first(object: &Value) -> (String, Value) {
    let (key, value) = object.as_object().unwrap().iter().next().unwrap();
    (key.clone(), value.clone())
}

fn merge(target: &mut Value, fields: &Value) {
    for (key, value) in fields.as_object().unwrap() {
        target[key] = value.clone();
    }
}

impl TdarrState {
    fn answer(&mut self, request: &Seen) -> Reply {
        let answer = self.normal_answer(request);
        let path = request.path().trim_start_matches("/api/v2/");
        let lost = self.lost.iter().find(|(lost, _)| *lost == path);
        lost.map_or(answer, |(_, reply)| reply.clone())
    }

    fn normal_answer(&mut self, request: &Seen) -> Reply {
        let path = request.path().trim_start_matches("/api/v2/").to_owned();
        if let Some((_, reply)) = self.broken.iter().find(|(broken, _)| *broken == path) {
            return reply.clone();
        }
        let recorded = |name: &str| Reply::json(&fixture("tdarr", self.version, name));
        if path == "status" {
            return recorded("status.json");
        }
        // An old Tdarr has no login. Its answer to a wrong key is the normal one.
        if self.version == "latest" && request.header("x-api-key") != Some(TDARR_KEY) {
            return recorded("wrong-key.json").status(401);
        }
        if request.method == "GET" {
            return match path.as_str() {
                "get-nodes" => Reply::json(&self.nodes),
                _ => Reply::text(404, &text("tdarr", self.version, "unknown-path.txt")),
            };
        }
        let data = request.json()["data"].clone();
        match path.as_str() {
            "cruddb" => self.crud(&data),
            "update-node" => {
                // An unknown node is no error, and an old Tdarr then has a new entry.
                let id = data["nodeID"].as_str().unwrap();
                if let Some(reply) = self.nodes_after_change.take() {
                    self.broken.push(("get-nodes", reply));
                }
                if self.is_deaf {
                    return Reply::text(200, "OK");
                }
                if self.version == "oldest" || self.nodes.get(id).is_some() {
                    merge(&mut self.nodes[id], &data["nodeUpdates"]);
                }
                Reply::text(200, "OK")
            }
            "cancel-worker-item" => {
                assert_eq!(data["cause"], "user");
                let node = &mut self.nodes[data["nodeID"].as_str().unwrap()];
                let worker = data["workerID"].as_str().unwrap();
                if node["workers"].get(worker).is_some() {
                    node["workers"][worker]["isCancelled"] = true.into();
                }
                Reply::text(200, "OK")
            }
            "scan-individual-file" => self.scan(&data["file"], &data["scanTypes"]),
            "transcode-user-verdict" => {
                assert_eq!(data["verdict"], "reset");
                self.staged.retain(|item| *item != data["obj"]);
                Reply::text(200, "OK")
            }
            "client/status-tables" => {
                assert_eq!(data["opts"]["table"], "table3");
                let mut files = self.files.clone();
                // The table of an old Tdarr can still have a file that is no longer in error. Checked.
                let is_listed = |file: &Value| {
                    file["TranscodeDecisionMaker"] == "Transcode error" || file["isStale"] == true
                };
                files.retain(is_listed);
                table(&files, &data)
            }
            "client/jobs" => {
                // Checked on a real 3.14.00 with 6789 jobs, beside the recordings: a filter of `status` finds a part of
                // the text, one of `_id` finds exactly that job, and the sort works in both directions.
                let filter = &data["filters"][0];
                let wanted = filter["value"].as_str().unwrap();
                let mut jobs = self.jobs.clone();
                jobs.retain(|job| match filter["id"].as_str().unwrap() {
                    "status" => job["status"].as_str().unwrap().contains(wanted),
                    "_id" => job["_id"] == wanted,
                    other => panic!("nobody checked a filter of {other}"),
                });
                assert_eq!(data["sorts"][0]["id"], "start");
                jobs.sort_by_key(|job| job["start"].as_i64());
                if data["sorts"][0]["desc"] == true {
                    jobs.reverse();
                }
                table(&jobs, &data)
            }
            "list-footprintId-reports" => {
                let start = format!("{}()", data["footprintId"].as_str().unwrap());
                let mut reports = self.reports.clone();
                reports.retain(|name| name.starts_with(&start));
                Reply::json(&json!(reports))
            }
            "read-job-file" => {
                let reports = fixture("tdarr", self.version, "reports-of-file.json");
                let parts: Vec<&str> = reports[0].as_str().unwrap().split("()").collect();
                let is_known = data["jobFileId"] == reports[0]
                    && data["footprintId"] == parts[0]
                    && data["jobId"] == parts[3];
                if is_known {
                    recorded("job-report.json")
                } else {
                    recorded("read-job-file-unknown.json").status(400)
                }
            }
            "stats/get-pies" if self.version == "latest" => {
                assert_eq!(data["libraryId"], "lab-library");
                recorded("pies.json")
            }
            "stats/get-pies" => Reply::text(404, &text("tdarr", self.version, "pies.txt"))
                .header("Content-Type", "text/html"),
            other => panic!("the lab did not record {other}"),
        }
    }

    /// The words are those of both versions, for a file that is there and for one that is not.
    fn scan(&self, file: &Value, types: &Value) -> Reply {
        let id = file["_id"].as_str().unwrap();
        assert_eq!(file["file"], id);
        assert_eq!(types["exifToolScan"], true);
        let is_known = self.files.iter().any(|file| file["_id"] == id);
        let reads = if is_known && !self.away.iter().any(|away| away == id) {
            json!({ "ffProbeRead": "success", "exiftoolRead": "success" })
        } else {
            json!({
                "ffProbeRead": format!("\"FFprobe was unable to extract any data from this file: {id} as the FFprobe result is {{}}\""),
                "exiftoolRead": format!("\"File not found - {id}\""),
            })
        };
        Reply::json(&json!({ "_id": id, "file": id, "scannerReads": reads }))
    }

    fn crud(&mut self, data: &Value) -> Reply {
        let id = &data["docID"];
        let collection = data["collection"].as_str().unwrap();
        match (collection, data["mode"].as_str().unwrap()) {
            ("SettingsGlobalJSONDB", "getById") if id == "globalsettings" => {
                Reply::json(&self.settings)
            }
            ("SettingsGlobalJSONDB", "update") if id == "globalsettings" => {
                if !self.is_switch_deaf {
                    merge(&mut self.settings, &data["obj"]);
                }
                Reply::text(200, "")
            }
            ("StagedJSONDB", "getAll") => Reply::json(&self.staged.clone().into()),
            ("LibrarySettingsJSONDB", "getAll") => Reply::json(&self.libraries),
            ("StatisticsJSONDB", "getAll") => Reply::json(&self.statistics),
            ("FileJSONDB", "getById") => match self.files.iter().find(|file| file["_id"] == *id) {
                Some(file) => Reply::json(file),
                None => Reply::text(200, ""),
            },
            ("FileJSONDB", "update") => {
                let file = self.files.iter_mut().find(|file| file["_id"] == *id);
                merge(
                    file.expect("an update never makes a new file"),
                    &data["obj"],
                );
                Reply::text(200, "")
            }
            other => panic!("the lab did not record {other:?}"),
        }
    }
}

fn table(all: &[Value], query: &Value) -> Reply {
    assert_eq!(query["start"], 0);
    let size = usize::try_from(query["pageSize"].as_u64().unwrap()).unwrap();
    let page: Vec<&Value> = all.iter().take(size).collect();
    Reply::json(&json!({ "array": page, "totalCount": all.len() }))
}

pub struct FakePlex {
    pub app: FakeApp,
    state: Arc<Mutex<PlexState>>,
}

pub struct PlexState {
    pub transcodes: bool,
    /// Instead of the sessions.
    pub broken: Option<Reply>,
    pub killer: Option<Arc<Killer>>,
    /// A second library with this answer to a scan, before the recorded one.
    pub first_library: Option<Reply>,
}

impl FakePlex {
    pub fn new(version: &'static str) -> Self {
        let state = Arc::new(Mutex::new(PlexState {
            transcodes: false,
            broken: None,
            killer: None,
            first_library: None,
        }));
        let shared = Arc::clone(&state);
        let app = FakeApp::start(move |request| {
            let killer = shared.lock().unwrap().killer.clone();
            let answer = || shared.lock().unwrap().answer(version, request);
            match killer {
                Some(killer) => killer.around(answer),
                None => answer(),
            }
        });
        Self { app, state }
    }

    pub fn state(&self) -> MutexGuard<'_, PlexState> {
        self.state.lock().unwrap()
    }
}

impl PlexState {
    fn answer(&self, version: &str, request: &Seen) -> Reply {
        if request.header("x-plex-token") != Some(PLEX_TOKEN) {
            return Reply::text(401, "<html><title>Unauthorized</title></html>");
        }
        match (request.path(), &self.broken) {
            ("/status/sessions", Some(reply)) => reply.clone(),
            ("/status/sessions", None) if self.transcodes => {
                Reply::json(&fixture("plex", version, "sessions-transcode.json"))
            }
            ("/status/sessions", None) => {
                Reply::json(&fixture("plex", version, "sessions-empty.json"))
            }
            ("/library/sections", _) => {
                let mut sections = fixture("plex", version, "sections.json");
                let list = sections["MediaContainer"]["Directory"].as_array_mut();
                if self.first_library.is_some() {
                    list.unwrap()
                        .insert(0, json!({"key": "8", "title": "First"}));
                }
                Reply::json(&sections)
            }
            ("/library/sections/8/refresh", _) => self.first_library.clone().unwrap(),
            ("/library/sections/1/refresh", _) => Reply::text(200, ""),
            _ => Reply::text(404, ""),
        }
    }
}
