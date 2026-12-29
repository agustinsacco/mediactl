//! The guard against a small model of Plex and Tdarr. A pass can be stopped before each of its effects.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use proptest::prelude::*;
use serde_json::json;

use super::pass::{Report, World, pass};
use super::state::{Cancelled, GuardState, Time};
use super::step::{
    Action, Activity, CancelledView, CpuLimits, Job, Keep, NodeView, Rules, Skip, TdarrView, step,
};
use super::view::{node_view, our_node};
use crate::adapters::tdarr::encode::{EncodeNode, JobRef, Staged, Worker};
use crate::core::error::{Error, ErrorKind, Result};

const QUIET: i64 = 300;
const OURS: &str = "node-ours";
const OTHER: &str = "node-other";
const OUR_NAME: &str = "gpu";
const OTHER_NAME: &str = "cpu";
/// How long a cancelled worker lives on. The recording says 2 to 5 seconds.
const LATE: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    Guard,
    Person,
}

/// Where a job is. A cancel in `Moving` would leave the library without the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// With this ETA of Tdarr.
    Encoding(&'static str),
    Moving,
}

const LONG: Stage = Stage::Encoding("1:00:00");

#[derive(Debug, Clone)]
struct Running {
    job: Job,
    stage: Stage,
    cancelled_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Default)]
struct SimNode {
    paused_by: Option<Owner>,
    jobs: Vec<Running>,
}

#[derive(Debug, Clone)]
struct SimStaged {
    file: String,
    job: String,
    status: &'static str,
}

/// How Tdarr treats a cancelled job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Library {
    /// Checked on the real app: the staged item becomes `transcodeCancelled`, and the file stays `Queued`.
    Classic,
    /// The older observation: the late worker sets the file to `Transcode error`, whatever was done before.
    Flow,
}

#[derive(Debug, Clone)]
struct Sim {
    now: Timestamp,
    library: Library,
    transcodes: usize,
    /// What `cpu_command` says. `None` without one.
    cpu_percent: Option<f64>,
    is_plex_down: bool,
    is_tdarr_down: bool,
    is_globally_paused: bool,
    /// A person pauses the node while the guard asks Plex.
    is_paused_during_look: bool,
    /// Each job goes on to this stage while Tdarr scans a file for the guard.
    stage_after_scan: Option<Stage>,
    /// Files that are not at their place in the library.
    away: BTreeSet<String>,
    /// Tdarr can't tell whether a file is there.
    is_scan_broken: bool,
    /// The end of the last whole pass that saw something busy, or could not see. Quiet can only count from here.
    not_quiet_at: Option<Timestamp>,
    nodes: BTreeMap<&'static str, SimNode>,
    files: BTreeMap<String, String>,
    staged: Vec<SimStaged>,
    next_job: usize,
    encoded: u64,
    refreshes: usize,
    /// What is in `guard.json`.
    disk: GuardState,
    /// The effects that still happen. At 0 the pass is dead.
    effects_left: Option<usize>,
    effects: usize,
    sent: Vec<Action>,
    cancelled_files: BTreeSet<String>,
}

fn dead() -> Error {
    Error::internal("the pass was killed")
}

impl Sim {
    fn new(library: Library) -> Self {
        let mut sim = Self {
            now: "2026-06-15T12:00:00Z".parse().unwrap(),
            library,
            transcodes: 0,
            cpu_percent: None,
            is_plex_down: false,
            is_tdarr_down: false,
            is_globally_paused: false,
            is_paused_during_look: false,
            stage_after_scan: None,
            away: BTreeSet::new(),
            is_scan_broken: false,
            not_quiet_at: None,
            nodes: BTreeMap::from([(OURS, SimNode::default()), (OTHER, SimNode::default())]),
            files: (0..8)
                .map(|number| (format!("/m/{number}.mkv"), "Queued".to_owned()))
                .collect(),
            staged: Vec::new(),
            next_job: 0,
            encoded: 0,
            refreshes: 0,
            disk: GuardState::default(),
            effects_left: None,
            effects: 0,
            sent: Vec::new(),
            cancelled_files: BTreeSet::new(),
        };
        sim.start_jobs();
        sim
    }

    /// Each running node works on two files. A file with a staged item never starts, as on the real app.
    fn start_jobs(&mut self) {
        if self.is_globally_paused {
            return;
        }
        for (name, node) in &mut self.nodes {
            while node.paused_by.is_none() && node.jobs.len() < 2 {
                let is_free = |file: &String| {
                    let staged = self.staged.iter().any(|item| item.file == *file);
                    !staged && !node.jobs.iter().any(|running| running.job.file == *file)
                };
                let queued = self
                    .files
                    .iter()
                    .find(|(file, status)| *status == "Queued" && is_free(file));
                let Some((file, _)) = queued else { break };
                self.next_job += 1;
                let job = Job {
                    id: format!("job-{}", self.next_job),
                    worker: format!("{name}-worker-{}", self.next_job),
                    file: file.clone(),
                    keep: None,
                };
                self.staged.push(SimStaged {
                    file: job.file.clone(),
                    job: job.id.clone(),
                    status: "processing",
                });
                node.jobs.push(Running {
                    job,
                    stage: LONG,
                    cancelled_at: None,
                });
            }
        }
    }

