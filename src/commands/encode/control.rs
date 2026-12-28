use serde_json::{Value, json};

use super::guard::Takeover;
use super::{CHANGED, Field, field};
use crate::adapters::tdarr::TdarrClient;
use crate::adapters::tdarr::encode::EncodeNode;
use crate::commands::{problem, problem_text};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, line};
use crate::core::runtime::Runtime;

pub const OUTPUT: &[Field] = &[
    CHANGED,
    field(
        "global_pause",
        "boolean",
        "Whether the switch for all nodes is on now",
    ),
    field(
        "nodes",
        "array",
        "Each connected node: node, id, paused, changed, problem",
    ),
    field(
        "hold_cleared",
        "boolean",
        "Whether this ended a pause that the guard had made",
    ),
];

/// Sends only what is not yet as it should be. A node that is not connected now can't be changed, so after a resume the
/// guard must still know its pause.
pub fn run(runtime: &Runtime, service: &Service, is_pause: bool) -> Result<Outcome> {
    let tdarr = TdarrClient::new(runtime, service)?;
    let mut guard = Takeover::begin(runtime, service)?;
    let was_paused = tdarr.global_pause()?;
    let nodes = tdarr.encode_nodes()?;

    if was_paused != is_pause {
        tdarr.set_global_pause(is_pause)?;
    }
    // For a pause the hold goes before the nodes: ended in between, a node just stays paused, as the person wants. For
    // a resume it goes last: ended in between, the guard still knows its pause and undoes it.
    let mut hold_cleared = false;
    if is_pause {
        hold_cleared = guard.clear_hold("encode pause")?;
    }
    let results: Vec<Result<bool>> = nodes
        .iter()
        .map(|node| {
            if node.is_paused == Some(is_pause) {
                return Ok(false);
            }
            tdarr.set_node_paused(&node.id, is_pause).map(|()| true)
        })
        .collect();
    let has_failed = results.iter().any(Result::is_err);
    if !is_pause && !has_failed {
        let is_away = |held: &&str| !nodes.iter().any(|node| node.name == *held);
        if let Some(held) = guard.held_node().filter(is_away) {
            runtime.note(&format!(
                "The guard paused {held}, which is not connected now. The guard resumes it when it is back and Plex is quiet."
            ));
        } else {
            hold_cleared = guard.clear_hold("encode resume")?;
        }
    }
    // Before this point the damaged file must stay, or a node that is still paused would be forgotten.
    let was_put_aside = !has_failed && guard.end()?;

    let changed = was_paused != is_pause || results.contains(&Ok(true));
    let items: Vec<Value> = nodes
        .iter()
        .zip(&results)
        .map(|(node, result)| node_value(node, result, is_pause))
        .collect();
    let data = json!({
        "changed": changed || hold_cleared || was_put_aside,
        "global_pause": is_pause,
        "nodes": items,
        "hold_cleared": hold_cleared,
    });
    let outcome = Outcome::new(data, text(is_pause, &nodes, &results));
    match results.into_iter().find_map(Result::err) {
        None => Ok(outcome),
        Some(error) if !changed && !hold_cleared => Err(error),
        Some(_) => Ok(outcome.with_error(
            Error::new(ErrorKind::Partial, "Not every node could be changed")
                .with_hint("Run the same command again."),
        )),
    }
}

fn node_value(node: &EncodeNode, result: &Result<bool>, is_pause: bool) -> Value {
    let is_changed = *result == Ok(true);
    json!({
        "node": node.name,
        "id": node.id,
        "paused": if is_changed { Some(is_pause) } else { node.is_paused },
        "changed": is_changed,
        "problem": problem(result),
    })
}

fn text(is_pause: bool, nodes: &[EncodeNode], results: &[Result<bool>]) -> String {
    let mut lines = vec![if is_pause {
        "paused: no new job starts, and jobs that run go on to their end".to_owned()
    } else {
        "resumed".to_owned()
    }];
    for (node, result) in nodes.iter().zip(results) {
        let state = match result {
            Ok(true) => "changed",
            Ok(false) => "was so already",
            Err(_) => "FAILED",
        };
        lines.push(format!("  {}  {state}", line(&node.name)));
        lines.extend(result.as_ref().err().map(problem_text));
    }
    lines.join("\n")
}
