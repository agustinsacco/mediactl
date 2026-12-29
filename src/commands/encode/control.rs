use serde_json::{Value, json};

use super::guard::Takeover;
use super::{Field, field};
use crate::adapters::tdarr::TdarrClient;
use crate::adapters::tdarr::encode::EncodeNode;
use crate::commands::meta::CHANGED_IF_KNOWN;
use crate::commands::{any_changed, first_unknown_or_first, has_changed, problem_text};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, line};
use crate::core::runtime::Runtime;

pub const OUTPUT: &[Field] = &[
    CHANGED_IF_KNOWN,
    field(
        "global_pause",
        "boolean|null",
        "Whether the switch for all nodes is on now. null when it could not be read after the change",
    ),
    field(
        "nodes",
        "array",
        "Each connected node, as Tdarr has it after the change: node, id, paused, changed, problem. paused and changed are null when that is not known",
    ),
    field(
        "hold_cleared",
        "boolean",
        "Whether this ended a pause that the guard had made",
    ),
];

/// Sends only what is not yet as it should be, and then looks at what Tdarr has: it says "OK" whatever it did. A node
/// that is not connected now can't be changed, so after a resume the guard must still know its pause.
pub fn run(runtime: &Runtime, service: &Service, is_pause: bool) -> Result<Outcome> {
    let tdarr = TdarrClient::new(runtime, service)?;
    let mut guard = Takeover::begin(runtime, service)?;
    let was_paused = tdarr.global_pause()?;
    let before = tdarr.encode_nodes()?;

    let is_switched = was_paused != is_pause;
    if is_switched {
        tdarr.set_global_pause(is_pause)?;
    }
    // For a pause the hold goes before the nodes: ended in between, a node just stays paused, as the person wants. For
    // a resume it goes last: ended in between, the guard still knows its pause and undoes it.
    let mut hold_cleared = false;
    if is_pause {
        hold_cleared = guard.clear_hold("encode pause")?;
    }
    let sent: Vec<Option<Result<()>>> = before
        .iter()
        .map(|node| {
            (node.is_paused != Some(is_pause)).then(|| tdarr.set_node_paused(&node.id, is_pause))
        })
        .collect();
    let (switch, nodes) = if is_switched || sent.iter().any(Option::is_some) {
        let switch = tdarr.after_change(tdarr.global_pause());
        let seen = tdarr.after_change(tdarr.encode_nodes());
        (switch, look(&before, sent, &seen, is_pause))
    } else {
        let nodes = before.iter().map(NodeState::untouched);
        (Ok(is_pause), nodes.collect())
    };
    let checked_switch = check_switch(&switch, is_pause);
    let failures: Vec<&Error> = checked_switch
        .as_ref()
        .err()
        .into_iter()
        .chain(nodes.iter().filter_map(|node| node.problem.as_ref()))
        .collect();
    if !is_pause && failures.is_empty() {
        let is_away = |held: &&str| !nodes.iter().any(|node| node.name == *held);
        if let Some(held) = guard.held_node().filter(is_away) {
            runtime.note(&format!(
                "The guard paused {held}, which is not connected now. The guard resumes it when it is back and Plex is quiet."
            ));
        } else {
            hold_cleared = guard.clear_hold("encode resume")?;
        }
    }
    let has_forgotten = !is_pause && failures.is_empty() && guard.forget_missing_files()?;
    // Before this point the damaged file must stay, or a node that is still paused would be forgotten.
    let was_put_aside = failures.is_empty() && guard.end()?;

    let switch_changed = if is_switched {
        has_changed(&checked_switch)
    } else {
        Some(false)
    };
    let changed = any_changed(
        [
            switch_changed,
            Some(hold_cleared),
            Some(has_forgotten),
            Some(was_put_aside),
        ]
        .into_iter()
        .chain(nodes.iter().map(|node| node.changed)),
    );
    let failure = first_unknown_or_first(failures).cloned();
    if let (Some(error), false) = (&failure, changed == Some(true)) {
        return Err(error.clone());
    }
    let data = json!({
        "changed": changed,
        "global_pause": switch.as_ref().ok(),
        "nodes": nodes.iter().map(NodeState::to_value).collect::<Vec<_>>(),
        "hold_cleared": hold_cleared,
    });
    let outcome = Outcome::new(data, text(is_pause, &checked_switch, &nodes));
    Ok(match failure {
        None => outcome,
        Some(_) => outcome.with_error(
            Error::new(
                ErrorKind::Partial,
                "Not everything in Tdarr is known to be as asked",
            )
            .with_hint(format!(
                "Look at it: {}. Then run the same command again.",
                tdarr.state_command()
            )),
        ),
    })
}

fn not_as_asked(problem: &str) -> Error {
    Error::new(
        ErrorKind::BadResponse,
        format!("{problem} after the command, although Tdarr gave no error"),
    )
}

