//! The logs of the apps and of other programs: where they come from, what a line says, and which lines count.

mod group;
mod line;
mod reader;
mod source;
mod zone;

pub use group::ErrorGroup;
pub use line::{Level, clean};
pub use reader::LogLine;
pub use source::{Coverage, Target, append_tail, last_lines, read, read_plex};
pub use zone::ZoneSource;

use jiff::Timestamp;

use crate::adapters::arr::ArrClient;
use crate::core::config::{Config, Service};
use crate::core::error::{Error, Result};
use crate::core::runtime::Runtime;

/// The warnings and errors of one log, for the command `errors`.
#[derive(Debug, Clone)]
pub struct ErrorReport {
    pub name: String,
    /// The most frequent first. Empty also when `problem` is set.
    pub groups: Vec<ErrorGroup>,
    /// `None` when the log could not be read.
    pub coverage: Option<Coverage>,
    /// Why the log could not be read. Then nothing is known about its errors.
    pub problem: Option<Error>,
}

/// Groups the warnings and errors of a service or a source since a time.
///
/// Radarr and Sonarr are read from the table in their database, which has its times in UTC, unless the config names
/// another log source.
pub fn errors_since(runtime: &Runtime, target: &Target<'_>, since: Timestamp) -> ErrorReport {
    let result = runtime.config().and_then(|config| match target.arr_api() {
        Some(service) => arr_errors(runtime, config, service, since),
        None => read_errors(runtime, config, target, since),
    });
    let (found, problem) = match result {
        Ok(found) => (Some(found), None),
        Err(error) => (None, Some(error)),
    };
    let (groups, coverage) = found.unzip();
    ErrorReport {
        name: target.name.to_owned(),
        groups: groups.unwrap_or_default(),
        coverage,
        problem,
    }
}

fn read_errors(
    runtime: &Runtime,
    config: &Config,
    target: &Target<'_>,
    since: Timestamp,
) -> Result<(Vec<ErrorGroup>, Coverage)> {
    let mut groups = group::Groups::new(target.app());
    let coverage = read(runtime, target, since, &mut |line| {
        if is_problem(config, target, &line) {
            groups.add(&line);
        }
    })?;
    Ok((groups.sorted(), coverage))
}

fn arr_errors(
    runtime: &Runtime,
    config: &Config,
    service: &Service,
    since: Timestamp,
) -> Result<(Vec<ErrorGroup>, Coverage)> {
    runtime.hide_all_secrets()?;
    let client = ArrClient::new(runtime, service)?;
    let target = Target::of_service(service);
    let mut groups = group::Groups::new(Some(service.app));
    let warnings = client.logged_warnings(since)?;
    let oldest_read = warnings.records.last().map(|record| record.time);
    for record in warnings.records {
        let text = format!("{}: {}", record.logger, record.message);
        let line = LogLine {
            time: Some(record.time),
            order: record.time,
            level: Level::parse(&record.level),
            text: runtime
                .redactor
                .text(&line::clean(text.replace('\n', " ").as_bytes())),
            is_cut: false,
        };
        if is_problem(config, &target, &line) {
            groups.count(
                line.level.unwrap_or(Level::Error),
                &line.text,
                Some(record.time),
            );
        }
    }
    // Warnings that were not read are like a log that starts later: nobody counted them.
    let (oldest, reaches_since) = if warnings.is_complete {
        let oldest = client.oldest_record()?;
        (oldest, oldest.map(|oldest| oldest <= since))
    } else {
        (oldest_read, Some(false))
    };
    let coverage = Coverage {
        zone_source: Some(ZoneSource::Source),
        since_applied: true,
        reaches_since,
        oldest_at: oldest,
    };
    Ok((groups.sorted(), coverage))
}

/// Whether `logs --errors` keeps the line: a warning or worse, and not one that is known to be harmless.
#[must_use]
pub fn is_problem(config: &Config, target: &Target<'_>, line: &LogLine) -> bool {
    line.level.is_some_and(|level| level >= Level::Warning)
        && !group::is_harmless(target.app(), &line.text)
        && !config
            .logs
            .ignore
            .iter()
            .any(|pattern| pattern.is_match(&line.text))
}