    /// Time passes: cancelled workers report, and free workers take the next file.
    fn wait(&mut self, seconds: i64) {
        self.now += SignedDuration::from_secs(seconds);
        for node in self.nodes.values_mut() {
            node.jobs.retain(|running| {
                let is_late = running
                    .cancelled_at
                    .is_some_and(|time| self.now.duration_since(time).as_secs() >= LATE);
                if is_late {
                    let is_own = |item: &SimStaged| item.job == running.job.id;
                    if self.library == Library::Flow {
                        self.staged.retain(|item| !is_own(item));
                        self.files
                            .insert(running.job.file.clone(), "Transcode error".into());
                    }
                    for item in self.staged.iter_mut().filter(|item| is_own(item)) {
                        item.status = "transcodeCancelled";
                    }
                }
                !is_late
            });
        }
        self.start_jobs();
    }

    fn jump_back(&mut self, seconds: i64) {
        let back = SignedDuration::from_secs(seconds);
        self.now -= back;
        self.not_quiet_at = self.not_quiet_at.min(Some(self.now));
        // The app has a clock of its own, and time goes on for a worker.
        for running in self.nodes.values_mut().flat_map(|node| &mut node.jobs) {
            running.cancelled_at = running.cancelled_at.map(|time| time - back);
        }
    }

    fn finish_a_job(&mut self, node: &'static str) {
        let jobs = &mut self.nodes.get_mut(node).unwrap().jobs;
        let Some(index) = jobs
            .iter()
            .position(|running| running.cancelled_at.is_none())
        else {
            return;
        };
        let running = jobs.remove(index);
        self.staged.retain(|item| item.job != running.job.id);
        self.files
            .insert(running.job.file, "Transcode success".into());
        self.encoded += 1;
        self.start_jobs();
    }

    /// As the adapter gives them: all nodes.
    fn encode_nodes(&self) -> Vec<EncodeNode> {
        let worker = |running: &Running| Worker {
            id: running.job.worker.clone(),
            kind: "transcodecpu".into(),
            file: Some(running.job.file.clone()),
            original_file: None,
            job: Some(JobRef {
                job_id: running.job.id.clone(),
                footprint_id: String::new(),
                file_id: String::new(),
                kind: "transcode".into(),
            }),
            progress: Some(0.1),
            fps: None,
            eta: match running.stage {
                Stage::Encoding(eta) => Some(eta.to_owned()),
                Stage::Moving => Some("1:00:00".to_owned()),
            },
        };
        let nodes = self.nodes.iter();
        nodes
            .map(|(id, node)| EncodeNode {
                id: (*id).to_owned(),
                name: if *id == OURS { OUR_NAME } else { OTHER_NAME }.to_owned(),
                is_paused: Some(node.paused_by.is_some()),
                workers: node.jobs.iter().map(worker).collect(),
                unread_workers: 0,
            })
            .collect()
    }

    fn staged_items(&self) -> Vec<Staged> {
        let jobs = self.nodes.values().flat_map(|node| &node.jobs);
        let moving: BTreeSet<&str> = jobs
            .filter(|running| running.stage == Stage::Moving)
            .map(|running| running.job.id.as_str())
            .collect();
        let item = |item: &SimStaged| Staged {
            job_id: Some(item.job.clone()),
            status: item.status.to_owned(),
            file: item.file.clone(),
            is_encoding: item.status == "processing" && !moving.contains(item.job.as_str()),
            item: json!({ "job": item.job }),
        };
        self.staged.iter().map(item).collect()
    }

    fn set_stage(&mut self, stage: Stage) {
        for running in &mut self.nodes.get_mut(OURS).unwrap().jobs {
            running.stage = stage;
        }
    }

    fn ours(&self) -> &SimNode {
        &self.nodes[OURS]
    }

    fn person_pauses(&mut self) {
        // The limit that the design states: while a hold is on the disk, the guard can't tell this pause from its own.
        // `check_a_whole_pass` proves that a hold does not outlive a pass that saw the node running.
        let is_ambiguous = self.disk.hold.is_some();
        let node = self.nodes.get_mut(OURS).unwrap();
        if node.paused_by.is_none() && !is_ambiguous {
            node.paused_by = Some(Owner::Person);
        }
    }

    fn person_resumes(&mut self) {
        self.nodes.get_mut(OURS).unwrap().paused_by = None;
        self.start_jobs();
    }

    fn pass(&mut self) -> (Report, Result<()>) {
        self.pass_with(&rules())
    }

    fn pass_with(&mut self, rules: &Rules) -> (Report, Result<()>) {
        let mut state = self.disk.clone();
        self.effects = 0;
        let (report, result) = pass(self, rules, Some(3600), &mut state);
        if self.effects_left.is_none() {
            self.check_a_whole_pass(&report);
        }
        (report, result)
    }

    /// For a pass that was not killed.
    fn check_a_whole_pass(&mut self, report: &Report) {
        if report.is_busy != Some(false) {
            self.not_quiet_at = Some(self.now);
        }
        let is_running = self.ours().paused_by.is_none();
        if is_running && !self.is_tdarr_down && !self.is_globally_paused {
            assert_eq!(self.disk.hold, None, "the hold of a node that runs");
        }
    }

    /// The process dies when it wants to make this effect, counted from 0.
    fn pass_killed_at(&mut self, effect: usize) {
        self.effects_left = Some(effect);
        let _ = self.pass();
        self.effects_left = None;
    }

