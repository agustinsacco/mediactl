//! The calls behind `encode`: nodes and their workers, the pause, the staging section, files, jobs and statistics.
//!
//! "Checked" in a comment means: seen on a real Tdarr 2.17 and 3.14, see `tests/fixtures/tdarr`.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::TdarrClient;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{Method, Request};

/// The status of a file that waits for a worker.
pub const QUEUED: &str = "Queued";
/// The plugins of a flow that write only into the cache while they run. In any other step the original can be away from
/// the library: also "Replace Original File" moves it aside, waits, and then moves the new file in. Checked.
const ENCODERS: [&str; 4] = [
    "ffmpegCommandExecute",
    "handbrakeCustomArguments",
    "runClassicTranscodePlugin",
    "basicVideoOrAudio",
];
/// One page. A longer list is read again as a whole, because the meaning of `start` is not documented.
const PAGE: usize = 1000;
/// Tdarr counts sizes in GiB, whatever the names of its fields say. Checked against `file_size`.
const GIB: f64 = 1_073_741_824.0;

#[derive(Debug, Clone, PartialEq)]
pub struct EncodeNode {
    pub id: String,
    pub name: String,
    /// `None` when Tdarr does not tell it, or not as a boolean.
    pub is_paused: Option<bool>,
    pub workers: Vec<Worker>,
    /// How many are not in `workers`, because they can't be read.
    pub unread_workers: usize,
}

impl EncodeNode {
    /// `None` for an entry that is no node: an old Tdarr makes one without a name for an update of a node that it does
    /// not know. Checked.
    fn from_entry(id: String, entry: &Value) -> Option<Self> {
        let name = entry["nodeName"].as_str().filter(|name| !name.is_empty())?;
        let (workers, unread_workers) = workers(&entry["workers"]);
        Some(Self {
            id,
            name: name.to_owned(),
            is_paused: entry["nodePaused"].as_bool(),
            workers,
            unread_workers,
        })
    }

    /// `2 workers that can't be read`, when there are any.
    pub fn unread(&self) -> Option<String> {
        match self.unread_workers {
            0 => None,
            1 => Some("1 worker that can't be read".to_owned()),
            count => Some(format!("{count} workers that can't be read")),
        }
    }
}

/// One odd worker must not hide the others, so it is left out and counted. A node without the field has none. Anything
/// else that is no list counts as one, because it does not say "none".
fn workers(entry: &Value) -> (Vec<Worker>, usize) {
    let Some(entries) = entry.as_object() else {
        return (Vec::new(), usize::from(!entry.is_null()));
    };
    let workers: Vec<Worker> = entries
        .iter()
        .filter_map(|(id, worker)| RawWorker::deserialize(worker).ok()?.into_worker(id.clone()))
        .collect();
    let unread = entries.len() - workers.len();
    (workers, unread)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Worker {
    pub id: String,
    pub kind: String,
    /// The file that it works on. In a later step that can be a file in the cache.
    pub file: Option<String>,
    /// The file in the library, when the worker tells it.
    pub original_file: Option<String>,
    pub job: Option<JobRef>,
    /// From 0 to 1.
    pub progress: Option<f64>,
    pub fps: Option<f64>,
    pub eta: Option<String>,
}

impl Worker {
    /// A free worker is in the list too, without a file and a job.
    pub const fn is_active(&self) -> bool {
        self.file.is_some() || self.job.is_some()
    }

    /// Tdarr's guess. `None` until it has one. It can be minutes too high near the end, and some seconds old. Checked.
    pub fn seconds_left(&self) -> Option<i64> {
        self.progress.filter(|progress| *progress > 0.0)?;
        let parts: Vec<u32> = self
            .eta
            .as_ref()?
            .split(':')
            .map(|part| part.parse().ok())
            .collect::<Option<_>>()?;
        let [hours, minutes, seconds] = parts[..] else {
            return None;
        };
        Some(i64::from(hours) * 3600 + i64::from(minutes) * 60 + i64::from(seconds))
    }
}

/// What Tdarr needs to find the report of a job.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRef {
    pub job_id: String,
    pub footprint_id: String,
    /// The name of the report.
    pub file_id: String,
    #[serde(rename = "type", default)]
    pub kind: String,
}

