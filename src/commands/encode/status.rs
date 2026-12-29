use serde_json::{Value, json};

use super::{Field, field, guard};
use crate::adapters::tdarr::TdarrClient;
use crate::adapters::tdarr::encode::{
    EncodeNode, JobRecord, JobRef, Library, LibraryStats, QUEUED, Worker,
};
use crate::commands::{problem, problem_text};
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::output::{Outcome, columns, human_bytes, line};
use crate::core::runtime::Runtime;

const LATEST_FAILED: usize = 5;

pub const OUTPUT: &[Field] = &[
    field(
        "global_pause",
        "boolean",
        "Whether the switch for all nodes is on. Then nothing starts",
    ),
    field(
        "nodes",
        "array",
        "Each connected node: node, id, paused (null when Tdarr does not tell), and workers with worker, type, file, job (for `encode job`, once Tdarr has its report), progress (0 to 1), fps, eta (Tdarr's own text, not a duration), and unread_workers (how many are not in workers, because they can't be read)",
    ),
    field(
        "libraries",
        "array",
        "Each library: library, id, processing, files, queued, transcoded, not_required, errors, saved_bytes (negative when the new files are larger)",
    ),
    field(
        "saved_bytes",
        "integer",
        "The space saved in all libraries. It can be negative",
    ),
    field(
        "failed",
        "array",
        "The latest failed jobs: id, file, status, at",
    ),
    field(
        "failed_total",
        "integer",
        "All failed jobs that Tdarr remembers",
    ),
    field(
        "guard",
        "object",
        "hold (null, or node, reason, since, is_confirmed), last_busy_at (also a pass that held the node and could not see counts as busy), requeue_pending, missing_files (not in the library any more after the guard cancelled their encode), and problem when its state can't be read",
    ),
];

pub fn run(runtime: &Runtime, service: &Service) -> Result<Outcome> {
    let tdarr = TdarrClient::new(runtime, service)?;
    let global_pause = tdarr.global_pause()?;
    let nodes = tdarr.encode_nodes()?;
    let libraries = tdarr.libraries()?;
    let stats = tdarr.library_stats(&libraries)?;
    let (failed, failed_total) = tdarr.latest_failed_jobs(LATEST_FAILED)?;
    let guard = guard::status(runtime, service);

    let saved = stats
        .iter()
        .fold(0_i64, |sum, item| sum.saturating_add(item.saved_bytes));
    let known = guard.as_ref().ok();
    let known_guard = |key: &str| known.map_or(Value::Null, |guard| guard[key].clone());
    let data = json!({
        "global_pause": global_pause,
        "nodes": nodes.iter().map(node_value).collect::<Vec<_>>(),
        "libraries": libraries.iter().zip(&stats).map(library_value).collect::<Vec<_>>(),
        "saved_bytes": saved,
        "failed": failed.iter().map(failed_value).collect::<Vec<_>>(),
        "failed_total": failed_total,
        "guard": {
            "hold": known_guard("hold"),
            "last_busy_at": known_guard("last_busy_at"),
            "requeue_pending": known_guard("requeue_pending"),
            "missing_files": known_guard("missing_files"),
            "problem": problem(&guard),
        },
    });

    let mut lines = Vec::new();
    if global_pause {
        lines.push("all nodes are paused, nothing starts".to_owned());
    }
    match &guard {
        Ok(guard) if !guard["hold"].is_null() => {
            let hold = &guard["hold"];
            let text = |key: &str| line(hold[key].as_str().unwrap_or_default());
            lines.push(format!(
                "the guard holds {}: {}, since {}",
                text("node"),
                text("reason"),
                text("since")
            ));
        }
        Ok(_) => {}
        Err(error) => lines.push(problem_text(error)),
    }
    for file in known_guard("missing_files")
        .as_array()
        .into_iter()
        .flatten()
    {
        let file = line(file.as_str().unwrap_or_default());
        lines.push(format!(
            "NOT IN THE LIBRARY since the guard cancelled its encode: {file}"
        ));
    }
    lines.extend(nodes.iter().map(node_text));
    if nodes.is_empty() {
        lines.push("no nodes are connected".into());
    }
    if !libraries.is_empty() {
        let rows: Vec<Vec<String>> = libraries.iter().zip(&stats).map(library_row).collect();
        lines.push(columns(&rows));
        lines.push(format!("saved in total: {}", signed_bytes(saved)));
    }
    if failed_total > 0 {
        lines.push(format!("failed jobs: {failed_total}, the latest:"));
        let rows: Vec<Vec<String>> = failed.iter().map(failed_row).collect();
        lines.push(columns(&rows));
    }
    Ok(Outcome::new(data, lines.join("\n")))
}