    fn is_dead(&self) -> bool {
        self.effects_left == Some(0)
    }

    fn effect(&mut self) -> Result<()> {
        match &mut self.effects_left {
            Some(0) => return Err(dead()),
            Some(left) => *left -= 1,
            None => {}
        }
        self.effects += 1;
        Ok(())
    }

    /// Every cancelled file can run again: it runs, or waits without an old item that blocks it, or is done.
    fn check_cancelled_files_run_again(&self) {
        for file in &self.cancelled_files {
            let status = self.files[file].as_str();
            let staged = self.staged.iter().find(|item| item.file == *file);
            let is_fine = match staged {
                Some(item) => item.status == "processing",
                None => status != "Transcode error",
            };
            assert!(is_fine, "{file} is lost: {status}, {staged:?}");
        }
    }

    /// Everything works again and nobody watches. After the quiet time nothing of the guard may be left.
    fn check_it_recovers(&mut self) {
        self.transcodes = 0;
        self.is_plex_down = false;
        self.is_tdarr_down = false;
        self.is_globally_paused = false;
        // Longer than an hour: a cancel that never arrived is remembered that long while its job just goes on.
        for _ in 0..70 {
            self.wait(60);
            let (_, result) = self.pass();
            result.unwrap();
        }
        assert_ne!(self.ours().paused_by, Some(Owner::Guard), "held for ever");
        assert_eq!(self.disk.hold, None);
        assert_eq!(self.disk.requeue, []);
        self.check_cancelled_files_run_again();
    }
}

impl World for Sim {
    fn now(&self) -> Timestamp {
        self.now
    }

    fn activity(&mut self) -> Result<Activity> {
        if self.is_plex_down || self.is_dead() {
            return Err(Error::new(ErrorKind::Unreachable, "Plex is down"));
        }
        if self.is_paused_during_look {
            self.person_pauses();
        }
        Ok(Activity {
            transcodes: self.transcodes,
            cpu_percent: self.cpu_percent.filter(|_| self.transcodes == 0),
        })
    }

    fn tdarr(&mut self, state: &GuardState) -> Result<TdarrView> {
        if self.is_tdarr_down || self.is_dead() {
            return Err(Error::new(ErrorKind::Unreachable, "Tdarr is down"));
        }
        let node = our_node(self.encode_nodes(), OUR_NAME)?;
        let view = |job: &str, file: &str| CancelledView {
            is_in_library: (!self.is_scan_broken).then(|| !self.away.contains(file)),
            file_status: self.files.get(file).cloned(),
            staged: self
                .staged
                .iter()
                .find(|item| item.job == job)
                .map(|item| (item.status.to_owned(), json!({ "job": item.job }))),
        };
        Ok(TdarrView {
            is_globally_paused: self.is_globally_paused,
            node: node
                .map(|node| node_view(node, &self.staged_items()))
                .transpose()?,
            cancelled: state
                .requeue
                .iter()
                .map(|known| (known.job.clone(), view(&known.job, &known.file)))
                .collect(),
        })
    }

    fn has_library_file(&mut self, file: &str) -> Result<bool> {
        if self.is_tdarr_down || self.is_dead() || self.is_scan_broken {
            return Err(Error::new(ErrorKind::BadResponse, "Tdarr can't scan"));
        }
        if let Some(stage) = self.stage_after_scan {
            self.set_stage(stage);
        }
        Ok(!self.away.contains(file))
    }

    fn save(&mut self, state: &GuardState) -> Result<()> {
        self.effect()?;
        self.disk = state.clone();
        Ok(())
    }

    fn send(&mut self, action: &Action) -> Result<()> {
        if self.is_tdarr_down {
            return Err(Error::new(ErrorKind::Unreachable, "Tdarr is down"));
        }
        self.effect()?;
        self.sent.push(action.clone());
        match action {
            Action::Pause { node_id } => {
                assert_eq!(node_id, OURS, "another node was touched");
                let node = self.nodes.get_mut(OURS).unwrap();
                assert_eq!(node.paused_by, None, "it was paused already");
                assert_eq!(self.disk.hold.as_ref().unwrap().node, OUR_NAME, "no intent");
                node.paused_by = Some(Owner::Guard);
            }
            Action::Resume { node_id } => {
                assert_eq!(node_id, OURS, "another node was touched");
                let node = self.nodes.get_mut(OURS).unwrap();
                assert_ne!(
                    node.paused_by,
                    Some(Owner::Person),
                    "undid the pause of a person"
                );
                let quiet = self
                    .not_quiet_at
                    .map(|time| self.now.duration_since(time).as_secs());
                assert!(
                    quiet.is_none_or(|seconds| seconds >= QUIET),
                    "resumed after {quiet:?} quiet seconds"
                );
                node.paused_by = None;
                self.start_jobs();
            }
            Action::Cancel { node_id, job } => {
                assert_eq!(node_id, OURS, "a job on another node was cancelled");
                let is_known = self.disk.requeue.iter().any(|known| known.job == job.id);
                assert!(is_known, "no intent");
                let is_foreign = |running: &Running| running.job.id == job.id;
                assert!(
                    !self.nodes[OTHER].jobs.iter().any(is_foreign),
                    "the job of another node was cancelled"
                );
                let now = self.now;
                for running in &mut self.nodes.get_mut(OURS).unwrap().jobs {
                    if running.job.id == job.id {
                        assert!(
                            matches!(running.stage, Stage::Encoding("1:00:00")),
                            "cancelled in {:?}",
                            running.stage
                        );
                        assert!(!self.away.contains(&job.file), "it was not in the library");
                        running.cancelled_at.get_or_insert(now);
                        self.cancelled_files.insert(job.file.clone());
                    }
                }
            }
            Action::ResetStaged { item, .. } => {
                self.staged
                    .retain(|staged| item["job"] != staged.job.as_str());
            }
            Action::QueueFile { file, .. } => {
                self.files.insert(file.clone(), "Queued".into());
            }
        }
        Ok(())
    }