impl JobRef {
    /// Enough to find the report also in an old Tdarr, which has no list of jobs.
    pub fn id_with_footprint(&self) -> String {
        format!("{}/{}", self.footprint_id, self.job_id)
    }

    /// A report is named `footprint()version()type()job()start.txt`. Checked.
    fn from_report_name(name: &str) -> Option<(Self, Option<Timestamp>)> {
        let parts: Vec<&str> = name.split("()").collect();
        let [footprint, _version, kind, job, start] = parts.as_slice() else {
            return None;
        };
        let start = start.trim_end_matches(".txt").parse().ok();
        let reference = Self {
            job_id: (*job).to_owned(),
            footprint_id: (*footprint).to_owned(),
            file_id: name.to_owned(),
            kind: (*kind).to_owned(),
        };
        Some((
            reference,
            start.and_then(|ms| Timestamp::from_millisecond(ms).ok()),
        ))
    }
}

/// An item of the staging section. While a cancelled one is there, Tdarr never starts its file again.
#[derive(Debug, Clone, PartialEq)]
pub struct Staged {
    pub job_id: Option<String>,
    pub status: String,
    /// The ID of its file record.
    pub file: String,
    /// Whether its job is in a step that only encodes. `false` also when nobody knows the step.
    pub is_encoding: bool,
    /// The whole item: Tdarr wants it back to reset it.
    pub item: Value,
}

/// The worker writes the item itself at the end of each step, so it is newer than the list of nodes. Checked.
fn is_encoding(item: &Value) -> bool {
    item["status"] == "processing"
        && match item["workerGenus"].as_str() {
            // The server replaces the file after the worker is done, and then the status is another one. Checked.
            Some("classic") => true,
            Some("flow") => current_step(&item["flowPluginHandler"]).is_some_and(|plugin| {
                plugin["sourceRepo"] == "Community"
                    && ENCODERS.iter().any(|name| plugin["pluginName"] == *name)
            }),
            _ => false,
        }
}

/// The plugin after the one that ended last, found as Tdarr finds it. `None` when it is not clear.
fn current_step(flow: &Value) -> Option<&Value> {
    let plugins = flow["flowPluginStates"].as_array()?;
    let edges = flow["flowEdges"].as_array()?;
    let runs: Vec<(&Value, &Value, f64)> = plugins
        .iter()
        .flat_map(|plugin| {
            let runs = plugin["runs"].as_array().into_iter().flatten();
            runs.filter_map(move |run| Some((plugin, run, run["successTime"].as_f64()?)))
        })
        .collect();
    let newest = runs.iter().map(|(_, _, time)| *time).reduce(f64::max)?;
    // Short steps can end in the same millisecond.
    let last: Vec<_> = runs.iter().filter(|(_, _, time)| *time >= newest).collect();
    let has_ended = |id: &Value| last.iter().any(|(plugin, _, _)| plugin["id"] == *id);
    let mut next = last.iter().flat_map(|(plugin, run, _)| {
        let output = &run["outputNumber"];
        let handle = output
            .as_str()
            .map_or_else(|| output.to_string(), str::to_owned);
        edges
            .iter()
            .filter(move |edge| {
                edge["source"] == plugin["id"] && edge["sourceHandle"] == handle.as_str()
            })
            .map(|edge| &edge["target"])
            .filter(|target| !has_ended(target))
    });
    let target = next.next()?;
    if next.any(|other| other != target) {
        return None;
    }
    plugins.iter().find(|plugin| plugin["id"] == *target)
}

/// The words that Tdarr has for a file whose last transcode failed or was cancelled.
pub fn is_failed_status(status: &str) -> bool {
    let status = status.to_ascii_lowercase();
    status.contains("error") || status.contains("cancelled")
}

