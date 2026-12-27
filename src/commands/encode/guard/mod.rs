//! `encode guard`: keeps one Tdarr node idle while Plex transcodes. `step` decides, `pass` acts, `state` remembers.

mod pass;
mod state;
mod step;
#[cfg(test)]
mod tests;

use std::time::Duration;

use jiff::Timestamp;
use serde_json::{Value, json};

use self::pass::{Done, Report, World, pass};
use self::state::{GuardState, LogKind, Phase, Store};
use self::step::{
    Action, Activity, CancelledView, CpuLimits, Job, NodeView, Rules, Skip, TdarrView,
};
use crate::adapters::plex::PlexClient;
use crate::adapters::tdarr::TdarrClient;
use crate::adapters::tdarr::encode::{EncodeNode, Staged, Worker};
use crate::commands::meta::{CHANGED, Field, field};
use crate::commands::problem_text;
use crate::core::app::App;
use crate::core::child::{self, ChildSpec};
use crate::core::config::{Config, Service};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::{FileLock, directory_of};
use crate::core::output::{Outcome, app_words, line};
use crate::core::runtime::Runtime;

const CPU_TIMEOUT: Duration = Duration::from_secs(30);
/// A person waits this long for a pass that is running.
const LOCK_WAIT: Duration = Duration::from_secs(60);

pub const OUTPUT: &[Field] = &[
    CHANGED,
    field(
        "skipped",
        "string|null",
        "Why this pass left the node alone",
    )
    .one_of(&[
        "locked",
        "global_pause",
        "node_not_connected",
        "paused_by_someone_else",
    ]),
    field("node", "string", "The node that the guard controls"),
    field(
        "busy",
        "boolean|null",
        "Whether something else needs the machine. null when this pass did not look",
    ),
    field("reason", "string|null", "What needs the machine"),
    field(
        "held",
        "boolean|null",
        "Whether the guard holds the node now. null when this pass did not look",
    ),
    field(
        "requeue_pending",
        "integer|null",
        "Cancelled files that Tdarr did not confirm as queued yet",
    ),
    field(
        "actions",
        "array",
        "What was sent: action (pause, resume, cancel, requeue or refresh_plex), file, changed, problem",
    ),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Go on, with one pass every `interval_seconds` of the config
    #[arg(long)]
    watch: bool,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    // A mistake in the config does not go away by itself, so it also ends --watch.
    let guard = Guard::new(runtime)?;
    if !args.watch {
        return guard.pass();
    }
    let interval = runtime.config()?.guard.interval;
    loop {
        match guard.pass() {
            Ok(outcome) => {
                runtime.emit(&outcome)?;
                if let Some(error) = &outcome.error {
                    runtime.print_error(error);
                }
            }
            Err(error) => runtime.print_error(&error),
        }
        if !runtime.pause(interval) {
            return Ok(Outcome::nothing());
        }
    }
}

struct Guard<'r, 'h> {
    runtime: &'r Runtime<'h>,
    store: Store,
    tdarr: TdarrClient,
    plex: PlexClient,
    rules: Rules,
    cpu_command: Option<&'r [String]>,
    refresh_seconds: Option<i64>,
}

fn whole_seconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

fn service<'c>(config: &'c Config, app: App, name: Option<&str>) -> Result<&'c Service> {
    config.select_one(&[app], name).map_err(|error| {
        if error.kind == ErrorKind::Usage {
            error.with_hint(format!("Set {app} below [guard] in the config."))
        } else {
            error
        }
    })
}