    fn transcode_count(&mut self) -> Result<u64> {
        Ok(self.encoded)
    }

    fn refresh_plex(&mut self) -> Result<Vec<Result<()>>> {
        self.effect()?;
        self.refreshes += 1;
        Ok(vec![Ok(())])
    }
}

fn rules() -> Rules {
    Rules {
        service: "tdarr".into(),
        known_services: vec!["tdarr".into()],
        node: OUR_NAME.into(),
        quiet_seconds: QUIET,
        cancel_running: true,
        cpu: None,
    }
}

fn names(report: &Report) -> Vec<&'static str> {
    report.done.iter().map(|done| done.name).collect()
}

#[test]
fn busy_pauses_cancels_and_queues_again_and_quiet_resumes() {
    for library in [Library::Classic, Library::Flow] {
        let mut sim = Sim::new(library);
        let (report, _) = sim.pass();
        assert_eq!((names(&report).len(), report.is_busy), (0, Some(false)));

        sim.transcodes = 1;
        let (report, _) = sim.pass();
        assert_eq!(
            names(&report),
            ["pause", "cancel", "cancel", "requeue", "requeue"]
        );
        let others: Vec<_> = sim.nodes[OTHER]
            .jobs
            .iter()
            .map(|job| job.cancelled_at)
            .collect();
        assert_eq!(others, [None, None]);

        sim.transcodes = 0;
        for minute in 1..=5 {
            assert_eq!(sim.ours().paused_by, Some(Owner::Guard), "minute {minute}");
            sim.wait(60);
            sim.pass().1.unwrap();
        }
        assert_eq!(sim.ours().paused_by, None, "after {QUIET} quiet seconds");
        sim.check_it_recovers();
    }
}

#[test]
fn without_cancel_running_a_job_goes_on() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    let rules = Rules {
        cancel_running: false,
        ..rules()
    };
    for _ in 0..3 {
        sim.pass_with(&rules).1.unwrap();
        sim.wait(60);
    }
    assert_eq!(sim.sent.len(), 1, "{:?}", sim.sent);
    assert_eq!(sim.ours().jobs.len(), 2);
}

#[test]
fn only_an_encode_with_time_left_is_cancelled_and_the_others_get_another_look() {
    for (stage, keep) in [
        (Stage::Moving, Keep::NotEncoding),
        (Stage::Encoding("Calc..."), Keep::TimeLeftUnknown),
        (Stage::Encoding("0:04:59"), Keep::EndsSoon),
    ] {
        for library in [Library::Classic, Library::Flow] {
            let mut sim = Sim::new(library);
            sim.transcodes = 1;
            sim.set_stage(stage);
            for expected in [&["pause"][..], &[], &[]] {
                let (report, result) = sim.pass();
                result.unwrap();
                assert_eq!(names(&report), expected, "{stage:?}");
                let kept: Vec<_> = report.kept.iter().map(|(_, keep)| *keep).collect();
                assert_eq!(kept, [keep; 2]);
                assert_eq!(sim.disk.requeue, [], "nothing was cancelled");
                sim.wait(60);
            }
            sim.set_stage(LONG);
            let (report, _) = sim.pass();
            assert_eq!(names(&report)[..2], ["cancel", "cancel"]);
            assert_eq!(report.kept, []);
            sim.check_it_recovers();
        }
    }
}

#[test]
fn a_job_that_moves_on_between_the_look_and_the_cancel_goes_on() {
    for stage in [Stage::Moving, Stage::Encoding("0:01:00")] {
        let mut sim = Sim::new(Library::Flow);
        sim.transcodes = 1;
        sim.stage_after_scan = Some(stage);
        let (report, result) = sim.pass();
        result.unwrap();
        assert_eq!((names(&report), report.kept.len()), (vec!["pause"], 2));
        assert_eq!(sim.disk.requeue, []);
        sim.check_it_recovers();
    }
}

#[test]
fn a_job_whose_file_is_away_or_cannot_be_checked_is_not_cancelled() {
    let mut sim = Sim::new(Library::Flow);
    sim.transcodes = 1;
    let files: Vec<String> = sim.files.keys().cloned().collect();
    sim.away.extend(files);
    let (report, result) = sim.pass();
    result.unwrap();
    assert_eq!(names(&report), ["pause"]);
    assert_eq!(report.kept.len(), 2, "{:?}", report.kept);
    let is_away = |(_, keep): &(String, Keep)| *keep == Keep::FileNotInLibrary;
    assert!(report.kept.iter().all(is_away));

    sim.away.clear();
    sim.is_scan_broken = true;
    let (report, result) = sim.pass();
    assert_eq!(result.unwrap_err().kind, ErrorKind::BadResponse);
    assert_eq!((names(&report).len(), &sim.disk.requeue[..]), (0, &[][..]));
    // It does not keep the node from being resumed.
    sim.transcodes = 0;
    sim.wait(QUIET);
    sim.pass().1.unwrap();
    assert_eq!(sim.ours().paused_by, None);
}

