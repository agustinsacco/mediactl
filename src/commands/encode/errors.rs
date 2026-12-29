//! `encode errors` and `encode job`: failed jobs, and why they failed.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::LazyLock;

use jiff::Timestamp;
use regex::Regex;
use serde_json::{Value, json};

use super::{Field, PROBLEM, field};
use crate::adapters::tdarr::TdarrClient;
use crate::adapters::tdarr::encode::{FileInError, JobRecord, JobRef};
use crate::commands::{left_out_text, problem, problem_text};
use crate::core::config::{EncodeCause, Service};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, app_words, line, list, shown_text};
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::time::parse_since;

pub const DEFAULT_LIMIT: usize = 20;
/// A report can have some MB, so only a few are read at the same time.
const REPORTS_AT_ONCE: usize = 4;
const MOST_REPORT_LINES: usize = 40;
const MOST_LINE_CHARACTERS: usize = 260;

pub const ITEM: &[Field] = &[
    field(
        "id",
        "string|null",
        "The job, for `encode job`. null when Tdarr has no report of it",
    ),
    field("file", "string", "The file in the library"),
    field(
        "status",
        "string",
        "Tdarr's own word, such as Transcode error",
    ),
    field(
        "at",
        "string|null",
        "When the job started. For a file without a job: when it was last tried",
    ),
    field("node", "string|null", "The node that ran the job"),
    field(
        "file_in_error",
        "boolean|null",
        "Whether the file is still in error. null for a health check",
    ),
    field(
        "cause",
        "string|null",
        "One line. null when no rule knows it: read the report",
    ),
    PROBLEM,
];

pub const JOB_OUTPUT: &[Field] = &[
    field("id", "string", "The job"),
    field(
        "file",
        "string|null",
        "The file in the library. null when Tdarr has no list of jobs, or the job is not in it",
    ),
    field("status", "string|null", "Tdarr's own word. null like file"),
    field("started_at", "string|null", "When it started"),
    field(
        "ended_at",
        "string|null",
        "null while it runs, or when Tdarr does not tell it",
    ),
    field("node", "string|null", "The node that ran it"),
    field(
        "cause",
        "string|null",
        "One line. null when no rule knows it",
    ),
    field(
        "report",
        "string",
        "The report, or the lines of it that matter",
    ),
    field(
        "truncated",
        "boolean",
        "Whether the report has more lines. --full shows them",
    ),
];

/// A failed encode, for `encode errors` and for `errors`.
#[derive(Debug, Clone)]
pub struct FailedEncode {
    pub id: Option<String>,
    pub file: String,
    pub status: String,
    pub at: Option<Timestamp>,
    pub node: Option<String>,
    pub is_file_in_error: Option<bool>,
    /// `Ok(None)`: no rule knows the cause.
    pub cause: Result<Option<String>>,
}

const CANCELLED: &str = "cancelled by a person or the guard";

impl FailedEncode {
    /// The guard cancels encodes while Plex needs the machine, and queues them again. That is no failure.
    pub fn was_only_cancelled(&self) -> bool {
        self.is_file_in_error == Some(false) && self.cause == Ok(Some(CANCELLED.to_owned()))
    }
}

/// The failed encodes since a time, at most `limit` of them, and how many there are. Files that still are in error
/// come first, then the newest.
pub fn failed_since(
    runtime: &Runtime,
    service: &Service,
    since: Timestamp,
    limit: usize,
) -> Result<(Vec<FailedEncode>, usize)> {
    failures(runtime, service, since, Some(since), limit)
}

/// `files_since` is for files that still are in error. `None` is all of them.
fn failures(
    runtime: &Runtime,
    service: &Service,
    since: Timestamp,
    files_since: Option<Timestamp>,
    limit: usize,
) -> Result<(Vec<FailedEncode>, usize)> {
    let tdarr = TdarrClient::new(runtime, service)?;
    let jobs = tdarr.failed_jobs(since)?;
    let files = tdarr.files_in_error()?;
    let mut found = merge(jobs, &files, files_since);
    let total = found.len();
    found.truncate(limit);
    let causes = &runtime.config()?.encode_causes;
    let failed = found
        .chunks(REPORTS_AT_ONCE)
        .flat_map(|some| in_parallel(some, |found| with_cause(&tdarr, runtime, found, causes)))
        .collect();
    Ok((failed, total))
}