impl<'r, 'h> Guard<'r, 'h> {
    fn new(runtime: &'r Runtime<'h>) -> Result<Self> {
        let config = runtime.config()?;
        let guard = &config.guard;
        let tdarr_service = service(config, App::Tdarr, guard.tdarr.as_deref())?;
        let plex_service = service(config, App::Plex, guard.plex.as_deref())?;
        let tdarr = TdarrClient::new(runtime, tdarr_service)?;
        let Some(node) = &guard.node else {
            return Err(no_node(&tdarr));
        };
        let cpu = match (&guard.cpu_command, guard.max_cpu_percent) {
            (None, _) => None,
            (Some(_), Some(max)) => Some(CpuLimits {
                max,
                resume: guard.resume_cpu_percent.unwrap_or(max),
            }),
            (Some(_), None) => {
                return Err(Error::not_configured(
                    "guard.cpu_command needs guard.max_cpu_percent",
                ));
            }
        };
        Ok(Self {
            runtime,
            store: Store::new(runtime)?,
            plex: PlexClient::new(runtime, plex_service)?,
            tdarr,
            rules: Rules {
                service: tdarr_service.name.clone(),
                node: node.clone(),
                quiet_seconds: whole_seconds(guard.quiet),
                cancel_running: guard.cancel_running,
                cpu,
            },
            cpu_command: guard.cpu_command.as_deref(),
            refresh_seconds: guard.refresh_plex.map(whole_seconds),
        })
    }

    fn pass(&self) -> Result<Outcome> {
        let Some(_lock) = self.store.lock(Duration::ZERO)? else {
            return Ok(self.outcome(&Report::default(), None));
        };
        let mut state = self.store.load()?;
        let mut world = RealWorld { guard: self };
        let (report, result) = pass(&mut world, &self.rules, self.refresh_seconds, &mut state);
        let Err(error) = result else {
            return Ok(self.outcome(&report, Some(&state)));
        };
        // `errors` shows it, because nobody reads the output of a timer.
        let text = self.runtime.redactor.text(&app_words(&error.message));
        state.log_warning(self.runtime.now(), &text);
        if self.store.save(&state).is_err() {
            self.runtime.note("The guard could not write its state");
        }
        if !report.has_changed() {
            return Err(error);
        }
        let partial = Error::new(ErrorKind::Partial, error.message);
        let hint = error
            .hint
            .unwrap_or_else(|| "The next pass goes on from here.".into());
        Ok(self
            .outcome(&report, Some(&state))
            .with_error(partial.with_hint(hint)))
    }

    /// Without a state another pass had the lock.
    fn outcome(&self, report: &Report, state: Option<&GuardState>) -> Outcome {
        let skipped = match (state, report.skipped) {
            (None, _) => Some("locked"),
            (_, None) => None,
            (_, Some(Skip::GlobalPause)) => Some("global_pause"),
            (_, Some(Skip::NodeNotConnected)) => Some("node_not_connected"),
            (_, Some(Skip::PausedBySomeoneElse)) => Some("paused_by_someone_else"),
        };
        let is_held = state.map(|state| state.hold.is_some());
        let data = json!({
            "changed": report.has_changed(),
            "skipped": skipped,
            "node": self.rules.node,
            "busy": report.is_busy,
            "reason": report.reason,
            "held": is_held,
            "requeue_pending": state.map(|state| state.requeue.len()),
            "actions": report.done.iter().map(action_value).collect::<Vec<_>>(),
        });
        Outcome::new(data, text(report, skipped, is_held, &self.rules.node))
    }

    fn view(&self, state: &GuardState) -> Result<TdarrView> {
        let is_globally_paused = self.tdarr.global_pause()?;
        let node = self.node()?;
        let has_jobs = node
            .as_ref()
            .is_some_and(|node| jobs(node).next().is_some());
        let needs_staged = !state.requeue.is_empty() || (self.rules.cancel_running && has_jobs);
        let staged = if needs_staged {
            self.tdarr.staged()?
        } else {
            Vec::new()
        };
        let mut view = TdarrView {
            is_globally_paused,
            node: node.map(|node| NodeView {
                jobs: jobs(&node)
                    .filter_map(|(worker, id)| job(worker, id, &staged))
                    .collect(),
                id: node.id,
                is_paused: node.is_paused,
            }),
            ..TdarrView::default()
        };
        for file in &state.requeue {
            let item = staged
                .iter()
                .find(|item| item.job_id.as_deref() == Some(&file.job));
            let cancelled = CancelledView {
                file_status: self.tdarr.file_status(&file.file)?,
                staged: item.map(|item| (item.status.clone(), item.item.clone())),
            };
            view.cancelled.insert(file.job.clone(), cancelled);
        }
        Ok(view)
    }

