//! The decisions of the guard, without any I/O: (state, observations, clock) -> (new state, actions).
//!
//! The order of the rules is the one in the design, "encode guard".

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde_json::Value;

use super::state::{Cancelled, GuardState, Hold, Phase, Time};
use crate::adapters::tdarr::encode::QUEUED;

/// A cancelled worker reports late. Before this time "queued" can still be overwritten.
const SETTLE_SECONDS: i64 = 30;
/// After this time a file that is still not queued is given up, with a warning.
const GIVE_UP_SECONDS: i64 = 3600;

/// An encode that ends sooner goes on: the job could be in its next step when the cancel arrives, and in that step the
/// original can be away from the library. In the lab the guess of Tdarr was up to three minutes too high.
const SAFE_SECONDS: i64 = 300;

/// The part of the config that the decisions need.
#[derive(Debug, Clone)]
pub struct Rules {
    pub service: String,
    /// Every Tdarr in the config, to tell a hold on another one from a hold on one that is gone.
    pub known_services: Vec<String>,
    pub node: String,
    pub quiet_seconds: i64,
    /// Cancel the encodes that run while Plex transcodes. Load on the CPU only pauses the node.
    pub cancel_running: bool,
    pub cpu: Option<CpuLimits>,
}

#[derive(Debug, Clone, Copy)]
pub struct CpuLimits {
    /// Above it a running node is paused.
    pub max: f64,
    /// Below it a held node may resume.
    pub resume: f64,
}

/// What else needs the machine. Something that could not be read is an error before it comes here.
#[derive(Debug, Clone, Copy, Default)]
pub struct Activity {
    pub transcodes: usize,
    /// `None` when nothing measures it, or when Plex already is a reason.
    pub cpu_percent: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct TdarrView {
    pub is_globally_paused: bool,
    /// The node of the config. `None` when it is not connected.
    pub node: Option<NodeView>,
    /// For each job in `GuardState::requeue`.
    pub cancelled: BTreeMap<String, CancelledView>,
}

#[derive(Debug, Clone, Default)]
pub struct NodeView {
    pub id: String,
    pub is_paused: bool,
    pub jobs: Vec<Job>,
}

/// A transcode that runs on the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: String,
    pub worker: String,
    /// The ID of its file record.
    pub file: String,
    /// Why it must not be cancelled now. `None`: it encodes, and has time left.
    pub keep: Option<Keep>,
}

/// Why a job goes on although Plex transcodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// It is in a step that can move the original, or nobody knows the step.
    NotEncoding,
    TimeLeftUnknown,
    EndsSoon,
    /// An earlier step may have moved it away.
    FileNotInLibrary,
}

