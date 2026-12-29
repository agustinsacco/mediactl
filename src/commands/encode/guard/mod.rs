//! `encode guard`: keeps one Tdarr node idle while Plex transcodes. `step` decides, `pass` acts, `state` remembers.

mod pass;
mod state;
mod step;
#[cfg(test)]
mod tests;
mod view;

use std::iter;
use std::time::Duration;

use jiff::Timestamp;
use serde_json::{Value, json};

use self::pass::{Done, Report, World, pass};
use self::state::{GuardState, Hold, LogKind, Phase, Store};
use self::step::{Action, Activity, CancelledView, CpuLimits, Keep, Rules, Skip, TdarrView};
use self::view::{has_transcodes, node_view, our_node};
use crate::adapters::plex::PlexClient;
use crate::adapters::tdarr::TdarrClient;
use crate::commands::meta::{CHANGED, Field, field};
use crate::commands::{first_unknown_or_first, problem_text};
use crate::core::app::App;
use crate::core::child::{self, ChildSpec};
use crate::core::config::{Config, Service};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::{FileLock, directory_of};
use crate::core::output::{Outcome, app_names, app_words, line};
use crate::core::redact::Redactor;
use crate::core::runtime::Runtime;

const CPU_TIMEOUT: Duration = Duration::from_secs(30);
/// A person waits this long for a pass that is running.
const GUARD_LOCK_WAIT: Duration = Duration::from_secs(60);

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
        "What was sent: action (pause, resume, cancel, requeue or refresh_plex), file, changed (null when there was no clear answer), problem",
    ),
    field(
        "kept",
        "array",
        "Encodes that go on although Plex transcodes and cancel_running is on, because a cancel is not safe now: file, reason (not_encoding: another step, or nobody knows the step; time_left_unknown; ends_soon; file_not_in_library). The next pass looks again",
    ),
    MISSING_FILES,
];

const MISSING_FILES: Field = field(
    "missing_files",
    "array|null",
    "Files that are not in the library any more after the guard cancelled their encode. They need a person. null when this pass did not look",
);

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

fn tdarr_of_guard(config: &Config) -> Result<&Service> {
    service(config, App::Tdarr, config.guard.tdarr.as_deref())
}

/// The Tdarr that the guard works on. `None` when there is none, or the config does not say which.
pub fn guarded_tdarr(config: &Config) -> Option<&Service> {
    tdarr_of_guard(config).ok()
}

fn tdarr_names(config: &Config) -> Vec<String> {
    let tdarrs = config
        .services()
        .filter(|service| service.app == App::Tdarr);
    tdarrs.map(|service| service.name.clone()).collect()
}

/// Whether `encode resume` for this service ends the hold. After a rename nothing has the old name any more, and then
/// the Tdarr of the guard is the one.
fn is_hold_of(config: &Config, hold: &Hold, service: &Service) -> bool {
    hold.service == service.name
        || (!tdarr_names(config).contains(&hold.service)
            && tdarr_of_guard(config).is_ok_and(|ours| ours.name == service.name))
}

fn cpu_limits(max: f64, resume: Option<f64>) -> Result<CpuLimits> {
    let resume = resume.unwrap_or(max);
    if resume <= 0.0 {
        return Err(Error::not_configured(
            "With these limits the guard would never resume the node: the use of the CPU is never below 0%",
        )
        .with_hint("Set guard.resume_cpu_percent above 0. Without it, guard.max_cpu_percent counts."));
    }
    Ok(CpuLimits { max, resume })
}

impl<'r, 'h> Guard<'r, 'h> {
    fn new(runtime: &'r Runtime<'h>) -> Result<Self> {
        let config = runtime.config()?;
        let guard = &config.guard;
        let tdarr_service = tdarr_of_guard(config)?;
        let plex_service = service(config, App::Plex, guard.plex.as_deref())?;
        let tdarr = TdarrClient::new(runtime, tdarr_service)?;
        let Some(node) = &guard.node else {
            return Err(no_node(&tdarr, &runtime.redactor));
        };
        let cpu = match (&guard.cpu_command, guard.max_cpu_percent) {
            (None, _) => None,
            (Some(_), Some(max)) => Some(cpu_limits(max, guard.resume_cpu_percent)?),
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
                known_services: tdarr_names(config),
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
        let Err(first) = result else {
            return Ok(self.outcome(&report, Some(&state)));
        };
        let of_actions = report.done.iter().filter_map(|done| done.error.as_ref());
        let error = first_unknown_or_first(iter::once(&first).chain(of_actions))
            .unwrap_or(&first)
            .clone();
        // `errors` shows it, because nobody reads the output of a timer.
        let text = app_words(&error.message, &self.runtime.redactor);
        state.log_warning(self.runtime.now(), &text);
        if self.store.save(&state).is_err() {
            self.runtime.note("The guard could not write its state");
        }
        if report.has_changed() != Some(true) {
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
            "kept": report.kept.iter().map(kept_value).collect::<Vec<_>>(),
            "missing_files": state.map(missing_files),
        });
        let mut lines = vec![text(report, skipped, is_held, &self.rules.node)];
        let missing = state.map(missing_files).unwrap_or_default();
        lines.extend(
            missing
                .into_iter()
                .map(|file| format!("  ! {}", line(&missing_text(file)))),
        );
        Outcome::new(data, lines.join("\n"))
    }