#[test]
fn a_file_that_is_gone_after_the_cancel_is_reported_until_it_is_back() {
    for library in [Library::Classic, Library::Flow] {
        let mut sim = Sim::new(library);
        sim.transcodes = 1;
        // Killed after both cancels were sent.
        sim.pass_killed_at(9);
        let files: Vec<String> = sim.cancelled_files.iter().cloned().collect();
        assert_eq!(files.len(), 2);
        sim.away.insert(files[0].clone());
        let missing = |sim: &Sim| -> Vec<String> {
            let missing = sim.disk.requeue.iter().filter(|file| file.is_missing);
            missing.map(|file| file.file.clone()).collect()
        };
        sim.pass().1.unwrap();
        assert_eq!(missing(&sim), Vec::<String>::new(), "it can be a moment");
        sim.transcodes = 0;
        for _ in 0..50 {
            sim.wait(3600);
            sim.pass().1.unwrap();
            assert_eq!(missing(&sim), [files[0].as_str()]);
        }
        assert_eq!(sim.disk.requeue.len(), 1, "the other file is done");
        assert_eq!(sim.disk.hold, None, "the node runs again");
        // Tdarr can't tell it any more: the last answer counts.
        sim.is_scan_broken = true;
        sim.pass().1.unwrap();
        assert_eq!(missing(&sim), [files[0].as_str()]);
        sim.is_scan_broken = false;
        sim.away.clear();
        sim.check_it_recovers();
    }
}

/// Every effect of every kind of pass is a place to die. The list comes from a run that is not killed.
#[test]
fn a_pass_killed_at_any_step_is_repaired_by_the_next() {
    type Prepare = fn(&mut Sim);
    let prepare: [(&str, Prepare, &[&str]); 4] = [
        (
            "pause and cancel",
            |sim| sim.transcodes = 1,
            &["pause", "cancel", "cancel", "requeue", "requeue"],
        ),
        (
            "late reports",
            |sim| {
                sim.transcodes = 1;
                // Killed after both cancels were sent: nothing is queued again yet.
                sim.pass_killed_at(9);
                sim.wait(60);
            },
            &["requeue", "requeue"],
        ),
        (
            "resume",
            |sim| {
                sim.transcodes = 1;
                sim.pass().1.unwrap();
                sim.wait(60);
                sim.pass().1.unwrap();
                sim.transcodes = 0;
                sim.wait(QUIET);
            },
            &["resume"],
        ),
        (
            "refresh",
            |sim| {
                sim.pass().1.unwrap();
                sim.wait(3600);
                sim.finish_a_job(OTHER);
            },
            &["refresh_plex"],
        ),
    ];
    let mut kills = 0;
    for library in [Library::Classic, Library::Flow] {
        for (name, prepare, expected) in &prepare {
            let mut start = Sim::new(library);
            prepare(&mut start);
            let mut whole = start.clone();
            let (report, result) = whole.pass();
            result.unwrap();
            assert_eq!(names(&report), *expected, "{name} {library:?}");
            assert!(whole.effects >= 2, "{name}");
            for effect in 0..whole.effects {
                // The next pass comes at once, or after a minute. Plex goes on, or has stopped.
                for (seconds, transcodes) in [(0, 0), (60, 0), (0, 1), (60, 1)] {
                    let mut sim = start.clone();
                    sim.pass_killed_at(effect);
                    kills += 1;
                    sim.wait(seconds);
                    sim.transcodes = transcodes;
                    let (_, result) = sim.pass();
                    result.unwrap_or_else(|error| panic!("{name} {effect}: {error}"));
                    if transcodes > 0 {
                        let hold = sim.disk.hold.as_ref().unwrap();
                        assert_eq!(hold.phase, super::Phase::Held, "{name} {effect}");
                        assert_eq!(sim.ours().paused_by, Some(Owner::Guard), "{name} {effect}");
                        let jobs = &sim.ours().jobs;
                        assert!(
                            jobs.iter().all(|job| job.cancelled_at.is_some()),
                            "{name} {effect}"
                        );
                    }
                    sim.check_it_recovers();
                    if *name == "refresh" {
                        assert!(sim.refreshes >= 1, "{effect}: the refresh is lost");
                    }
                }
            }
        }
    }
    assert!(kills > 150, "{kills} is too few to be every step");
}

#[test]
fn what_cannot_be_read_changes_nothing_and_quiet_does_not_advance() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass().1.unwrap();
    sim.wait(60);
    sim.pass().1.unwrap();
    sim.transcodes = 0;
    let before = (sim.disk.hold.clone(), sim.sent.len());
    for break_it in [
        (|sim: &mut Sim| sim.is_plex_down = true) as fn(&mut Sim),
        |sim| {
            sim.is_plex_down = false;
            sim.is_tdarr_down = true;
        },
    ] {
        break_it(&mut sim);
        sim.wait(QUIET);
        let (report, result) = sim.pass();
        assert_eq!(result.unwrap_err().kind, ErrorKind::Unreachable);
        assert_eq!((report.is_busy, report.done.len()), (None, 0));
        assert_eq!((sim.disk.hold.clone(), sim.sent.len()), before);
    }
    // Plex may have transcoded all the time, so quiet counts from the last pass that could not see.
    sim.is_tdarr_down = false;
    for (seconds, owner) in [
        (0, Some(Owner::Guard)),
        (QUIET - 1, Some(Owner::Guard)),
        (1, None),
    ] {
        sim.wait(seconds);
        sim.pass().1.unwrap();
        assert_eq!(sim.ours().paused_by, owner, "{seconds}");
    }
}