#[derive(Debug, Clone)]
pub struct Library {
    pub id: String,
    pub name: String,
    pub is_processed: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LibraryStats {
    pub files: u64,
    pub transcoded: u64,
    /// Files for each transcode status, such as `Queued`.
    pub by_status: BTreeMap<String, u64>,
    /// Negative when the new files are larger.
    pub saved_bytes: i64,
}

#[derive(Debug, Clone)]
pub struct JobRecord {
    pub file: String,
    pub status: String,
    pub started_at: Option<Timestamp>,
    pub ended_at: Option<Timestamp>,
    pub node: Option<String>,
    pub reference: JobRef,
}

#[derive(Debug, Clone)]
pub struct FileInError {
    pub file: String,
    pub status: String,
    pub footprint_id: Option<String>,
    pub at: Option<Timestamp>,
    /// Only a new Tdarr tells it.
    pub reason: Option<String>,
}

impl TdarrClient {
    pub fn global_pause(&self) -> Result<bool> {
        let settings = self
            .document("SettingsGlobalJSONDB", "globalsettings")?
            .unwrap_or_default();
        settings["pauseAllNodes"]
            .as_bool()
            .ok_or_else(|| self.unexpected("did not tell whether all nodes are paused"))
    }

    pub fn set_global_pause(&self, is_paused: bool) -> Result<()> {
        self.update(
            "SettingsGlobalJSONDB",
            "globalsettings",
            &json!({ "pauseAllNodes": is_paused }),
        )
    }

    /// The connected nodes, by name.
    pub fn encode_nodes(&self) -> Result<Vec<EncodeNode>> {
        let entries: BTreeMap<String, Value> = self.read("get-nodes").json()?;
        let mut nodes: Vec<EncodeNode> = entries
            .into_iter()
            .filter_map(|(id, entry)| EncodeNode::from_entry(id, &entry))
            .collect();
        nodes.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        Ok(nodes)
    }

    /// `id` must be one that `encode_nodes` gave, or an old Tdarr makes a node of it.
    pub fn set_node_paused(&self, id: &str, is_paused: bool) -> Result<()> {
        self.change(
            "update-node",
            &json!({ "nodeID": id, "nodeUpdates": { "nodePaused": is_paused } }),
        )
    }

    /// The worker ends some seconds later. An unknown worker is no error. Checked.
    pub fn cancel_worker(&self, node_id: &str, worker_id: &str) -> Result<()> {
        self.change(
            "cancel-worker-item",
            &json!({ "nodeID": node_id, "workerID": worker_id, "cause": "user" }),
        )
    }

    pub fn staged(&self) -> Result<Vec<Staged>> {
        let items: Vec<Value> = self.crud("getAll", "StagedJSONDB", None).json()?;
        items
            .into_iter()
            .map(|item| {
                let text = |value: &Value| value.as_str().map(str::to_owned);
                let file = text(&item["originalLibraryFile"]["_id"]).or_else(|| text(&item["_id"]));
                Ok(Staged {
                    job_id: text(&item["job"]["jobId"]),
                    status: text(&item["status"]).unwrap_or_default(),
                    file: file.ok_or_else(|| self.unexpected("has a staged item without an ID"))?,
                    is_encoding: is_encoding(&item),
                    item,
                })
            })
            .collect()
    }

    /// The same as the button "Requeue" in the staging section.
    pub fn reset_staged(&self, item: &Value) -> Result<()> {
        self.change(
            "transcode-user-verdict",
            &json!({ "obj": item, "verdict": "reset" }),
        )
    }

    /// The transcode status of a file. `None` when Tdarr does not know the file.
    pub fn file_status(&self, id: &str) -> Result<Option<String>> {
        let Some(file) = self.document("FileJSONDB", id)? else {
            return Ok(None);
        };
        match file["TranscodeDecisionMaker"].as_str() {
            Some(status) => Ok(Some(status.to_owned())),
            None => Err(self.unexpected("did not tell the status of a file")),
        }
    }

