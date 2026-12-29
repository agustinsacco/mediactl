//! One command group is one file: its clap arguments, its metadata and its run function.
//!
//! To add one: a `pub mod` line here, and a line in `command_groups!` in `src/cli.rs`.

pub mod meta;

// Setup
pub mod discover;
pub mod doctor;
pub mod init;
pub mod secret;

// Look
pub mod check;
pub mod errors;
pub mod history;
pub mod indexers;
pub mod logs;
pub mod queue;
pub mod status;
pub mod torrents;

// Download
mod files;
pub mod movie;
mod releases;
pub mod show;

// Plex
pub mod plex;

// Encode
pub mod encode;

// Settings as code
pub mod config;

// Tool
pub mod api;
pub mod completions;
pub mod schema;
pub mod skill;

use serde_json::{Value, json};

use crate::adapters::arr::ArrClient;
use crate::adapters::arr::library::QualityProfile;
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, columns, line, list};
use crate::core::runtime::Runtime;

/// `--service` of a command with the scope `one`.
#[derive(Debug, Clone, clap::Args)]
pub struct OneService {
    /// The service to use, when there is more than one of its type
    #[arg(long, value_name = "NAME")]
    pub service: Option<String>,
}

/// `--service` of a command with the scope `many`.
#[derive(Debug, Clone, clap::Args)]
pub struct ManyServices {
    /// Only this service. Repeat for more
    #[arg(long = "service", value_name = "NAME")]
    pub services: Vec<String>,
}

/// The one Radarr or Sonarr that a command works with.
fn connect_arr<'r>(
    apps: &[App],
    scope: &OneService,
    runtime: &'r Runtime,
) -> Result<(&'r Service, ArrClient)> {
    let service = runtime
        .config()?
        .select_one(apps, scope.service.as_deref())?;
    Ok((service, ArrClient::new(runtime, service)?))
}

/// The help of every `--since`.
pub const SINCE: &str = "How far back: 30m, 24h, 7d, 2026-01-31, or 2026-01-31T18:00:00Z";

/// `--limit` of a command that can return many items.
#[derive(Debug, Clone, clap::Args)]
pub struct Limit<const DEFAULT: usize> {
    // `default_value_t` keeps its text in one static for every DEFAULT.
    /// The most items to return
    #[arg(long, value_name = "N", value_parser = parse_limit, default_value = DEFAULT.to_string())]
    pub limit: usize,
}

fn parse_limit(text: &str) -> std::result::Result<usize, &'static str> {
    text.parse()
        .ok()
        .filter(|limit| *limit > 0)
        .ok_or("give a whole number above 0")
}

impl<const DEFAULT: usize> Limit<DEFAULT> {
    /// Keeps the first items. Returns them with the number that there was, for `list`.
    pub fn cut<T>(&self, mut items: Vec<T>) -> (Vec<T>, usize) {
        let total = items.len();
        items.truncate(self.limit);
        (items, total)
    }
}

/// The result of a list that comes from several services, for a command with the scope `many`. `results` has one entry
/// for each service. When no service answered, it fails as `first_unknown_or_first` says.
pub fn many_list<T>(
    services: &[&Service],
    results: &[Result<T>],
    items: Vec<Value>,
    total: usize,
) -> Result<Value> {
    if results.iter().all(Result::is_err)
        && let Some(error) =
            first_unknown_or_first(results.iter().filter_map(|it| it.as_ref().err()))
    {
        return Err(error.clone());
    }
    let mut data = list(items, total);
    data["services"] = services
        .iter()
        .zip(results)
        .map(|(service, result)| service_entry(service, result))
        .collect();
    Ok(data)
}

/// Whether a request changed something. `None`: it was sent, and nobody knows what became of it.
pub fn has_changed<T>(result: &Result<T>) -> Option<bool> {
    match result {
        Ok(_) => Some(true),
        Err(error) if error.kind == ErrorKind::UnknownOutcome => None,
        Err(_) => Some(false),
    }
}

/// `changed` of a whole result: `None` when no part is known to have changed, and one is not known.
pub fn any_changed(parts: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
    let mut is_open = false;
    for part in parts {
        match part {
            Some(true) => return part,
            Some(false) => {}
            None => is_open = true,
        }
    }
    (!is_open).then_some(false)
}

/// The error of a command of which every part failed. An `unreachable` says that nothing was sent, so it must not hide a
/// part that may have happened.
pub fn first_unknown_or_first<'e>(
    errors: impl IntoIterator<Item = &'e Error>,
) -> Option<&'e Error> {
    let errors: Vec<&Error> = errors.into_iter().collect();
    let is_unknown = |error: &&&Error| error.kind == ErrorKind::UnknownOutcome;
    errors.iter().find(is_unknown).or(errors.first()).copied()
}

/// `problem` of an item: `null`, or the error.
pub fn problem<T>(result: &Result<T>) -> Value {
    result.as_ref().err().map_or(Value::Null, Error::to_value)
}

/// An entry of `services` in a list that comes from several services.
pub fn service_entry<T>(service: &Service, result: &Result<T>) -> Value {
    json!({ "service": service.name, "type": service.app.as_str(), "problem": problem(result) })
}

/// The field that `many_list` adds.
const SERVICES: meta::Field = meta::field(
    "services",
    "array",
    "Each service that was asked: service, type, and problem when it did not answer",
);