    fn view(&self, state: &GuardState) -> Result<TdarrView> {
        // These scans can take long, so they come first: a cancel needs a new view of the node and its steps. An error
        // here must not keep the node from being resumed.
        let scans: Vec<Option<bool>> = state
            .requeue
            .iter()
            .map(|file| self.tdarr.has_library_file(&file.file).ok())
            .collect();
        let is_globally_paused = self.tdarr.global_pause()?;
        let node = our_node(self.tdarr.encode_nodes()?, &self.rules.node)?;
        let has_jobs = node.as_ref().is_some_and(has_transcodes);
        let needs_staged = !state.requeue.is_empty() || (self.rules.cancel_running && has_jobs);
        let staged = if needs_staged {
            self.tdarr.staged()?
        } else {
            Vec::new()
        };
        let mut view = TdarrView {
            is_globally_paused,
            node: node.map(|node| node_view(node, &staged)).transpose()?,
            ..TdarrView::default()
        };
        for (file, is_in_library) in state.requeue.iter().zip(scans) {
            let item = staged
                .iter()
                .find(|item| item.job_id.as_deref() == Some(&file.job));
            let cancelled = CancelledView {
                is_in_library,
                file_status: self.tdarr.file_status(&file.file)?,
                staged: item.map(|item| (item.status.clone(), item.item.clone())),
            };
            view.cancelled.insert(file.job.clone(), cancelled);
        }
        Ok(view)
    }