impl Keep {
    pub fn of(is_encoding: bool, seconds_left: Option<i64>) -> Option<Self> {
        match seconds_left {
            _ if !is_encoding => Some(Self::NotEncoding),
            None => Some(Self::TimeLeftUnknown),
            Some(seconds) if seconds < SAFE_SECONDS => Some(Self::EndsSoon),
            Some(_) => None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CancelledView {
    /// Whether the file is at its place in the library. `None` when Tdarr could not tell it.
    pub is_in_library: Option<bool>,
    /// `None` when Tdarr says that it does not know the file.
    pub file_status: Option<String>,
    /// The item of the cancelled job in the staging section: its status, and all of it.
    pub staged: Option<(String, Value)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Pause {
        node_id: String,
    },
    Resume {
        node_id: String,
    },
    Cancel {
        node_id: String,
        job: Job,
    },
    /// Removes the item of a cancelled job from the staging section, so that its file starts again.
    ResetStaged {
        job: String,
        file: String,
        item: Value,
    },
    QueueFile {
        job: String,
        file: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    GlobalPause,
    NodeNotConnected,
    PausedBySomeoneElse,
}

#[derive(Debug, Clone)]
pub struct Decision {
    /// To be written before the first action: it holds the intent.
    pub state: GuardState,
    pub actions: Vec<Action>,
    pub skipped: Option<Skip>,
    /// The jobs that would be cancelled if it was safe.
    pub kept: Vec<(String, Keep)>,
    /// Why the machine is needed for something else. `None` is quiet.
    pub busy: Option<String>,
}

/// Rule 2: Plex or Tdarr could not be read. Nothing is sent, and quiet counts again from here. `tdarr` is there when
/// only Plex could not be read.
pub fn blind(
    mut state: GuardState,
    tdarr: Option<&TdarrView>,
    now: Timestamp,
    rules: &Rules,
) -> GuardState {
    follow_clock(&mut state, now);
    if let Some(tdarr) = tdarr {
        forget_ended_hold(&mut state, tdarr, now, rules);
    }
    if state.hold.is_some() {
        state.last_busy_at = Some(Time(now));
    }
    state
}

/// Rules 3 to 7. The lock and the reads, rules 1 and 2, come before.
pub fn step(
    mut state: GuardState,
    activity: Activity,
    tdarr: &TdarrView,
    now: Timestamp,
    rules: &Rules,
) -> Decision {
    follow_clock(&mut state, now);
    let requeue = requeue(&mut state, tdarr, now);
    // This comes first because it also decides which CPU limit counts.
    forget_ended_hold(&mut state, tdarr, now, rules);
    let busy = busy_reason(activity, state.hold.is_some(), rules);
    if busy.is_some() {
        state.last_busy_at = Some(Time(now));
    }
    let mut decision = Decision {
        state,
        actions: Vec::new(),
        skipped: None,
        kept: Vec::new(),
        busy,
    };
    if tdarr.is_globally_paused {
        decision.skipped = Some(Skip::GlobalPause);
    } else if let Some(node) = &tdarr.node {
        // Only Plex is worth the lost work. Load on the CPU can be short, and it lets an encode run to its end.
        let may_cancel = rules.cancel_running && activity.transcodes > 0;
        control(&mut decision, node, may_cancel, now, rules);
    } else {
        decision.skipped = Some(Skip::NodeNotConnected);
        let text = format!("the node {} is not connected", rules.node);
        decision.state.log_warning(now, &text);
    }
    decision.actions.extend(requeue);
    decision
}

/// Rule 5: a node that runs is not held any more, whoever resumed it.
fn forget_ended_hold(state: &mut GuardState, tdarr: &TdarrView, now: Timestamp, rules: &Rules) {
    let is_running = tdarr.node.as_ref().is_some_and(|node| !node.is_paused);
    if is_running
        && !tdarr.is_globally_paused
        && let Some(hold) = state.hold.take()
        && hold.phase == Phase::Held
    {
        state.log_action(
            now,
            format!(
                "someone resumed {}, the guard forgets its pause",
                rules.node
            ),
        );
    }
}

/// Rules 4, 6 and 7.
fn control(
    decision: &mut Decision,
    node: &NodeView,
    may_cancel: bool,
    now: Timestamp,
    rules: &Rules,
) {
    let state = &mut decision.state;
    let node_id = node.id.clone();
    if node.is_paused && state.hold.is_none() {
        decision.skipped = Some(Skip::PausedBySomeoneElse);
        return;
    }
    if let Some(hold) = &mut state.hold {
        // The pass that paused it ended before it could write this.
        hold.phase = Phase::Held;
    }
    match &decision.busy {
        Some(reason) if !node.is_paused => {
            state.hold = Some(Hold {
                service: rules.service.clone(),
                node: rules.node.clone(),
                phase: Phase::Pausing,
                reason: reason.clone(),
                since: Time(now),
            });
            decision.actions.push(Action::Pause { node_id });
        }
        Some(_) if may_cancel => {
            for job in node.jobs.iter().filter(|job| !is_ending(state, job, now)) {
                match job.keep {
                    Some(keep) => decision.kept.push((job.file.clone(), keep)),
                    None => decision.actions.push(Action::Cancel {
                        node_id: node_id.clone(),
                        job: job.clone(),
                    }),
                }
            }
        }
        None if state.hold.is_some() => {
            let last_busy = *state.last_busy_at.get_or_insert(Time(now));
            if last_busy.seconds_until(now) >= rules.quiet_seconds {
                decision.actions.push(Action::Resume { node_id });
            }
        }
        Some(_) | None => {}
    }
}

/// After the clock went backwards, a time in the future starts again now. Without that a hold could last for years.
fn follow_clock(state: &mut GuardState, now: Timestamp) {
    let times = state
        .last_busy_at
        .iter_mut()
        .chain(state.requeue.iter_mut().map(|file| &mut file.since));
    for time in times {
        *time = (*time).min(Time(now));
    }
}

fn busy_reason(activity: Activity, is_held: bool, rules: &Rules) -> Option<String> {
    if activity.transcodes > 0 {
        return Some(format!("Plex transcodes {} video", activity.transcodes));
    }
    let (percent, limits) = (activity.cpu_percent?, rules.cpu?);
    let is_busy = if is_held {
        percent >= limits.resume
    } else {
        percent > limits.max
    };
    is_busy.then(|| format!("other work uses {percent:.0}% of the CPU"))
}

/// It takes some seconds until a cancelled worker is gone.
fn is_ending(state: &GuardState, job: &Job, now: Timestamp) -> bool {
    state.requeue.iter().any(|known| {
        known.job == job.id && known.confirmed && known.since.seconds_until(now) < SETTLE_SECONDS
    })
}

/// The intent to cancel. To be written right before the request.
pub fn before_cancel(mut state: GuardState, job: &Job, now: Timestamp) -> GuardState {
    // An older job of the same file is history: this one started after it. An earlier cancel of this job did not
    // arrive, or did nothing, so its time starts again.
    state.requeue.retain(|known| known.file != job.file);
    state.requeue.push(Cancelled {
        file: job.file.clone(),
        job: job.id.clone(),
        since: Time(now),
        confirmed: false,
        is_missing: false,
    });
    state
}

enum Verdict {
    /// Queued again, or finished.
    Done,
    Act(Action),
    Wait,
    /// The library has no file at its place.
    Missing,
}

/// Looks at each cancelled file. A file is queued again only when its record says so and its cancelled job has left
/// the staging section: while the item is there, Tdarr never starts the file.
fn requeue(state: &mut GuardState, tdarr: &TdarrView, now: Timestamp) -> Vec<Action> {
    let mut actions = Vec::new();
    let mut warnings = Vec::new();
    state.requeue.retain_mut(|file| {
        // While the node is not connected nobody knows, so a job whose cancel was never confirmed counts as running.
        let is_running = tdarr.node.as_ref().map_or(!file.confirmed, |node| {
            node.jobs.iter().any(|job| job.id == file.job)
        });
        let view = tdarr.cancelled.get(&file.job);
        if file.is_missing && view.and_then(|view| view.is_in_library) == Some(true) {
            // Somebody brought it back, so the hour starts again.
            file.is_missing = false;
            file.since = Time(now);
        }
        let age = file.since.seconds_until(now);
        match verdict(file, view, is_running, age) {
            Verdict::Done => return false,
            // Also after the hour, once: Tdarr may have been down all the time. `after` then drops it.
            Verdict::Act(action) => actions.push(action),
            Verdict::Missing => file.is_missing = true,
            // Only the file itself ends this warning, or a person.
            Verdict::Wait if file.is_missing => {}
            // The cancel never arrived, and the job just goes on.
            Verdict::Wait if age > GIVE_UP_SECONDS && is_running && tdarr.node.is_some() => {
                return false;
            }
            Verdict::Wait if age > GIVE_UP_SECONDS => {
                warnings.push(gave_up(&file.file));
                return false;
            }
            Verdict::Wait => {}
        }
        true
    });
    for warning in warnings {
        state.log_warning(now, &warning);
    }
    actions
}

fn verdict(file: &Cancelled, view: Option<&CancelledView>, is_running: bool, age: i64) -> Verdict {
    let Some(view) = view else {
        return Verdict::Wait;
    };
    let is_settled = age >= SETTLE_SECONDS;
    match view.is_in_library {
        Some(true) => {}
        // A job that goes on, or a replace by the server, can have moved it for a moment.
        Some(false) if is_settled && !is_running => return Verdict::Missing,
        // It is not queued before it is known to be there.
        Some(false) | None => return Verdict::Wait,
    }
    if let Some((status, item)) = &view.staged {
        let is_over = match status.as_str() {
            "transcodeCancelled" | "transcodeError" => true,
            // The item can go as soon as Tdarr took the cancel. Checked: the file then starts again.
            "processing" => file.confirmed || (is_settled && !is_running),
            // For example an encode that ended just before the cancel, and waits to be accepted.
            _ => false,
        };
        return if is_over {
            Verdict::Act(Action::ResetStaged {
                job: file.job.clone(),
                file: file.file.clone(),
                item: item.clone(),
            })
        } else {
            Verdict::Wait
        };
    }
    if is_running {
        return Verdict::Wait;
    }
    match view.file_status.as_deref() {
        Some("Transcode error" | "Transcode cancelled") => Verdict::Act(Action::QueueFile {
            job: file.job.clone(),
            file: file.file.clone(),
        }),
        Some(QUEUED | "Transcode success" | "Not required") if is_settled => Verdict::Done,
        // Not known is no proof: Tdarr can give an empty answer for a file that is there and in error.
        _ => Verdict::Wait,
    }
}

fn gave_up(file: &str) -> String {
    format!(
        "{file} was cancelled by the guard, and Tdarr did not confirm within an hour that it is queued again"
    )
}

/// What an action changes in the state, once its answer is there. To be written after each action.
pub fn after(
    mut state: GuardState,
    action: &Action,
    has_succeeded: bool,
    now: Timestamp,
    rules: &Rules,
) -> GuardState {
    let node = &rules.node;
    match action {
        Action::Pause { .. } if has_succeeded => {
            if let Some(hold) = &mut state.hold {
                hold.phase = Phase::Held;
                let text = format!("paused {node}: {}", hold.reason);
                state.log_action(now, text);
            }
        }
        Action::Resume { .. } if has_succeeded => {
            state.hold = None;
            state.log_action(now, format!("resumed {node}"));
        }
        Action::Cancel { job, .. } if has_succeeded => {
            for known in &mut state.requeue {
                known.confirmed |= known.job == job.id;
            }
            state.log_action(now, format!("cancelled the encode of {}", job.file));
        }
        Action::ResetStaged { job, file, .. } | Action::QueueFile { job, file } => {
            if has_succeeded {
                state.log_action(now, format!("queued {file} again"));
            }
            let is_late = |known: &Cancelled| {
                known.job == *job && known.since.seconds_until(now) > GIVE_UP_SECONDS
            };
            if state.requeue.iter().any(is_late) {
                state.requeue.retain(|known| !is_late(known));
                state.log_warning(now, &gave_up(file));
            }
        }
        // The next pass looks at the node and finds out whether it happened.
        Action::Pause { .. } | Action::Resume { .. } | Action::Cancel { .. } => {}
    }
    state
}
