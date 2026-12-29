//! From Tdarr's list of nodes to the one node of the guard and its transcodes, without any I/O.

use super::step::{Job, Keep, NodeView};
use crate::adapters::tdarr::encode::{EncodeNode, Staged, Worker};
use crate::core::error::{Error, ErrorKind, Result};

/// The node with this name. `None` when it is not connected.
pub fn our_node(nodes: Vec<EncodeNode>, name: &str) -> Result<Option<EncodeNode>> {
    let mut ours: Vec<EncodeNode> = nodes.into_iter().filter(|node| node.name == name).collect();
    if ours.len() > 1 {
        return Err(Error::new(
            ErrorKind::Conflict,
            format!("Tdarr has more than one node with the name {name}"),
        )
        .with_hint("Give each node its own name. The guard changed nothing."));
    }
    Ok(ours.pop())
}

pub fn has_transcodes(node: &EncodeNode) -> bool {
    transcodes(node).next().is_some()
}

pub fn node_view(node: EncodeNode, staged: &[Staged]) -> Result<NodeView> {
    let is_paused = node.is_paused.ok_or_else(|| {
        Error::new(
            ErrorKind::BadResponse,
            format!(
                "Tdarr did not tell whether the node {} is paused",
                node.name
            ),
        )
    })?;
    // The guard would leave out their jobs, and nobody would know.
    if let Some(unread) = node.unread() {
        return Err(Error::new(
            ErrorKind::BadResponse,
            format!("The node {} has {unread}", node.name),
        ));
    }
    Ok(NodeView {
        jobs: transcodes(&node)
            .filter_map(|(worker, id)| job(worker, id, staged))
            .collect(),
        id: node.id,
        is_paused,
    })
}

/// Health checks are short and change no file, so the guard lets them end.
fn transcodes(node: &EncodeNode) -> impl Iterator<Item = (&Worker, &str)> {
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
        keep: Keep::of(
            item.is_some_and(|item| item.is_encoding),
            worker.seconds_left(),
        ),
    })
}