struct Found {
    job: Option<JobRef>,
    footprint_id: Option<String>,
    /// What a new Tdarr says about the file.
    reason: Option<String>,
    failed: FailedEncode,
}

/// One entry for each failed job, and one for each file in error that has none: an old Tdarr has no list of jobs.
fn merge(jobs: Vec<JobRecord>, files: &[FileInError], since: Option<Timestamp>) -> Vec<Found> {
    // A failed health check says nothing about the encode that left the file in error.
    let transcodes = jobs.iter().filter(|job| job.reference.kind == "transcode");
    let known: BTreeSet<&str> = transcodes.map(|job| job.file.as_str()).collect();
    let mut without_job: Vec<Found> = Vec::new();
    for file in files {
        let is_old = file.at.is_some_and(|time| Some(time) < since);
        if !known.contains(file.file.as_str()) && !is_old {
            without_job.push(Found {
                job: None,
                footprint_id: file.footprint_id.clone(),
                reason: file.reason.clone(),
                failed: FailedEncode {
                    id: None,
                    file: file.file.clone(),
                    status: file.status.clone(),
                    at: file.at,
                    node: None,
                    is_file_in_error: Some(true),
                    cause: Ok(None),
                },
            });
        }
    }
    let mut seen = BTreeSet::new();
    let with_job = jobs.into_iter().map(|job| {
        let is_health_check = job.reference.kind != "transcode";
        let file = files.iter().find(|file| file.file == job.file);
        // The words on the file belong to its newest job.
        let is_newest = !is_health_check && seen.insert(job.file.clone());
        Found {
            footprint_id: None,
            reason: file
                .filter(|_| is_newest)
                .and_then(|file| file.reason.clone()),
            failed: FailedEncode {
                id: Some(job.reference.job_id.clone()),
                file: job.file,
                status: job.status,
                at: job.started_at,
                node: job.node,
                is_file_in_error: (!is_health_check).then_some(file.is_some()),
                cause: Ok(None),
            },
            job: Some(job.reference),
        }
    });
    let mut all: Vec<Found> = with_job.collect();
    all.append(&mut without_job);
    all.sort_by_key(|found| {
        let is_fixed = found.failed.is_file_in_error != Some(true);
        (is_fixed, std::cmp::Reverse(found.failed.at))
    });
    all
}

fn with_cause(
    tdarr: &TdarrClient,
    runtime: &Runtime,
    found: &Found,
    causes: &[EncodeCause],
) -> FailedEncode {
    let mut failed = found.failed.clone();
    let report = (|| {
        let job = match (&found.job, &found.footprint_id) {
            (Some(job), _) => Some(job.clone()),
            (None, Some(footprint)) => {
                // A health check of the same file also has a report.
                let mut reports = tdarr.reports_of(footprint)?.into_iter();
                reports
                    .find(|(job, _)| job.kind == "transcode")
                    .map(|(job, _)| job)
            }
            (None, None) => None,
        };
        let Some(job) = job else { return Ok(None) };
        if failed.id.is_none() {
            failed.id = Some(job.id_with_footprint());
        }
        tdarr.report_text(&job)
    })();
    let reason = found
        .reason
        .as_deref()
        .map(|text| app_words(text, &runtime.redactor));
    failed.cause = report.map(|text| {
        text.and_then(|text| cause(&text, &failed.file, causes))
            .or_else(|| reason.as_deref().and_then(|text| cause(text, "", causes)))
            .or(reason)
    });
    failed
}

pub fn run(runtime: &Runtime, service: &Service, since: &str, limit: usize) -> Result<Outcome> {
    let since = parse_since(since, runtime.now(), &runtime.time_zone)?;
    let (failed, total) = failures(runtime, service, since, None, limit)?;
    let text = if failed.is_empty() {
        "no failed encodes".to_owned()
    } else {
        let items: Vec<String> = failed.iter().map(item_text).collect();
        items.join("\n") + &left_out_text(failed.len(), total)
    };
    Ok(Outcome::new(
        list(failed.iter().map(item).collect(), total),
        text,
    ))
}