#[test]
fn a_hold_that_a_person_ended_is_forgotten_also_when_plex_cannot_be_read() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass().1.unwrap();
    sim.transcodes = 0;
    sim.is_plex_down = true;
    sim.person_resumes();
    let before = sim.sent.len();
    sim.pass().1.unwrap_err();
    assert_eq!((&sim.disk.hold, sim.sent.len()), (&None, before));
    sim.person_pauses();
    assert_eq!(sim.ours().paused_by, Some(Owner::Person));
    sim.is_plex_down = false;
    for _ in 0..3 {
        sim.wait(QUIET);
        sim.pass().1.unwrap();
    }
    assert_eq!(sim.ours().paused_by, Some(Owner::Person));
}

#[test]
fn a_person_can_pause_while_the_guard_asks_plex() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.is_paused_during_look = true;
    let (report, result) = sim.pass();
    result.unwrap();
    assert_eq!(report.skipped, Some(Skip::PausedBySomeoneElse));
    assert_eq!((&sim.disk.hold, sim.sent.len()), (&None, 0));
}

#[test]
fn a_person_or_the_global_switch_wins() {
    let mut sim = Sim::new(Library::Classic);
    sim.person_pauses();
    for transcodes in [1, 0] {
        sim.transcodes = transcodes;
        sim.wait(QUIET);
        let (report, result) = sim.pass();
        result.unwrap();
        assert_eq!(report.skipped, Some(Skip::PausedBySomeoneElse));
    }
    sim.person_resumes();
    sim.is_globally_paused = true;
    sim.transcodes = 1;
    let (report, _) = sim.pass();
    assert_eq!(report.skipped, Some(Skip::GlobalPause));
    assert_eq!(sim.sent, []);
}

#[test]
fn a_node_that_someone_resumed_is_paused_again_only_while_busy() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass().1.unwrap();
    sim.person_resumes();
    sim.transcodes = 0;
    sim.pass().1.unwrap();
    assert_eq!(sim.disk.hold, None, "the hold is forgotten");
    sim.person_pauses();
    sim.wait(QUIET);
    sim.pass().1.unwrap();
    assert_eq!(sim.ours().paused_by, Some(Owner::Person));
}

#[test]
fn a_clock_that_goes_backwards_counts_as_no_quiet_time() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass().1.unwrap();
    sim.transcodes = 0;
    sim.wait(QUIET - 10);
    sim.jump_back(400 * 86_400);
    sim.pass().1.unwrap();
    assert_eq!(sim.ours().paused_by, Some(Owner::Guard));
    sim.wait(QUIET - 1);
    sim.pass().1.unwrap();
    assert_eq!(sim.ours().paused_by, Some(Owner::Guard));
    sim.wait(1);
    sim.pass().1.unwrap();
    assert_eq!(
        sim.ours().paused_by,
        None,
        "and it does not wait for a year"
    );
}

#[test]
fn a_file_that_is_never_confirmed_is_given_up_after_an_hour_with_a_warning() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass_killed_at(9);
    sim.wait(60);
    for item in sim
        .staged
        .iter_mut()
        .filter(|item| item.status == "transcodeCancelled")
    {
        item.status = "a new status";
    }
    let files = sim.disk.requeue.len();
    assert_eq!(files, 2);
    sim.wait(3500);
    sim.pass().1.unwrap();
    assert_eq!(sim.disk.requeue.len(), files);
    sim.wait(100);
    sim.pass().1.unwrap();
    assert_eq!(sim.disk.requeue, []);
    let warnings = sim
        .disk
        .log
        .iter()
        .filter(|entry| entry.text.contains("did not confirm"));
    assert_eq!(warnings.count(), files);
}

/// From a real case: the record came back empty, although the file was there and in error.
#[test]
fn a_file_that_tdarr_does_not_know_is_watched_for_an_hour() {
    for comes_back in [true, false] {
        let mut sim = Sim::new(Library::Flow);
        sim.transcodes = 1;
        sim.pass_killed_at(9);
        let files: Vec<String> = sim.cancelled_files.iter().cloned().collect();
        sim.wait(60);
        for file in &files {
            sim.files.remove(file);
        }
        sim.pass().1.unwrap();
        sim.wait(3400);
        sim.pass().1.unwrap();
        assert_eq!(sim.disk.requeue.len(), files.len());
        if comes_back {
            for file in &files {
                sim.files.insert(file.clone(), "Transcode error".into());
            }
        }
        sim.wait(200);
        sim.pass().1.unwrap();
        assert_eq!(sim.disk.requeue, []);
        for file in &files {
            let is_warned = sim.disk.log.iter().any(|entry| {
                entry.text.starts_with(file.as_str()) && entry.text.contains("did not confirm")
            });
            assert!(is_warned, "{file}");
            let expected = comes_back.then_some("Queued");
            assert_eq!(sim.files.get(file).map(String::as_str), expected);
        }
    }
}