    fn cpu_percent(&self, argv: &[String]) -> Result<f64> {
        let config_file = self.runtime.config_file()?;
        let output = child::run(&ChildSpec {
            argv,
            env: &self.runtime.child_env(),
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

fn no_node(tdarr: &TdarrClient, redactor: &Redactor) -> Error {
    let nodes = tdarr.encode_nodes().unwrap_or_default();
    let mut message = "The guard does not know which node it controls".to_owned();
    if !nodes.is_empty() {
        let names = app_names(nodes.iter().map(|node| node.name.as_str()), redactor);
        message = format!("{message}. Tdarr has: {names}");
    }
    Error::not_configured(message)
        .with_hint("Set node below [guard] in the config to the name of a Tdarr node")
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

    fn has_library_file(&mut self, file: &str) -> Result<bool> {
        self.guard.tdarr.has_library_file(file)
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

    fn refresh_plex(&mut self) -> Result<Vec<Result<()>>> {
        let plex = &self.guard.plex;
        let libraries = plex.libraries()?;
        Ok(libraries.iter().map(|library| plex.scan(library)).collect())
    }
}

fn action_value(done: &Done) -> Value {
    json!({
        "action": done.name,
        "file": done.file,
        "changed": done.changed,
        "problem": done.error.as_ref().map(Error::to_value),
    })
}

fn kept_value((file, keep): &(String, Keep)) -> Value {
    let reason = match keep {
        Keep::NotEncoding => "not_encoding",
        Keep::TimeLeftUnknown => "time_left_unknown",
        Keep::EndsSoon => "ends_soon",
        Keep::FileNotInLibrary => "file_not_in_library",
    };
    json!({ "file": file, "reason": reason })
}

fn kept_text(keep: Keep) -> &'static str {
    match keep {
        Keep::NotEncoding => "it is not known to be in an encode step",
        Keep::TimeLeftUnknown => "Tdarr does not tell yet how long it takes",
        Keep::EndsSoon => "it ends soon",
        Keep::FileNotInLibrary => "the library does not have the original at its place now",
    }
}

fn missing_files(state: &GuardState) -> Vec<&str> {
    let missing = state.requeue.iter().filter(|file| file.is_missing);
    missing.map(|file| file.file.as_str()).collect()
}

fn missing_text(file: &str) -> String {
    format!(
        "{file} is not in the library, or Tdarr can't read it, since the guard cancelled its encode. Look for it where the flow puts originals, and bring it back"
    )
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
    for (file, keep) in &report.kept {
        lines.push(format!("  goes on  {}  ({})", line(file), kept_text(*keep)));
    }
    lines.join("\n")
}

/// What `encode status` shows of the guard, for this Tdarr.
pub fn status(runtime: &Runtime, service: &Service) -> Result<Value> {
    let state = Store::new(runtime)?.load()?;
    let config = runtime.config()?;
    let hold = state.hold.as_ref();
    let hold = hold.filter(|hold| is_hold_of(config, hold, service));
    Ok(json!({
        "hold": hold.map(|hold| json!({
            "node": hold.node,
            "reason": hold.reason,
            "since": hold.since.0.to_string(),
            "is_confirmed": hold.phase == Phase::Held,
        })),
        "last_busy_at": state.last_busy_at.map(|time| time.0.to_string()),
        "requeue_pending": state.requeue.len(),
        "missing_files": missing_files(&state),
    }))
}

/// `encode pause` and `encode resume` hold it, so that no pass undoes half of their work.
pub struct Takeover<'r, 'h> {
    runtime: &'r Runtime<'h>,
    service: &'r Service,
    store: Store,
    /// `None` when the file is damaged. It stays in its place until `end`, so that the guard goes on to fail.
    state: Option<GuardState>,
    _lock: FileLock,
}

impl<'r, 'h> Takeover<'r, 'h> {
    pub fn begin(runtime: &'r Runtime<'h>, service: &'r Service) -> Result<Self> {
        let store = Store::new(runtime)?;
        let Some(lock) = store.lock(GUARD_LOCK_WAIT)? else {
            return Err(Error::new(
                ErrorKind::Timeout,
                "The guard is still in the middle of a pass",
            ));
        };
        Ok(Self {
            runtime,
            service,
            state: store.load_unless_damaged()?,
            store,
            _lock: lock,
        })
    }

    /// The node of this service that the guard holds.
    pub fn held_node(&self) -> Option<&str> {
        let hold = self.state.as_ref()?.hold.as_ref()?;
        (hold.service == self.service.name).then_some(&hold.node)
    }

    /// Forgets the guard's pause of a node of this service. Returns whether there was one.
    pub fn clear_hold(&mut self, command: &str) -> Result<bool> {
        let config = self.runtime.config()?;
        let Some(state) = &mut self.state else {
            return Ok(false);
        };
        let is_here = |hold: &Hold| is_hold_of(config, hold, self.service);
        if !state.hold.as_ref().is_some_and(is_here) {
            return Ok(false);
        }
        state.hold = None;
        state.log_action(
            self.runtime.now(),
            format!("{command} ended the pause of the guard"),
        );
        self.store.save(state)?;
        Ok(true)
    }

    /// Ends the warnings about files that are gone from the library: the file can have come back under another name, and
    /// only a person knows that. Returns whether there was one.
    pub fn forget_missing_files(&mut self) -> Result<bool> {
        let is_ours =
            tdarr_of_guard(self.runtime.config()?).is_ok_and(|ours| ours.name == self.service.name);
        let Some(state) = self.state.as_mut().filter(|_| is_ours) else {
            return Ok(false);
        };
        let files: Vec<String> = missing_files(state).into_iter().map(line).collect();
        if files.is_empty() {
            return Ok(false);
        }
        state.requeue.retain(|file| !file.is_missing);
        let text = format!(
            "encode resume ended the warning about files that are not in the library: {}",
            files.join(", ")
        );
        state.log_action(self.runtime.now(), text.clone());
        self.store.save(state)?;
        self.runtime.note(&text);
        Ok(true)
    }

    /// Every node now is as the person wants, so what a damaged state knew is not needed any more. Returns whether it
    /// was put aside.
    pub fn end(self) -> Result<bool> {
        if self.state.is_some() {
            return Ok(false);
        }
        // Its hold can only be on the Tdarr of the guard, and this command may have been for another one.
        let next = match tdarr_of_guard(self.runtime.config()?) {
            Ok(ours) if ours.name == self.service.name => {
                let aside = self.store.put_aside()?;
                self.runtime.note(&format!(
                    "The state of the guard was damaged and is now in {}. Files that the guard cancelled may need a requeue in Tdarr.",
                    aside.display()
                ));
                return Ok(true);
            }
            Ok(ours) => format!("Run also: mediactl encode resume --service {}", ours.name),
            Err(_) => {
                "Set tdarr below [guard] in the config, then run this again for it.".to_owned()
            }
        };
        self.runtime.note(&format!(
            "The state of the guard is damaged and was left as it is, because it can be about another Tdarr. {next}"
        ));
        Ok(false)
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

/// The warnings since a time, the oldest first, and before them each file that is still missing, whatever its age. A
/// guard that never ran has none.
pub fn warnings_since(runtime: &Runtime, since: Timestamp) -> Result<Vec<GuardWarning>> {
    let state = Store::new(runtime)?.load()?;
    let recent = |entry: &state::LogEntry| entry.kind == LogKind::Warning && entry.at.0 >= since;
    let missing = state.requeue.iter().filter(|file| file.is_missing);
    let missing = missing.map(|file| GuardWarning {
        at: file.since.0,
        text: missing_text(&file.file),
        count: 1,
    });
    let logged = state.log.iter().filter(|entry| recent(entry));
    let logged = logged.map(|entry| GuardWarning {
        at: entry.at.0,
        text: entry.text.clone(),
        count: entry.count,
    });
    Ok(missing.chain(logged).collect())
}
