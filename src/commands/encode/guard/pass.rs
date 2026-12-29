//! One pass: read, decide, save the intent, act, save the result. A pass can end between any two of these, and the next
//! one repairs it.

use jiff::Timestamp;

use super::state::{GuardState, PlexRefresh, Time};
use super::step::{
    Action, Activity, Job, Keep, Rules, Skip, TdarrView, after, before_cancel, blind, step,
};
use crate::commands::{any_changed, first_unknown_or_first, has_changed};
use crate::core::error::{Error, ErrorKind, Result};

/// Pause, then cancel what still runs, then queue the files again. Each needs a new look at Tdarr.
const ROUNDS: usize = 3;

/// Everything outside of the decisions, so that a test can stop a pass at every point.
pub trait World {
    fn now(&self) -> Timestamp;
    fn activity(&mut self) -> Result<Activity>;
    fn tdarr(&mut self, state: &GuardState) -> Result<TdarrView>;
    /// Whether the file is at its place in the library.
    fn has_library_file(&mut self, file: &str) -> Result<bool>;
    fn save(&mut self, state: &GuardState) -> Result<()>;
    fn send(&mut self, action: &Action) -> Result<()>;
    fn transcode_count(&mut self) -> Result<u64>;
    /// One result for each library. An error means that nothing was sent.
    fn refresh_plex(&mut self) -> Result<Vec<Result<()>>>;
}

#[derive(Debug, Default)]
pub struct Report {
    /// `None` when the pass could not see whether something else needs the machine.
    pub is_busy: Option<bool>,
    pub reason: Option<String>,
    pub skipped: Option<Skip>,
    pub done: Vec<Done>,
    /// The files whose encode goes on although Plex transcodes, and why.
    pub kept: Vec<(String, Keep)>,
}

/// An action that was sent.
#[derive(Debug)]
pub struct Done {
    pub name: &'static str,
    pub file: Option<String>,
    /// `None` when it was sent without a clear answer.
    pub changed: Option<bool>,
    pub error: Option<Error>,
}

impl Report {
    pub fn has_changed(&self) -> Option<bool> {
        any_changed(self.done.iter().map(|done| done.changed))
    }
}

/// `state` always is what the pass knows at its end, also when it failed.
pub fn pass(
    world: &mut impl World,
    rules: &Rules,
    refresh_seconds: Option<i64>,
    state: &mut GuardState,
) -> (Report, Result<()>) {
    let mut report = Report::default();
    let mut result = guard_node(world, rules, state, &mut report);
    // Without a clear view of Plex and Tdarr nothing is sent at all.
    if report.is_busy.is_some()
        && let Some(seconds) = refresh_seconds
    {
        let refreshed = refresh(world, seconds, state, &mut report);
        result = result.and(refreshed);
    }
    (report, result)
}