#[test]
fn a_file_is_queued_again_also_when_tdarr_was_down_for_longer_than_an_hour() {
    for library in [Library::Classic, Library::Flow] {
        let mut sim = Sim::new(library);
        sim.transcodes = 1;
        sim.pass_killed_at(9);
        assert_eq!(sim.cancelled_files.len(), 2);
        sim.is_tdarr_down = true;
        for _ in 0..3 {
            sim.wait(3600);
            sim.pass().1.unwrap_err();
        }
        sim.check_it_recovers();
    }
}

#[test]
fn a_file_that_looks_queued_right_after_the_cancel_is_still_watched() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass().1.unwrap();
    let files: Vec<String> = sim.cancelled_files.iter().cloned().collect();
    // The workers are gone at once, and their report comes after the next look.
    sim.nodes.get_mut(OURS).unwrap().jobs.clear();
    sim.now += SignedDuration::from_secs(5);
    sim.pass().1.unwrap();
    assert_eq!(sim.disk.requeue.len(), files.len());
    for file in &files {
        sim.files.insert(file.clone(), "Transcode error".into());
    }
    sim.pass().1.unwrap();
    for file in &files {
        assert_eq!(sim.files[file], "Queued");
    }
}

#[test]
fn a_finished_encode_that_waits_for_its_verdict_is_never_reset() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass_killed_at(9);
    sim.wait(60);
    for item in &mut sim.staged {
        item.status = "transcodeSuccess";
    }
    let before = sim.sent.len();
    sim.pass().1.unwrap();
    assert_eq!(sim.sent.len(), before);
}

#[test]
fn a_hold_on_another_node_stops_the_guard_with_a_clear_error() {
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass().1.unwrap();
    let (sent, state) = (sim.sent.len(), sim.disk.clone());
    let moved = Rules {
        node: OTHER_NAME.into(),
        ..rules()
    };
    let error = sim.pass_with(&moved).1.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conflict);
    assert_eq!((sim.sent.len(), sim.disk), (sent, state));
}

#[test]
fn load_on_the_cpu_pauses_and_only_plex_cancels() {
    let rules = Rules {
        cpu: Some(CpuLimits {
            max: 50.0,
            resume: 30.0,
        }),
        ..rules()
    };
    let mut sim = Sim::new(Library::Classic);
    sim.cpu_percent = Some(90.0);
    for expected in [&["pause"][..], &[], &[]] {
        let (report, result) = sim.pass_with(&rules);
        result.unwrap();
        assert_eq!(names(&report), expected);
        sim.wait(60);
    }
    // Held for the CPU, then Plex starts.
    sim.transcodes = 1;
    let (report, _) = sim.pass_with(&rules);
    assert_eq!(names(&report), ["cancel", "cancel", "requeue", "requeue"]);

    // Held for Plex, then only the CPU is busy: a job that still runs goes on.
    let mut sim = Sim::new(Library::Classic);
    sim.transcodes = 1;
    sim.pass_killed_at(2);
    assert_eq!(sim.ours().paused_by, Some(Owner::Guard));
    sim.transcodes = 0;
    sim.cpu_percent = Some(40.0);
    for _ in 0..10 {
        sim.wait(60);
        let (report, result) = sim.pass_with(&rules);
        result.unwrap();
        assert_eq!((names(&report).len(), report.is_busy), (0, Some(true)));
    }
    assert_eq!(sim.ours().jobs.len(), 2);
    assert_eq!(sim.ours().paused_by, Some(Owner::Guard));
}

#[test]
fn the_cpu_has_one_limit_to_pause_and_a_lower_one_to_resume() {
    let rules = Rules {
        cpu: Some(CpuLimits {
            max: 50.0,
            resume: 30.0,
        }),
        ..rules()
    };
    let now: Timestamp = "2026-06-15T12:00:00Z".parse().unwrap();
    let decide = |state: GuardState, is_paused: bool, cpu: f64| {
        let tdarr = TdarrView {
            node: Some(NodeView {
                id: OURS.into(),
                is_paused,
                jobs: Vec::new(),
            }),
            ..TdarrView::default()
        };
        let activity = Activity {
            transcodes: 0,
            cpu_percent: Some(cpu),
        };
        super::step::step(state, activity, &tdarr, now, &rules)
    };
    assert_eq!(decide(GuardState::default(), false, 50.0).busy, None);
    let paused = decide(GuardState::default(), false, 50.1);
    assert!(matches!(paused.actions[..], [Action::Pause { .. }]));
    for (cpu, is_busy) in [(49.0, true), (30.0, true), (29.9, false)] {
        assert_eq!(
            decide(paused.state.clone(), true, cpu).busy.is_some(),
            is_busy,
            "{cpu}"
        );
    }
    // Someone resumed it, so the limit for a running node counts.
    let mut held = paused.state;
    held.hold.as_mut().unwrap().phase = super::Phase::Held;
    assert_eq!(decide(held, false, 40.0).busy, None);
}

#[test]
fn plex_is_refreshed_only_after_new_encodes_and_not_too_often() {
    let mut sim = Sim::new(Library::Classic);
    let mut refreshes = Vec::new();
    for finished in [0, 1, 1, 0, 0, 0] {
        for _ in 0..finished {
            sim.finish_a_job(OTHER);
        }
        sim.wait(1800);
        sim.pass().1.unwrap();
        refreshes.push(sim.refreshes);
    }
    // The first pass only counts. The second is due after the hour, and then nothing new was encoded.
    assert_eq!(refreshes, [0, 0, 1, 1, 1, 1]);
}