    fn node(&self) -> Result<Option<EncodeNode>> {
        let mut nodes = self.tdarr.encode_nodes()?;
        nodes.retain(|node| node.name == self.rules.node);
        if nodes.len() > 1 {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!(
                    "Tdarr has more than one node with the name {}",
                    self.rules.node
                ),
            )
            .with_hint("Give each node its own name. The guard changed nothing."));
        }
        Ok(nodes.pop())
    }

    fn cpu_percent(&self, argv: &[String]) -> Result<f64> {
        let config_file = self.runtime.config_file()?;
        let output = child::run(&ChildSpec {
            argv,
            env: &self.runtime.env,
            config_dir: directory_of(&config_file),
            timeout: CPU_TIMEOUT,
            max_output_bytes: 4096,
        })?;
        let text = String::from_utf8_lossy(&output.stdout);
        let number = text.trim().trim_end_matches('%').trim_end();
        number
            .parse()
            .ok()
            .filter(|percent| output.succeeded() && (0.0..=100.0).contains(percent))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::BadResponse,
                    "guard.cpu_command did not give a number from 0 to 100",
                )
                .with_hint("Run the command yourself. It must print only the number and end with the exit code 0.")
            })
    }
}

/// The transcodes of a node. Health checks are short and change no file, so the guard lets them end.
fn jobs(node: &EncodeNode) -> impl Iterator<Item = (&Worker, &str)> {
    node.workers.iter().filter_map(|worker| {
        let job = worker.job.as_ref()?;
        (job.kind == "transcode").then_some((worker, job.job_id.as_str()))
    })
}

fn job(worker: &Worker, id: &str, staged: &[Staged]) -> Option<Job> {
    let item = staged
        .iter()
        .find(|item| item.job_id.as_deref() == Some(id));
    // The staging section and `original_file` name the file in the library. `file` can be one in the cache.
    let file = worker
        .original_file
        .as_ref()
        .or(item.map(|item| &item.file))
        .or(worker.file.as_ref())?;
    Some(Job {
        id: id.to_owned(),
        worker: worker.id.clone(),
        file: file.clone(),
    })
}

fn no_node(tdarr: &TdarrClient) -> Error {
    let nodes = tdarr.encode_nodes().unwrap_or_default();
    let names: Vec<&str> = nodes.iter().map(|node| node.name.as_str()).collect();
    let choice = if names.is_empty() {
        "Set node below [guard] in the config to the name of a Tdarr node.".to_owned()
    } else {
        format!(
            "Set node below [guard] in the config to one of: {}",
            names.join(", ")
        )
    };
    Error::not_configured("The guard does not know which node it controls").with_hint(choice)
}

struct RealWorld<'g, 'r, 'h> {
    guard: &'g Guard<'r, 'h>,
}

impl World for RealWorld<'_, '_, '_> {
    fn now(&self) -> Timestamp {
        self.guard.runtime.now()
    }

    fn activity(&mut self) -> Result<Activity> {
        let transcodes = self.guard.plex.video_transcodes()?;
        let cpu_percent = match self.guard.cpu_command {
            Some(argv) if transcodes == 0 => Some(self.guard.cpu_percent(argv)?),
            _ => None,
        };
        Ok(Activity {
            transcodes,
            cpu_percent,
        })
    }

    fn tdarr(&mut self, state: &GuardState) -> Result<TdarrView> {
        self.guard.view(state)
    }

    fn save(&mut self, state: &GuardState) -> Result<()> {
        self.guard.store.save(state)
    }

    fn send(&mut self, action: &Action) -> Result<()> {
        let tdarr = &self.guard.tdarr;
        match action {
            Action::Pause { node_id } => tdarr.set_node_paused(node_id, true),
            Action::Resume { node_id } => tdarr.set_node_paused(node_id, false),
            Action::Cancel { node_id, job } => tdarr.cancel_worker(node_id, &job.worker),
            Action::ResetStaged { item, .. } => tdarr.reset_staged(item),
            Action::QueueFile { file, .. } => tdarr.queue_file(file),
        }
    }

    fn transcode_count(&mut self) -> Result<u64> {
        self.guard.tdarr.transcode_count()
    }

    fn refresh_plex(&mut self) -> Result<()> {
        self.guard.plex.refresh_libraries().map(|_| ())
    }
}