    /// Whether the file is at its place in the library. Tdarr scans it, and that changes no record. `false` also when
    /// Tdarr can't read it. `verify-folder-exists` is no help: a new Tdarr says `false` for each file. Checked.
    pub fn has_library_file(&self, id: &str) -> Result<bool> {
        let body = json!({ "data": {
            "file": { "_id": id, "file": id, "DB": "", "footprintId": "" },
            "scanTypes": { "exifToolScan": true, "mediaInfoScan": false, "closedCaptionScan": false },
        } });
        let answer: Value = self.read_with_body("scan-individual-file", &body).json()?;
        // A file that is no video fails only in the first of them. Checked.
        let reads = ["ffProbeRead", "exiftoolRead"].map(|name| &answer["scannerReads"][name]);
        if reads.iter().all(|read| !read.is_string()) {
            return Err(self.unexpected("did not tell whether it can read a file"));
        }
        Ok(reads.iter().any(|read| *read == "success"))
    }

    pub fn queue_file(&self, id: &str) -> Result<()> {
        self.update(
            "FileJSONDB",
            id,
            &json!({ "TranscodeDecisionMaker": QUEUED }),
        )
    }

    /// How many files Tdarr has transcoded since its statistics began.
    pub fn transcode_count(&self) -> Result<u64> {
        let statistics = self.statistics()?;
        statistics["totalTranscodeCount"]
            .as_f64()
            .map(count)
            .ok_or_else(|| self.unexpected("did not tell how many files it has transcoded"))
    }