fn guard_node(
    world: &mut impl World,
    rules: &Rules,
    state: &mut GuardState,
    report: &mut Report,
) -> Result<()> {
    check_hold(state, rules)?;
    // Tdarr comes last: Plex and the CPU command can take long, and a person can pause the node in that time.
    let (activity, mut tdarr) = match (world.activity(), world.tdarr(state)) {
        (Ok(activity), Ok(tdarr)) => (activity, tdarr),
        (Err(error), tdarr) => {
            remember_blind(world, state, tdarr.as_ref().ok(), rules);
            return Err(error);
        }
        (Ok(_), Err(error)) => {
            remember_blind(world, state, None, rules);
            return Err(error);
        }
    };
    for round in 1..=ROUNDS {
        let decision = step(state.clone(), activity, &tdarr, world.now(), rules);
        report.is_busy = Some(decision.busy.is_some());
        report.reason = decision.busy;
        report.skipped = decision.skipped;
        report.kept = decision.kept;
        save_if_new(world, state, decision.state)?;
        if decision.actions.is_empty() {
            return Ok(());
        }
        let mut first_error = None;
        for action in &decision.actions {
            if let Action::Cancel { job, .. } = action {
                match look_again(world, state, job) {
                    Ok(Look::Safe) => {
                        let next = before_cancel(state.clone(), job, world.now());
                        save_if_new(world, state, next)?;
                    }
                    Ok(Look::Keep(keep)) => {
                        report.kept.push((job.file.clone(), keep));
                        continue;
                    }
                    Ok(Look::Over) => continue,
                    Err(error) => {
                        first_error = first_error.or(Some(error));
                        continue;
                    }
                }
            }
            let result = world.send(action);
            let next = after(state.clone(), action, result.is_ok(), world.now(), rules);
            report.done.push(done(action, &result));
            // One file that Tdarr refuses must not keep the others from being queued again.
            first_error = first_error.or(result.err());
            save_if_new(world, state, next)?;
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if round == ROUNDS {
            break;
        }
        tdarr = world.tdarr(state)?;
        let has_paused = matches!(decision.actions.first(), Some(Action::Pause { .. }));
        if has_paused && tdarr.node.as_ref().is_some_and(|node| !node.is_paused) {
            return Err(Error::new(
                ErrorKind::BadResponse,
                format!(
                    "Tdarr accepted the pause of {}, but the node still runs",
                    rules.node
                ),
            ));
        }
    }
    Ok(())
}

enum Look {
    Safe,
    Keep(Keep),
    /// The job has ended, or someone resumed the node.
    Over,
}

/// The last look before a cancel. The view of the round can be old by now, for example after a slow cancel of another
/// job. The file comes first, because its scan takes longer than the view.
fn look_again(world: &mut impl World, state: &GuardState, job: &Job) -> Result<Look> {
    if !world.has_library_file(&job.file)? {
        return Ok(Look::Keep(Keep::FileNotInLibrary));
    }
    let node = world.tdarr(state)?.node.filter(|node| node.is_paused);
    let now = node.and_then(|node| node.jobs.into_iter().find(|now| now.id == job.id));
    Ok(match now {
        None => Look::Over,
        Some(Job {
            keep: Some(keep), ..
        }) => Look::Keep(keep),
        Some(_) => Look::Safe,
    })
}

fn remember_blind(
    world: &mut impl World,
    state: &mut GuardState,
    tdarr: Option<&TdarrView>,
    rules: &Rules,
) {
    let next = blind(state.clone(), tdarr, world.now(), rules);
    if next != *state {
        // The error of the app matters more. The caller writes the state again, and says when that fails.
        let _ = world.save(&next);
        *state = next;
    }
}

/// The config can name another node than the one that the guard holds. Neither of them is touched then.
fn check_hold(state: &GuardState, rules: &Rules) -> Result<()> {
    match &state.hold {
        Some(hold) if hold.node != rules.node || hold.service != rules.service => Err(Error::new(
            ErrorKind::Conflict,
            format!(
                "The guard still holds the node {} of {}, and the config now names {} of {}",
                hold.node, hold.service, rules.node, rules.service
            ),
        )
        .with_hint(format!(
            "Start the old node again: mediactl encode resume --service {}",
            if rules.known_services.contains(&hold.service) {
                &hold.service
            } else {
                &rules.service
            }
        ))),
        _ => Ok(()),
    }
}

fn save_if_new(world: &mut impl World, state: &mut GuardState, next: GuardState) -> Result<()> {
    if next != *state {
        world.save(&next)?;
        *state = next;
    }
    Ok(())
}

fn done(action: &Action, result: &Result<()>) -> Done {
    let (name, file) = match action {
        Action::Pause { .. } => ("pause", None),
        Action::Resume { .. } => ("resume", None),
        Action::Cancel { job, .. } => ("cancel", Some(&job.file)),
        Action::ResetStaged { file, .. } | Action::QueueFile { file, .. } => {
            ("requeue", Some(file))
        }
    };
    Done {
        name,
        file: file.cloned(),
        changed: has_changed(result),
        error: result.as_ref().err().cloned(),
    }
}

/// Plex does not see that a file was replaced on a network disk, so it gets a refresh after new encodes.
fn refresh(
    world: &mut impl World,
    seconds: i64,
    state: &mut GuardState,
    report: &mut Report,
) -> Result<()> {
    let transcodes = world.transcode_count()?;
    let now = Time(world.now());
    let mut next = state.clone();
    let known = next.plex_refresh.get_or_insert(PlexRefresh {
        transcodes,
        at: now,
    });
    // The statistics can start again at zero, and a clock can go backwards.
    known.transcodes = known.transcodes.min(transcodes);
    known.at = known.at.min(now);
    let is_due = transcodes > known.transcodes && known.at.seconds_until(now.0) >= seconds;
    if is_due {
        // Before the request: a refresh that fails is tried again after the interval, not each minute.
        known.at = now;
    }
    save_if_new(world, state, next)?;
    if !is_due {
        return Ok(());
    }
    let results = world
        .refresh_plex()
        .unwrap_or_else(|error| vec![Err(error)]);
    let errors = results.iter().filter_map(|result| result.as_ref().err());
    let error = first_unknown_or_first(errors).cloned();
    report.done.push(Done {
        name: "refresh_plex",
        file: None,
        changed: any_changed(results.iter().map(has_changed)),
        error: error.clone(),
    });
    if let Some(error) = error {
        return Err(error);
    }
    let mut next = state.clone();
    next.plex_refresh = Some(PlexRefresh {
        transcodes,
        at: now,
    });
    next.log_action(
        now.0,
        "refreshed the Plex libraries after new encodes".into(),
    );
    save_if_new(world, state, next)
}