#[derive(Debug, Clone)]
enum Event {
    PlexStarts,
    PlexStops,
    PlexDown(bool),
    TdarrDown(bool),
    PersonPauses,
    PersonResumes,
    GlobalPause(bool),
    ClockBack(i64),
    Wait(i64),
    JobEnds(bool),
    Stage(Stage),
    StageAfterScan(Option<Stage>),
    Pass,
    KilledPass(usize),
}

fn stage() -> impl Strategy<Value = Stage> {
    prop_oneof![
        Just(LONG),
        Just(Stage::Moving),
        Just(Stage::Encoding("0:01:00")),
        Just(Stage::Encoding("Calc...")),
    ]
}

fn event() -> impl Strategy<Value = Event> {
    prop_oneof![
        3 => Just(Event::PlexStarts),
        3 => Just(Event::PlexStops),
        1 => any::<bool>().prop_map(Event::PlexDown),
        1 => any::<bool>().prop_map(Event::TdarrDown),
        2 => Just(Event::PersonPauses),
        2 => Just(Event::PersonResumes),
        1 => any::<bool>().prop_map(Event::GlobalPause),
        1 => (1..100_000_i64).prop_map(Event::ClockBack),
        6 => prop_oneof![0..90_i64, 0..8000_i64].prop_map(Event::Wait),
        2 => any::<bool>().prop_map(Event::JobEnds),
        3 => stage().prop_map(Event::Stage),
        2 => prop::option::of(stage()).prop_map(Event::StageAfterScan),
        8 => Just(Event::Pass),
        5 => (0..16_usize).prop_map(Event::KilledPass),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// `Sim::send` checks each action: only our node, only a pause of the guard, only a job with a written intent that
    /// encodes and has time left.
    #[test]
    fn no_sequence_of_events_breaks_a_promise(
        is_flow in any::<bool>(),
        events in prop::collection::vec(event(), 1..60),
    ) {
        let mut sim = Sim::new(if is_flow { Library::Flow } else { Library::Classic });
        for event in events {
            let was = (sim.ours().paused_by, sim.sent.len());
            match event {
                Event::PlexStarts => sim.transcodes = 1,
                Event::PlexStops => sim.transcodes = 0,
                Event::PlexDown(is_down) => sim.is_plex_down = is_down,
                Event::TdarrDown(is_down) => sim.is_tdarr_down = is_down,
                Event::PersonPauses => sim.person_pauses(),
                Event::PersonResumes => sim.person_resumes(),
                Event::GlobalPause(is_paused) => {
                    sim.is_globally_paused = is_paused;
                    sim.start_jobs();
                }
                Event::ClockBack(seconds) => sim.jump_back(seconds),
                Event::Wait(seconds) => sim.wait(seconds),
                Event::JobEnds(is_ours) => sim.finish_a_job(if is_ours { OURS } else { OTHER }),
                Event::Stage(stage) => sim.set_stage(stage),
                Event::StageAfterScan(stage) => sim.stage_after_scan = stage,
                Event::Pass => {
                    let is_blind = sim.is_plex_down || sim.is_tdarr_down;
                    let (_, result) = sim.pass();
                    prop_assert_eq!(result.is_err(), is_blind);
                    if is_blind {
                        prop_assert_eq!((sim.ours().paused_by, sim.sent.len()), was);
                    }
                }
                Event::KilledPass(effect) => sim.pass_killed_at(effect),
            }
        }
        sim.check_it_recovers();
    }
}

/// The job may still run on the node, so its item must stay.
#[test]
fn a_cancel_that_was_not_confirmed_waits_while_the_node_is_not_connected() {
    let now: Timestamp = "2026-01-02T03:04:05Z".parse().unwrap();
    let ago = |seconds: i64| Time(now - SignedDuration::from_secs(seconds));
    for (confirmed, is_in_library, age, actions, left, missing) in [
        (false, true, 120, 0, 1, false),
        (false, false, 120, 0, 1, false),
        (true, true, 120, 1, 1, false),
        // Given up with a warning, not silently.
        (false, true, 4000, 0, 0, false),
    ] {
        let mut state = GuardState::default();
        state.requeue.push(Cancelled {
            file: "/m/a.mkv".into(),
            job: "j1".into(),
            since: ago(age),
            confirmed,
            is_missing: false,
        });
        let view = TdarrView {
            cancelled: BTreeMap::from([(
                "j1".to_owned(),
                CancelledView {
                    is_in_library: Some(is_in_library),
                    file_status: Some("Queued".into()),
                    staged: Some(("processing".into(), json!({}))),
                },
            )]),
            ..TdarrView::default()
        };
        let decision = step(state, Activity::default(), &view, now, &rules());
        let case = format!("{confirmed} {is_in_library} {age}");
        assert_eq!(decision.actions.len(), actions, "{case}");
        assert_eq!(decision.state.requeue.len(), left, "{case}");
        assert!(
            decision
                .state
                .requeue
                .iter()
                .all(|file| file.is_missing == missing),
            "{case}"
        );
        let warned = decision
            .state
            .log
            .iter()
            .any(|entry| entry.text.contains("did not confirm"));
        assert_eq!(warned, age > 3600, "{case}");
    }
}