fn node_value(node: &EncodeNode) -> Value {
    json!({
        "node": node.name,
        "id": node.id,
        "paused": node.is_paused,
        "workers": node.workers.iter().map(worker_value).collect::<Vec<_>>(),
        "unread_workers": node.unread_workers,
    })
}

fn worker_value(worker: &Worker) -> Value {
    json!({
        "worker": worker.id,
        "type": worker.kind,
        "file": worker.original_file.as_ref().or(worker.file.as_ref()),
        "job": worker.job.as_ref().map(JobRef::id_with_footprint),
        "progress": worker.progress,
        "fps": worker.fps,
        "eta": worker.eta,
    })
}

fn node_text(node: &EncodeNode) -> String {
    let state = match node.is_paused {
        Some(true) => "paused",
        Some(false) => "running",
        None => "not known",
    };
    let mut lines = vec![format!(
        "{}  {state}  workers={}",
        line(&node.name),
        node.workers.len()
    )];
    lines.extend(node.unread().map(|unread| format!("  ! {unread}")));
    for worker in &node.workers {
        let percent = worker
            .progress
            .map_or_else(|| "?".to_owned(), |part| format!("{:.0}%", part * 100.0));
        let file = worker.original_file.as_ref().or(worker.file.as_ref());
        let file = file.map_or("", String::as_str);
        lines.push(format!(
            "  {percent}  {}  {}",
            line(&worker.kind),
            line(file)
        ));
    }
    lines.join("\n")
}

fn library_value((library, stats): (&Library, &LibraryStats)) -> Value {
    let of = |status: &str| stats.by_status.get(status).copied().unwrap_or(0);
    json!({
        "library": library.name,
        "id": library.id,
        "processing": library.is_processed,
        "files": stats.files,
        "queued": of(QUEUED),
        "transcoded": of("Transcode success"),
        "not_required": of("Not required"),
        "errors": of("Transcode error"),
        "saved_bytes": stats.saved_bytes,
    })
}

fn library_row((library, stats): (&Library, &LibraryStats)) -> Vec<String> {
    let of = |status: &str| stats.by_status.get(status).copied().unwrap_or(0);
    let processing = if library.is_processed { "on" } else { "off" };
    vec![
        library.name.clone(),
        format!("processing={processing}"),
        format!("files={}", stats.files),
        format!("queued={}", of(QUEUED)),
        format!("transcoded={}", of("Transcode success")),
        format!("not_required={}", of("Not required")),
        format!("errors={}", of("Transcode error")),
        format!("saved={}", signed_bytes(stats.saved_bytes)),
    ]
}

fn signed_bytes(bytes: i64) -> String {
    let sign = if bytes < 0 { "-" } else { "" };
    format!("{sign}{}", human_bytes(bytes.unsigned_abs()))
}

fn failed_value(job: &JobRecord) -> Value {
    json!({
        "id": job.reference.job_id,
        "file": job.file,
        "status": job.status,
        "at": job.started_at.map(|time| time.to_string()),
    })
}

fn failed_row(job: &JobRecord) -> Vec<String> {
    let time = job.started_at.map(|time| time.to_string());
    vec![
        format!("  {}", time.unwrap_or_default()),
        job.reference.job_id.clone(),
        job.status.clone(),
        job.file.clone(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loss_of_space_has_a_minus() {
        assert_eq!(signed_bytes(1500), "1.5kB");
        assert_eq!(signed_bytes(-1500), "-1.5kB");
        assert_eq!(signed_bytes(i64::MIN), "-9223.3PB");
    }
}