fn action_value(done: &Done) -> Value {
    json!({
        "action": done.name,
        "file": done.file,
        "changed": done.error.is_none(),
        "problem": done.error.as_ref().map(Error::to_value),
    })
}

fn text(report: &Report, skipped: Option<&str>, is_held: Option<bool>, node: &str) -> String {
    let state = match (skipped, is_held) {
        (Some("locked"), _) => "another run has the lock, nothing done",
        (Some("global_pause"), _) => "left alone, all nodes are paused in Tdarr",
        (Some("node_not_connected"), _) => "not connected",
        (Some(_), _) => "left alone, someone else paused it",
        (None, Some(true)) => "held by the guard",
        (None, _) => "free to encode",
    };
    let mut lines = vec![match &report.reason {
        Some(reason) => format!("{}  {state}  ({})", line(node), line(reason)),
        None => format!("{}  {state}", line(node)),
    }];
    for done in &report.done {
        let file = done.file.as_deref().map(line).unwrap_or_default();
        lines.push(format!("  {}  {file}", done.name).trim_end().to_owned());
        lines.extend(done.error.as_ref().map(problem_text));
    }
    lines.join("\n")
}

/// What `encode status` shows of the guard, for this Tdarr.
pub fn status(runtime: &Runtime, service: &Service) -> Result<Value> {
    let state = Store::new(runtime)?.load()?;
    let hold = state.hold.filter(|hold| hold.service == service.name);
    Ok(json!({
        "hold": hold.map(|hold| json!({
            "node": hold.node,
            "reason": hold.reason,
            "since": hold.since.0.to_string(),
            "is_confirmed": hold.phase == Phase::Held,
        })),
        "last_busy_at": state.last_busy_at.map(|time| time.0.to_string()),
        "requeue_pending": state.requeue.len(),
    }))
}

/// `encode pause` and `encode resume` hold it, so that no pass undoes half of their work.
pub struct Takeover {
    store: Store,
    state: GuardState,
    _lock: FileLock,
}

impl Takeover {
    pub fn begin(runtime: &Runtime) -> Result<Self> {
        let store = Store::new(runtime)?;
        let Some(lock) = store.lock(LOCK_WAIT)? else {
            return Err(Error::new(
                ErrorKind::Timeout,
                "The guard is still in the middle of a pass",
            ));
        };
        let (state, aside) = store.load_or_put_aside()?;
        if let Some(path) = aside {
            store.save(&state)?;
            runtime.note(&format!(
                "The state of the guard was damaged and is now in {}. Files that the guard cancelled may need a requeue in Tdarr.",
                path.display()
            ));
        }
        Ok(Self {
            store,
            state,
            _lock: lock,
        })
    }

    /// Forgets the guard's pause of a node of this service. Returns whether there was one.
    pub fn clear_hold(&mut self, now: Timestamp, service: &Service, command: &str) -> Result<bool> {
        let is_here = |hold: &state::Hold| hold.service == service.name;
        if !self.state.hold.as_ref().is_some_and(is_here) {
            return Ok(false);
        }
        self.state.hold = None;
        self.state
            .log_action(now, format!("{command} ended the pause of the guard"));
        self.store.save(&self.state)?;
        Ok(true)
    }
}

/// A warning of the guard, for `errors`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardWarning {
    /// The last time.
    pub at: Timestamp,
    pub text: String,
    pub count: u64,
}

/// The warnings since a time, the oldest first. A guard that never ran has none.
pub fn warnings_since(runtime: &Runtime, since: Timestamp) -> Result<Vec<GuardWarning>> {
    let state = Store::new(runtime)?.load()?;
    let recent = |entry: &state::LogEntry| entry.kind == LogKind::Warning && entry.at.0 >= since;
    Ok(state
        .log
        .into_iter()
        .filter(recent)
        .map(|entry| GuardWarning {
            at: entry.at.0,
            text: entry.text,
            count: entry.count,
        })
        .collect())
}