fn item(failed: &FailedEncode) -> Value {
    json!({
        "id": failed.id,
        "file": failed.file,
        "status": failed.status,
        "at": failed.at.map(|time| time.to_string()),
        "node": failed.node,
        "file_in_error": failed.is_file_in_error,
        "cause": failed.cause.as_ref().ok().and_then(Option::as_deref),
        "problem": problem(&failed.cause),
    })
}

fn item_text(failed: &FailedEncode) -> String {
    let state = match failed.is_file_in_error {
        Some(true) => "still in error",
        Some(false) => "no longer in error",
        None => "health check",
    };
    let cause = match &failed.cause {
        Ok(Some(cause)) => cause.as_str(),
        Ok(None) => "unknown cause",
        Err(_) => "report not read",
    };
    let time = failed.at.map(|time| time.to_string());
    let parts = [
        time.as_deref().unwrap_or("?"),
        failed.id.as_deref().unwrap_or("-"),
        state,
        cause,
        &failed.file,
    ];
    let text = parts.map(line).join("  ");
    match &failed.cause {
        Err(error) => format!("{text}\n{}", problem_text(error)),
        Ok(_) => text,
    }
}

/// `id` is the ID of a job, or `<footprint>/<job>`, which also works without Tdarr's list of jobs. It travels in a JSON body.
pub fn show_job(
    tdarr: &TdarrClient,
    runtime: &Runtime,
    id: &str,
    is_full: bool,
) -> Result<Outcome> {
    // The report has all settings of the library and the output of plugins.
    runtime.hide_all_secrets()?;
    let not_found = |what: &str| {
        Error::new(
            ErrorKind::NotFound,
            format!("Tdarr has no {what} with this ID"),
        )
        .with_hint("The IDs are in: mediactl encode errors")
    };
    let (job, record, started_at) = if let Some((footprint, id)) = id.split_once('/') {
        let reports = tdarr.reports_of(footprint)?;
        let found = reports.into_iter().find(|(job, _)| job.job_id == id);
        let (job, start) = found.ok_or_else(|| not_found("report"))?;
        (job, tdarr.job(id)?, start)
    } else {
        let record = tdarr.job(id)?.ok_or_else(|| not_found("job"))?;
        (
            record.reference.clone(),
            Some(record.clone()),
            record.started_at,
        )
    };
    let text = tdarr
        .report_text(&job)?
        .ok_or_else(|| not_found("report of a job"))?;
    let file = record.as_ref().map(|record| record.file.as_str());
    let cause = cause(
        &text,
        file.unwrap_or_default(),
        &runtime.config()?.encode_causes,
    );
    let (report, truncated) = if is_full {
        (text, false)
    } else {
        important_lines(&shown_text(&text, &runtime.redactor))
    };
    let data = json!({
        "id": id,
        "file": file,
        "status": record.as_ref().map(|record| &record.status),
        "started_at": started_at.map(|time| time.to_string()),
        "ended_at": record.as_ref().and_then(|record| record.ended_at).map(|time| time.to_string()),
        "node": record.as_ref().and_then(|record| record.node.as_deref()),
        "cause": cause,
        "report": report,
        "truncated": truncated,
    });
    let more = if truncated {
        "\n(more with --full)"
    } else {
        ""
    };
    let shown_cause = line(cause.as_deref().unwrap_or("unknown"));
    Ok(Outcome::new(
        data,
        format!("cause: {shown_cause}\n{report}{more}"),
    ))
}

/// The newest lines about steps, errors and the end. The report also holds all settings as JSON, which only hide them.
/// Its secrets must be hidden already, because long lines are cut.
fn important_lines(report: &str) -> (String, bool) {
    static WORDS: LazyLock<Regex> = LazyLock::new(|| {
        // Invariant: the pattern is a constant, and a test uses it.
        Regex::new(
            r"(?i)step w|error|cancel|denied|no space|unknown encoder|verdict|\bfail|not found|alert",
        )
        .expect("a constant pattern compiles")
    });
    let all = report.lines().count();
    let matching: Vec<&str> = report
        .lines()
        .filter(|text| {
            WORDS.is_match(text) && !text.contains("JSONString:") && !text.contains(":{\"")
        })
        .collect();
    let first = matching.len().saturating_sub(MOST_REPORT_LINES);
    let shown: Vec<String> = matching[first..]
        .iter()
        .map(|text| text.chars().take(MOST_LINE_CHARACTERS).collect())
        .collect();
    let is_cut = shown.len() < all || shown.iter().zip(&matching[first..]).any(|(a, b)| a != b);
    (shown.join("\n"), is_cut)
}