    pub fn libraries(&self) -> Result<Vec<Library>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            #[serde(rename = "_id")]
            id: String,
            name: String,
            process_library: bool,
        }
        let raw: Vec<Raw> = self.crud("getAll", "LibrarySettingsJSONDB", None).json()?;
        let library = |raw: Raw| Library {
            id: raw.id,
            name: raw.name,
            is_processed: raw.process_library,
        };
        Ok(raw.into_iter().map(library).collect())
    }

    /// The statistics of each library, in the same order.
    pub fn library_stats(&self, libraries: &[Library]) -> Result<Vec<LibraryStats>> {
        let mut found = Vec::new();
        for library in libraries {
            match self.pies(&library.id) {
                Ok(stats) => found.push(stats),
                // An old Tdarr has no such call, but keeps the same numbers in its statistics. Checked.
                Err(error) if error.kind == ErrorKind::NotFound => {
                    return self.old_library_stats(libraries);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(found)
    }

    fn pies(&self, library: &str) -> Result<LibraryStats> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Answer {
            pie_stats: Pies,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Pies {
            total_files: f64,
            total_transcode_count: f64,
            size_diff: f64,
            status: Status,
        }
        #[derive(Deserialize)]
        struct Status {
            transcode: Vec<Slice>,
        }
        let body = json!({ "data": { "libraryId": library } });
        let answer: Answer = self.read_with_body("stats/get-pies", &body).json()?;
        let pies = answer.pie_stats;
        Ok(LibraryStats {
            files: count(pies.total_files),
            transcoded: count(pies.total_transcode_count),
            by_status: by_status(pies.status.transcode),
            saved_bytes: gib_to_bytes(pies.size_diff),
        })
    }

    fn old_library_stats(&self, libraries: &[Library]) -> Result<Vec<LibraryStats>> {
        let statistics = self.statistics()?;
        let pies = statistics["pies"].as_array().cloned().unwrap_or_default();
        libraries
            .iter()
            .map(|library| {
                // [name, library ID, files, transcodes, GiB saved, health checks, transcode status, ...]
                let pie = pies.iter().find(|pie| pie[1] == library.id.as_str());
                let Some(pie) = pie else {
                    // A new library has no numbers yet.
                    return Ok(LibraryStats::default());
                };
                let number = |index: usize| {
                    pie[index]
                        .as_f64()
                        .ok_or_else(|| self.unexpected("has statistics that mediactl can't read"))
                };
                Ok(LibraryStats {
                    files: count(number(2)?),
                    transcoded: count(number(3)?),
                    by_status: by_status(
                        serde_json::from_value(pie[6].clone()).unwrap_or_default(),
                    ),
                    saved_bytes: gib_to_bytes(number(4)?),
                })
            })
            .collect()
    }

    fn statistics(&self) -> Result<Value> {
        let all: Vec<Value> = self.crud("getAll", "StatisticsJSONDB", None).json()?;
        all.into_iter()
            .next()
            .ok_or_else(|| self.unexpected("has no statistics"))
    }

    /// Failed jobs, the newest first, until one that started before `since`. An old Tdarr keeps no list of jobs, and
    /// then the answer is empty. Checked.
    pub fn failed_jobs(&self, since: Timestamp) -> Result<Vec<JobRecord>> {
        // The filter looks for a part of the text, so it also finds failed health checks.
        let filters = json!([{ "id": "status", "value": "error" }]);
        let is_enough = |jobs: &[JobRecord]| {
            let oldest = jobs.last().and_then(|job| job.started_at);
            oldest.is_some_and(|time| time < since)
        };
        let mut jobs = self.jobs(&filters, is_enough)?;
        jobs.retain(|job| {
            job.status.to_ascii_lowercase().contains("error")
                && job.started_at.is_none_or(|time| time >= since)
        });
        Ok(jobs)
    }

    /// The newest failed jobs, and how many there are.
    pub fn latest_failed_jobs(&self, most: usize) -> Result<(Vec<JobRecord>, usize)> {
        let filters = json!([{ "id": "status", "value": "error" }]);
        let table = self.table::<RawJob>("client/jobs", &job_query(&filters, most))?;
        let jobs = table.array.into_iter().map(RawJob::into_record).collect();
        Ok((jobs, table.total_count))
    }

    pub fn job(&self, id: &str) -> Result<Option<JobRecord>> {
        let filters = json!([{ "id": "_id", "value": id }]);
        let jobs = self.jobs(&filters, |_| false)?;
        Ok(jobs.into_iter().find(|job| job.reference.job_id == id))
    }

    fn jobs(
        &self,
        filters: &Value,
        is_enough: impl Fn(&[JobRecord]) -> bool,
    ) -> Result<Vec<JobRecord>> {
        let read = |size: usize| {
            let table = self.table::<RawJob>("client/jobs", &job_query(filters, size))?;
            let jobs: Vec<JobRecord> = table.array.into_iter().map(RawJob::into_record).collect();
            Ok((jobs, table.total_count))
        };
        let (jobs, total) = read(PAGE)?;
        if jobs.len() >= total || is_enough(&jobs) {
            return Ok(jobs);
        }
        Ok(read(total)?.0)
    }

    /// The files whose last transcode failed or was cancelled, whenever that was.
    pub fn files_in_error(&self) -> Result<Vec<FileInError>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            #[serde(rename = "_id")]
            id: String,
            #[serde(rename = "TranscodeDecisionMaker")]
            status: String,
            footprint_id: Option<String>,
            last_transcode_date: Option<f64>,
            transcode_error_reason: Option<String>,
        }
        let query = |size: usize| json!({ "start": 0, "pageSize": size, "filters": [], "sorts": [], "opts": { "table": "table3" } });
        let mut table = self.table::<Raw>("client/status-tables", &query(PAGE))?;
        if table.array.len() < table.total_count {
            table = self.table("client/status-tables", &query(table.total_count))?;
        }
        let file = |raw: Raw| FileInError {
            file: raw.id,
            status: raw.status,
            footprint_id: raw.footprint_id,
            at: raw.last_transcode_date.and_then(time),
            reason: raw.transcode_error_reason.filter(|text| !text.is_empty()),
        };
        // The table of an old Tdarr can be behind its files. Checked.
        Ok(table
            .array
            .into_iter()
            .filter(|raw| is_failed_status(&raw.status))
            .map(file)
            .collect())
    }

    /// The jobs of a file for which a report exists, the newest first.
    pub fn reports_of(&self, footprint_id: &str) -> Result<Vec<(JobRef, Option<Timestamp>)>> {
        let body = json!({ "data": { "footprintId": footprint_id } });
        let names: Vec<String> = self
            .read_with_body("list-footprintId-reports", &body)
            .json()?;
        let mut reports: Vec<_> = names
            .iter()
            .filter_map(|name| JobRef::from_report_name(name))
            .collect();
        reports.sort_by_key(|report| std::cmp::Reverse(report.1));
        Ok(reports)
    }

    /// The report of a job. `None` when Tdarr has deleted it.
    pub fn report_text(&self, job: &JobRef) -> Result<Option<String>> {
        #[derive(Deserialize)]
        struct Report {
            text: String,
        }
        let body = json!({ "data": {
            "footprintId": job.footprint_id, "jobId": job.job_id, "jobFileId": job.file_id,
        } });
        // An empty text, with 200 or 400, is the answer for a report that is not there. Checked.
        let answer = self
            .read_with_body("read-job-file", &body)
            .accept_status(&[400])
            .send()?;
        let report: Report = answer.json()?;
        Ok(Some(report.text).filter(|text| !text.is_empty()))
    }

    fn table<T: DeserializeOwned>(&self, path: &str, query: &Value) -> Result<Table<T>> {
        self.read_with_body(path, &json!({ "data": query })).json()
    }

    fn crud(&self, mode: &str, collection: &str, id: Option<&str>) -> Request<'_> {
        let mut data = json!({ "collection": collection, "mode": mode });
        if let Some(id) = id {
            data["docID"] = id.into();
        }
        self.read_with_body("cruddb", &json!({ "data": data }))
    }

    /// `None` when there is no such document: Tdarr then answers with an empty body. Checked.
    fn document(&self, collection: &str, id: &str) -> Result<Option<Value>> {
        let answer = self.crud("getById", collection, Some(id)).send()?;
        if answer.body.trim_ascii().is_empty() {
            return Ok(None);
        }
        Ok(Some(answer.json::<Value>()?).filter(|document| !document.is_null()))
    }

    /// The command that shows what became of a change.
    pub fn state_command(&self) -> String {
        format!("mediactl encode status --service {}", self.http.name())
    }

    /// For the look at Tdarr after a change. The change was sent, so a failure must not read as if nothing happened.
    pub fn after_change<T>(&self, seen: Result<T>) -> Result<T> {
        seen.map_err(|error| {
            Error::new(
                ErrorKind::UnknownOutcome,
                format!(
                    "The change was sent, and then Tdarr could not be read: {}",
                    error.message
                ),
            )
            .with_hint(format!(
                "Look before you try again: {}",
                self.state_command()
            ))
        })
    }

    fn update(&self, collection: &str, id: &str, fields: &Value) -> Result<()> {
        self.change(
            "cruddb",
            &json!({ "collection": collection, "mode": "update", "docID": id, "obj": fields }),
        )
    }

    fn change(&self, path: &str, data: &Value) -> Result<()> {
        let answer = self
            .write(Method::POST, path)
            .json_body(&json!({ "data": data }))
            .state_command(self.state_command())
            .send()?;
        // Tdarr says "OK" or nothing. A login page with the status 200 must not count as done.
        if answer.text().trim_start().starts_with('<') {
            return Err(self
                .unexpected("answered a change with a web page")
                .with_hint("The url may point at a login page or a proxy."));
        }
        Ok(())
    }

    fn unexpected(&self, what: &str) -> Error {
        Error::new(
            ErrorKind::BadResponse,
            format!("{} {what}", self.http.name()),
        )
    }
}