fn check_switch(seen: &Result<bool>, is_pause: bool) -> Result<()> {
    match (seen, is_pause) {
        (Err(error), _) => Err(error.clone()),
        (Ok(false), true) => Err(not_as_asked("The switch for all nodes is off")),
        (Ok(true), false) => Err(not_as_asked("The switch for all nodes is on")),
        (Ok(_), _) => Ok(()),
    }
}

/// A node after the command.
struct NodeState {
    name: String,
    id: String,
    paused: Option<bool>,
    changed: Option<bool>,
    problem: Option<Error>,
}

impl NodeState {
    fn untouched(node: &EncodeNode) -> Self {
        Self {
            name: node.name.clone(),
            id: node.id.clone(),
            paused: node.is_paused,
            changed: Some(false),
            problem: None,
        }
    }

    /// `sent` is `None` when the node was as asked before. `now` is what Tdarr has after the change.
    fn after(
        before: &EncodeNode,
        sent: Option<Result<()>>,
        now: Result<&EncodeNode>,
        is_pause: bool,
    ) -> Self {
        let was_sent = sent.is_some();
        let refusal = sent.and_then(Result::err);
        let is_open = refusal
            .as_ref()
            .is_some_and(|error| error.kind == ErrorKind::UnknownOutcome);
        let node = now.as_ref().map_or(before, |now| *now);
        let paused = now.as_ref().ok().and_then(|now| now.is_paused);
        let (changed, problem) = match (paused, now) {
            // Also when the answer was lost: the node was not so before.
            (Some(paused), _) if paused == is_pause => {
                (Some(was_sent && (refusal.is_none() || is_open)), None)
            }
            (Some(_), _) => (
                if is_open { None } else { Some(false) },
                Some(refusal.unwrap_or_else(|| {
                    not_as_asked(if is_pause {
                        "The node is not paused"
                    } else {
                        "The node is paused"
                    })
                })),
            ),
            (None, now) => {
                let unread = now.err().unwrap_or_else(|| {
                    Error::new(
                        ErrorKind::UnknownOutcome,
                        "Tdarr does not tell whether the node is paused",
                    )
                });
                let is_refused = refusal.is_some() && !is_open;
                let changed = if was_sent && !is_refused {
                    None
                } else {
                    Some(false)
                };
                (changed, Some(refusal.unwrap_or(unread)))
            }
        };
        Self {
            name: node.name.clone(),
            id: node.id.clone(),
            paused,
            changed,
            problem,
        }
    }

    fn to_value(&self) -> Value {
        json!({
            "node": self.name,
            "id": self.id,
            "paused": self.paused,
            "changed": self.changed,
            "problem": self.problem.as_ref().map(Error::to_value),
        })
    }
}

/// Finds each node again, and those that connected in the meantime. After a restart of its machine a node has another ID, so then its name counts.
fn look(
    before: &[EncodeNode],
    sent: Vec<Option<Result<()>>>,
    seen: &Result<Vec<EncodeNode>>,
    is_pause: bool,
) -> Vec<NodeState> {
    let find = |node: &EncodeNode| -> Result<&EncodeNode> {
        let seen = seen.as_ref().map_err(Clone::clone)?;
        seen.iter()
            .find(|now| now.id == node.id)
            .or_else(|| seen.iter().find(|now| now.name == node.name))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NotFound,
                    "The node is not connected any more, so nobody knows whether it is paused",
                )
            })
    };
    let is_new = |now: &&EncodeNode| {
        !before
            .iter()
            .any(|node| node.id == now.id || node.name == now.name)
    };
    let new = seen.iter().flatten().filter(is_new);
    before
        .iter()
        .zip(sent)
        .map(|(node, sent)| NodeState::after(node, sent, find(node), is_pause))
        .chain(new.map(|node| NodeState::after(node, None, Ok(node), is_pause)))
        .collect()
}

fn text(is_pause: bool, switch: &Result<()>, nodes: &[NodeState]) -> String {
    let mut lines = vec![match (switch, is_pause) {
        (Ok(()), true) => {
            "paused: no new job starts, and jobs that run go on to their end".to_owned()
        }
        (Ok(()), false) => "resumed".to_owned(),
        (Err(error), _) => format!("the switch for all nodes  FAILED\n{}", problem_text(error)),
    }];
    for node in nodes {
        let state = match (&node.problem, node.changed) {
            (Some(_), None) => "NOT KNOWN",
            (Some(_), Some(_)) => "FAILED",
            (None, Some(true)) => "changed",
            (None, _) => "was so already",
        };
        lines.push(format!("  {}  {state}", line(&node.name)));
        lines.extend(node.problem.as_ref().map(problem_text));
    }
    lines.join("\n")
}
