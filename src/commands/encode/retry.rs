//! `encode retry`: queues a file again whose encode failed.

use serde_json::json;

use super::{Field, field};
use crate::adapters::tdarr::TdarrClient;
use crate::adapters::tdarr::encode::is_failed_status;
use crate::commands::meta::CHANGED;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, line};

pub const OUTPUT: &[Field] = &[
    CHANGED,
    field("file", "string", "The file in the library"),
    field(
        "status_before",
        "string",
        "Tdarr's own word for the file before, such as Transcode error",
    ),
    field(
        "status",
        "string|null",
        "The same after the change: Queued, also while a worker has it already. null when Tdarr does not tell it",
    ),
    field(
        "staged_item_removed",
        "boolean",
        "Whether an old item in the staging section blocked the file, and was removed",
    ),
];

/// Tdarr starts a file only when its record says so and no old item of it is in the staging section.
pub fn run(tdarr: &TdarrClient, item: &str) -> Result<Outcome> {
    let not_found = || {
        Error::new(
            ErrorKind::NotFound,
            "Tdarr has no failed encode with this ID, and no such file",
        )
        .with_hint("The IDs and files are in: mediactl encode errors")
    };
    let file = file_of(tdarr, item)?.ok_or_else(not_found)?;
    let before = tdarr.file_status(&file)?.ok_or_else(not_found)?;
    if !is_failed_status(&before) {
        return Err(refused(format!(
            "{file} is not in error. Tdarr says: {before}"
        )));
    }
    let workers = tdarr
        .encode_nodes()?
        .into_iter()
        .flat_map(|node| node.workers);
    let mut files = workers.flat_map(|worker| [worker.file, worker.original_file]);
    let old = tdarr
        .staged()?
        .into_iter()
        .find(|staged| staged.file == file);
    let is_over = |status: &str| matches!(status, "transcodeError" | "transcodeCancelled");
    if files.any(|working_on| working_on.as_ref() == Some(&file))
        || old.as_ref().is_some_and(|old| !is_over(&old.status))
    {
        return Err(refused(format!("Tdarr still works on {file}")));
    }
    if !tdarr.has_library_file(&file)? {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("{file} is not in the library, or Tdarr can't read it, so another encode would fail too"),
        )
        .with_hint("Bring the file back to this path, or let Tdarr scan the library again."));
    }

    if let Some(old) = &old {
        tdarr.reset_staged(&old.item)?;
    }
    tdarr.queue_file(&file).map_err(|error| match &old {
        // Else an "unreachable" would say that nothing was sent.
        Some(_) if error.kind != ErrorKind::UnknownOutcome => Error::new(
            ErrorKind::UnknownOutcome,
            format!(
                "The old item in the staging section was removed, but the file is not known to be queued: {}",
                error.message
            ),
        )
        .with_hint("Look before you try again: mediactl encode errors"),
        _ => error,
    })?;
    let status = tdarr.after_change(tdarr.file_status(&file))?;
    if status.as_deref().is_some_and(is_failed_status) {
        return Err(Error::new(
            ErrorKind::BadResponse,
            format!("Tdarr accepted the change, but {file} is still in error"),
        )
        .with_hint("Look at it: mediactl encode errors"));
    }
    let text = format!(
        "queued again: {}\nTdarr starts it when a node has a free worker",
        line(&file)
    );
    Ok(Outcome::new(
        json!({
            "changed": true,
            "file": file,
            "status_before": before,
            "status": status,
            "staged_item_removed": old.is_some(),
        }),
        text,
    ))
}

fn refused(message: String) -> Error {
    Error::new(ErrorKind::Conflict, message).with_hint("Look at it: mediactl encode status")
}

/// `item` is a file, a job, or `<footprint>/<job>`: what `encode errors` gives.
fn file_of(tdarr: &TdarrClient, item: &str) -> Result<Option<String>> {
    if tdarr.file_status(item)?.is_some() {
        return Ok(Some(item.to_owned()));
    }
    let health_check = || {
        Err(refused(
            "This job is a health check, and only an encode can be queued again".to_owned(),
        ))
    };
    if let Some((footprint, id)) = item.split_once('/')
        && !footprint.is_empty()
    {
        let reports = tdarr.reports_of(footprint)?;
        let Some((job, _)) = reports.into_iter().find(|(job, _)| job.job_id == id) else {
            return Ok(None);
        };
        if job.kind != "transcode" {
            return health_check();
        }
        let files = tdarr.files_in_error()?.into_iter();
        let mut files = files.filter(|file| file.footprint_id.as_deref() == Some(footprint));
        // Two files with one footprint: nobody knows which one is meant.
        return Ok(match (files.next(), files.next()) {
            (Some(file), None) => Some(file.file),
            _ => None,
        });
    }
    match tdarr.job(item)? {
        Some(job) if job.reference.kind != "transcode" => health_check(),
        job => Ok(job.map(|job| job.file)),
    }
}