fn job_query(filters: &Value, size: usize) -> Value {
    json!({
        "start": 0, "pageSize": size, "filters": filters, "sorts": [{ "id": "start", "desc": true }], "opts": {},
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawWorker {
    worker_type: Option<String>,
    file: Option<String>,
    original_library_file: Option<Value>,
    job: Option<Value>,
    percentage: Option<f64>,
    fps: Option<f64>,
    #[serde(rename = "ETA")]
    eta: Option<Value>,
}

impl RawWorker {
    /// `None` when it has a job that can't be read. Without its job it would look free.
    fn into_worker(self, id: String) -> Option<Worker> {
        // An idle worker can have an empty one.
        let is_job = |job: &Value| job.as_object().is_none_or(|fields| !fields.is_empty());
        let job = self.job.filter(is_job).map(serde_json::from_value);
        let original = self.original_library_file;
        Some(Worker {
            id,
            kind: self.worker_type.unwrap_or_default(),
            file: self.file.filter(|file| !file.is_empty()),
            original_file: original.and_then(|file| file["_id"].as_str().map(str::to_owned)),
            job: job.transpose().ok()?,
            progress: self
                .percentage
                .map(|percent| (percent / 100.0).clamp(0.0, 1.0)),
            fps: self.fps,
            eta: self.eta.and_then(|eta| eta.as_str().map(str::to_owned)),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Table<T> {
    array: Vec<T>,
    total_count: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawJob {
    file: String,
    status: String,
    start: Option<f64>,
    end: Option<f64>,
    #[serde(default)]
    node_names: Vec<String>,
    job: JobRef,
}

impl RawJob {
    fn into_record(self) -> JobRecord {
        JobRecord {
            file: self.file,
            status: self.status,
            started_at: self.start.and_then(time),
            ended_at: self.end.and_then(time),
            node: self.node_names.into_iter().next(),
            reference: self.job,
        }
    }
}

#[derive(Deserialize)]
struct Slice {
    name: String,
    value: f64,
}

fn by_status(slices: Vec<Slice>) -> BTreeMap<String, u64> {
    slices
        .into_iter()
        .map(|slice| (slice.name, count(slice.value)))
        .collect()
}

/// A new Tdarr writes a count as `1.0`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a count is small, and the cast stops at the limits"
)]
fn count(value: f64) -> u64 {
    value as u64
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "the cast stops at the limits"
)]
fn gib_to_bytes(value: f64) -> i64 {
    (value * GIB).round() as i64
}

/// Milliseconds since 1970. 0 is "never".
#[expect(
    clippy::cast_possible_truncation,
    reason = "the cast stops at the limits"
)]
fn time(milliseconds: f64) -> Option<Timestamp> {
    Timestamp::from_millisecond(milliseconds as i64)
        .ok()
        .filter(|_| milliseconds > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_name_gives_the_job_and_its_start() {
        let name = "qPwU3AeGK()2.17.01()transcode()0OYUzWD0njb()1798406746342.txt";
        let (job, start) = JobRef::from_report_name(name).unwrap();
        assert_eq!(
            (job.job_id.as_str(), job.footprint_id.as_str()),
            ("0OYUzWD0njb", "qPwU3AeGK")
        );
        assert_eq!(
            (job.file_id.as_str(), job.kind.as_str()),
            (name, "transcode")
        );
        assert_eq!(start.unwrap().as_millisecond(), 1_798_406_746_342);
        assert!(JobRef::from_report_name("notes.txt").is_none());
    }

    #[test]
    fn the_time_left_needs_progress_and_a_guess_of_tdarr() {
        for (progress, eta, expected) in [
            (Some(0.2), Some("0:03:21"), Some(201)),
            (Some(0.0004), Some("123:46:36"), Some(445_596)),
            // From the step before: a new step starts at zero and keeps the old guess.
            (Some(0.0), Some("0:03:07"), None),
            (Some(0.2), Some("Calc..."), None),
            (Some(0.2), Some("3:21"), None),
            (Some(0.2), Some("0:-3:21"), None),
            (Some(0.2), None, None),
            (None, Some("0:03:21"), None),
        ] {
            let worker = Worker {
                id: "w".into(),
                kind: "transcodecpu".into(),
                file: None,
                original_file: None,
                job: None,
                progress,
                fps: None,
                eta: eta.map(str::to_owned),
            };
            assert_eq!(worker.seconds_left(), expected, "{progress:?} {eta:?}");
        }
    }

    /// `ended` has the plugins that ended, with the time and the output of each.
    fn flow_item(ended: &[(&str, i64, Value)]) -> Value {
        let names = [
            "inputFile",
            "ffmpegCommandStart",
            "ffmpegCommandExecute",
            "customFunction",
            "replaceOriginalFile",
        ];
        let plugin = |name: &&str| {
            let runs: Vec<Value> = ended
                .iter()
                .filter(|(ended, _, _)| ended == name)
                .map(|(_, time, output)| json!({ "successTime": time, "outputNumber": output }))
                .collect();
            json!({ "id": format!("f::{name}"), "pluginName": name, "sourceRepo": "Community", "runs": runs })
        };
        let mut edges: Vec<Value> = names
            .windows(2)
            .map(|pair| json!({ "source": format!("f::{}", pair[0]), "sourceHandle": "1", "target": format!("f::{}", pair[1]) }))
            .collect();
        edges.push(json!({ "source": "f::customFunction", "sourceHandle": "err1", "target": "f::ffmpegCommandExecute" }));
        json!({
            "status": "processing",
            "workerGenus": "flow",
            "flowPluginHandler": {
                "flowPluginStates": names.iter().map(plugin).collect::<Vec<_>>(),
                "flowEdges": edges,
            },
        })
    }

    #[test]
    fn a_flow_encodes_only_while_its_current_plugin_is_an_encoder() {
        let one = || json!(1);
        let input = ("inputFile", 1, one());
        let start = ("ffmpegCommandStart", 2, one());
        let encode = ("ffmpegCommandExecute", 3, one());
        for (ended, expected) in [
            (vec![], false),
            (vec![input.clone()], false),
            (vec![input.clone(), start.clone()], true),
            // Both ended in the same millisecond.
            (vec![("inputFile", 2, one()), start.clone()], true),
            (vec![input.clone(), start.clone(), encode.clone()], false),
            (
                vec![
                    input.clone(),
                    start.clone(),
                    encode.clone(),
                    ("customFunction", 4, one()),
                ],
                false,
            ),
            // The way after an error leads back to the encoder.
            (
                vec![
                    input.clone(),
                    start.clone(),
                    encode.clone(),
                    ("customFunction", 4, json!("err1")),
                ],
                true,
            ),
            // An output without a way on.
            (vec![input, ("ffmpegCommandStart", 2, json!(2))], false),
        ] {
            assert_eq!(is_encoding(&flow_item(&ended)), expected, "{ended:?}");
        }
    }

    #[test]
    fn a_step_that_is_not_clear_is_no_encode() {
        let ended = [("ffmpegCommandStart", 2, json!(1))];
        let good = flow_item(&ended);
        assert!(is_encoding(&good));
        let breaks: [fn(&mut Value); 7] = [
            |item| item["status"] = "accepted".into(),
            |item| item["workerGenus"] = "new".into(),
            |item| item["workerGenus"] = Value::Null,
            |item| item["flowPluginHandler"] = Value::Null,
            |item| item["flowPluginHandler"]["flowEdges"] = json!([]),
            // Another plugin can have the same name.
            |item| item["flowPluginHandler"]["flowPluginStates"][2]["sourceRepo"] = "Local".into(),
            // Two ways on.
            |item| {
                let edge = json!({ "source": "f::ffmpegCommandStart", "sourceHandle": "1", "target": "f::customFunction" });
                let edges = item["flowPluginHandler"]["flowEdges"].as_array_mut();
                edges.unwrap().push(edge);
            },
        ];
        for (index, break_it) in breaks.iter().enumerate() {
            let mut item = good.clone();
            break_it(&mut item);
            assert!(!is_encoding(&item), "{index}");
        }
        assert!(is_encoding(
            &json!({ "status": "processing", "workerGenus": "classic" })
        ));
        for status in ["accepted", "transcodeCancelled", "transcodeSuccess"] {
            assert!(!is_encoding(
                &json!({ "status": status, "workerGenus": "classic" })
            ));
        }
    }

    #[test]
    fn sizes_are_gib_and_can_be_negative() {
        // From the recording: a file of 132497 bytes became one of 33000 bytes.
        assert_eq!(gib_to_bytes(9.266_380_220_651_628e-05), 99_497);
        assert_eq!(gib_to_bytes(-1.0), -1_073_741_824);
        assert_eq!(gib_to_bytes(f64::MIN), i64::MIN);
    }

    #[test]
    fn a_time_of_zero_is_never() {
        assert_eq!(time(0.0), None);
        assert_eq!(time(1000.0).unwrap().to_string(), "1970-01-01T00:00:01Z");
        assert_eq!(time(f64::MAX), None);
    }
}