/// What a text list adds for the services that did not answer. Each line starts with a line end.
fn failed_services_text<T>(services: &[&Service], results: &[Result<T>]) -> String {
    services
        .iter()
        .zip(results)
        .filter_map(|(service, result)| Some((service, result.as_ref().err()?)))
        .fold(String::new(), |out, (service, error)| {
            format!("{out}\n{}  DOWN\n{}", service.name, problem_text(error))
        })
}

/// `0.05` is `5%`.
fn percent(share: Option<f64>) -> String {
    share.map_or("-".to_owned(), |share| {
        // Rounded down: 99.9% is not done.
        format!("{}%", (share * 100.0).floor())
    })
}

/// The lines of a problem in a text result.
pub fn problem_text(error: &Error) -> String {
    // The message can hold the words of an app. They must not make a line of their own.
    let message = line(&error.message);
    match &error.hint {
        Some(hint) => format!("  ! {message}\n    {}", line(hint)),
        None => format!("  ! {message}"),
    }
}

/// The result of a command whose first step can't be undone, and whose later one failed.
fn partly(data: Value, text: &str, what: &str, error: &Error) -> Outcome {
    let partial = Error {
        kind: ErrorKind::Partial,
        message: format!("{what}: {}", error.message),
        hint: error.hint.clone(),
    };
    Outcome::new(data, format!("{text}\n{}", problem_text(error))).with_error(partial)
}

/// The rows of a list as text, with a word about what was left out.
fn rows_text(rows: &[Vec<String>], total: usize, nothing: &str) -> String {
    match total {
        0 => nothing.to_owned(),
        _ => columns(rows) + &left_out_text(rows.len(), total),
    }
}

/// The last line of a list that is cut. It starts with a line end. Empty when everything is shown.
fn left_out_text(shown: usize, total: usize) -> String {
    if shown < total {
        format!("\n{shown} of {total}. Add --limit for more")
    } else {
        String::new()
    }
}

/// `Title (2008)`
fn titled(title: &str, year: Option<u32>) -> String {
    match known_year(year) {
        Some(year) => format!("{} ({year})", line(title)),
        None => line(title),
    }
}

/// Radarr and Sonarr write 0 for a year that they do not know.
fn known_year(year: Option<u32>) -> Option<u32> {
    year.filter(|year| *year > 0)
}

/// Whether a title has this text, in upper or lower case. No text fits all.
fn has_text(title: &str, wanted: Option<&str>) -> bool {
    wanted.is_none_or(|wanted| title.to_lowercase().contains(&wanted.trim().to_lowercase()))
}

fn profile_name(profiles: &[QualityProfile], id: u32) -> Option<&str> {
    profiles
        .iter()
        .find(|profile| profile.id == id)
        .map(|profile| profile.name.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config;
    use std::path::Path;

    #[test]
    fn a_limit_keeps_the_first_items_and_counts_all() {
        let (items, total) = Limit::<10> { limit: 2 }.cut(vec![1, 2, 3]);
        assert_eq!((items, total), (vec![1, 2], 3));
        for wrong in ["0", "-1", "x", ""] {
            assert!(parse_limit(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_result_has_changed_when_one_part_has_and_is_open_when_one_is_not_known() {
        for (parts, all) in [
            (&[][..], Some(false)),
            (&[Some(false), Some(false)], Some(false)),
            (&[None, Some(true)], Some(true)),
            (&[Some(true), None], Some(true)),
            (&[None, Some(false)], None),
            (&[Some(false), None, Some(false)], None),
        ] {
            assert_eq!(any_changed(parts.iter().copied()), all, "{parts:?}");
        }
        let failed = |kind| Err::<(), _>(Error::new(kind, "x"));
        assert_eq!(has_changed(&Ok(())), Some(true));
        assert_eq!(has_changed(&failed(ErrorKind::UnknownOutcome)), None);
        assert_eq!(has_changed(&failed(ErrorKind::Rejected)), Some(false));
    }

    #[test]
    fn a_list_fails_only_when_no_service_answered() {
        let text = "version = 1\n[services.radarr]\nurl = \"http://h\"\n[services.sonarr]\nurl = \"http://i\"\n";
        let config = config::parse(text, Path::new("/c/config.toml")).unwrap();
        let services: Vec<&Service> = config.services().collect();
        let failed = |kind| Err::<(), _>(Error::new(kind, "x"));
        let some = [Ok(()), failed(ErrorKind::Timeout)];
        let data = many_list(&services, &some, vec![json!({"id": 1})], 5).unwrap();
        assert_eq!(
            data,
            json!({
                "items": [{"id": 1}],
                "total": 5,
                "truncated": true,
                "services": [
                    {"service": "radarr", "type": "radarr", "problem": null},
                    {"service": "sonarr", "type": "sonarr", "problem": {"kind": "timeout", "message": "x", "hint": null}},
                ]
            })
        );
        let none = [failed(ErrorKind::Auth), failed(ErrorKind::Timeout)];
        let error = many_list(&services, &none, Vec::new(), 0).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Auth);
        let open = [
            failed(ErrorKind::Unreachable),
            failed(ErrorKind::UnknownOutcome),
        ];
        let error = many_list(&services, &open, Vec::new(), 0).unwrap_err();
        assert_eq!(error.kind, ErrorKind::UnknownOutcome);
    }
}