/// The cause in one line. The rules of the user come first. A film can be called "Permission Denied", so the name of
/// the file does not count.
fn cause(report: &str, file: &str, causes: &[EncodeCause]) -> Option<String> {
    static RULES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            (r"(?i)cancelled worker|cancelled by user|worker (was )?cancelled|verdict: transcodeCancelled", CANCELLED),
            (r"(?i)\bEACCES\b|permission denied", "permission denied"),
            (r"(?i)\bENOSPC\b|no space left on device", "no space left"),
            (
                r"(?i)unknown encoder|encoder not (found|available)|cannot load (nvcuda|libcuda|libnvidia)|no (nvenc )?capable devices found|error initializing an? \w*mfx|failed to initiali[sz]e va|no va display found",
                "encoder not available on this node",
            ),
            (r"(?i)verdict: healthcheckError|\bhealth check (failed|error)", "health check failed"),
        ]
        .into_iter()
        // Invariant: the patterns are constants, and a test uses each.
        .map(|(pattern, cause)| (Regex::new(pattern).expect("a constant pattern compiles"), cause))
        .collect()
    });
    let find = |text: &str| {
        let own = causes.iter().find(|rule| rule.pattern.is_match(text));
        own.map(|rule| line(&rule.cause)).or_else(|| {
            let rule = RULES.iter().find(|(pattern, _)| pattern.is_match(text));
            rule.map(|(_, cause)| (*cause).to_owned())
        })
    };
    let name = Path::new(file).file_stem().and_then(|name| name.to_str());
    match name {
        Some(name) if find(name).is_some() => find(&report.replace(name, "")),
        _ => find(report),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_rules_name_the_cause() {
        for (report, expected) in [
            (
                "x\nCancelled worker\nPermission denied",
                Some("cancelled by a person or the guard"),
            ),
            (
                "Item was cancelled by user.",
                Some("cancelled by a person or the guard"),
            ),
            ("Error: EACCES: open '/m/a'", Some("permission denied")),
            (
                "av_interleaved_write_frame(): No space left on device",
                Some("no space left"),
            ),
            (
                "Unknown encoder 'hevc_qsv'",
                Some("encoder not available on this node"),
            ),
            (
                "Transcode command failed (Encoder not available)",
                Some("encoder not available on this node"),
            ),
            (
                "updated server with verdict: healthcheckError",
                Some("health check failed"),
            ),
            ("updated server with verdict: transcodeError", None),
        ] {
            assert_eq!(
                cause(report, "/m/a.mkv", &[]).as_deref(),
                expected,
                "{report}"
            );
        }
    }

    #[test]
    fn the_name_of_the_file_is_not_a_cause() {
        let file = "/films/Permission Denied (2010).mkv";
        let report = format!("Error encountered when processing {file}");
        assert_eq!(cause(&report, file, &[]), None);
        assert_eq!(
            cause(&format!("{report}\nENOSPC"), file, &[]).as_deref(),
            Some("no space left")
        );
    }

    #[test]
    fn the_rules_of_the_user_come_first() {
        let own = EncodeCause {
            pattern: Regex::new("only [0-9]+% smaller").unwrap(),
            cause: "not small enough".into(),
        };
        let report = "Cancelled worker: only 12% smaller";
        assert_eq!(
            cause(report, "", &[own]).as_deref(),
            Some("not small enough")
        );
    }

    #[test]
    fn a_short_report_keeps_the_newest_lines_that_matter() {
        let many: Vec<String> = (0..100)
            .map(|number| format!("Error {number}\nnoise"))
            .collect();
        let many = many.join("\n");
        let (text, is_cut) = important_lines(&many);
        assert!(is_cut);
        assert_eq!(text.lines().count(), MOST_REPORT_LINES);
        assert!(text.starts_with("Error 60\n") && text.ends_with("Error 99"));
        let (text, is_cut) = important_lines("a:{\"librarySettings\":\"error\"}\nStep W10");
        assert_eq!((text.as_str(), is_cut), ("Step W10", true));
        assert_eq!(important_lines("Error"), ("Error".to_owned(), false));
    }
}
