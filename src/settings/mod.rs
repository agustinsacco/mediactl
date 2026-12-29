//! Settings as code: the settings of an app in the form for a file, what a file would change, and how to send it.
//!
//! Each app has one `Target`. It reads the app once. Its plan is made from the files and from what was read, so
//! everything is known and resolved before anything is sent.

pub mod arr;
mod arr_profile;
pub mod directory;
pub mod fill;
pub mod jackett;
pub mod plex;
pub mod tdarr;
pub mod transmission;
pub mod value;

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use self::value::{find_plain_secret, plain_secret, same};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::line;
use crate::core::runtime::Runtime;
use crate::core::secret::Secret;

/// Shows what became of a write without a clear answer.
const STATE_COMMAND: &str = "mediactl config diff --dir <directory>";

/// The apps that have settings to export. `FlareSolverr` has none.
pub const APPS: [App; 6] = [
    App::Radarr,
    App::Sonarr,
    App::Transmission,
    App::Jackett,
    App::Plex,
    App::Tdarr,
];

/// The directory with one file for each indexer of Jackett.
pub const INDEXERS: &str = "indexers";

/// The content of `D/<service>/`: the area, which is the file name without `.json`, and its settings.
pub type Files = BTreeMap<String, Value>;

/// The areas that are one file, in the order in which they are applied.
#[must_use]
pub const fn areas(app: App) -> &'static [&'static str] {
    match app {
        App::Radarr | App::Sonarr => arr::AREAS,
        App::Transmission => &["session"],
        App::Jackett => &["server"],
        App::Plex => &["prefs", "libraries"],
        App::Tdarr => &["global", "libraries"],
        App::Flaresolverr => &[],
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Create,
    Update,
    Skip,
}

impl Action {
    pub const NAMES: &'static [&'static str] = &["create", "update", "skip"];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Update => "update",
            Self::Skip => "skip",
        }
    }
}

/// Why an item is not, or not completely, as the file says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    SecretNeeded,
    StoredCredentials,
    RunsProgram,
    ChangesAccess,
    DifferentType,
    UnsupportedChange,
    UnknownItem,
    Ambiguous,
    TestFailed,
    Stopped,
}

impl Reason {
    pub const NAMES: &'static [&'static str] = &[
        "secret_needed",
        "stored_credentials",
        "runs_program",
        "changes_access",
        "different_type",
        "unsupported_change",
        "unknown_item",
        "ambiguous",
        "test_failed",
        "stopped",
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SecretNeeded => "secret_needed",
            Self::StoredCredentials => "stored_credentials",
            Self::RunsProgram => "runs_program",
            Self::ChangesAccess => "changes_access",
            Self::DifferentType => "different_type",
            Self::UnsupportedChange => "unsupported_change",
            Self::UnknownItem => "unknown_item",
            Self::Ambiguous => "ambiguous",
            Self::TestFailed => "test_failed",
            Self::Stopped => "stopped",
        }
    }
}

/// One item that differs. Its values are never shown: a live one could be a secret that nobody recognized.
#[derive(Debug, Clone)]
pub struct Change {
    pub area: String,
    pub item: String,
    pub action: Action,
    /// The settings that change. Empty for a new item.
    pub fields: Vec<String>,
    pub runs_program: bool,
    /// It weakens the access to the app, or decides where logins go.
    pub changes_access: bool,
    pub reason: Option<Reason>,
    pub warnings: Vec<String>,
    /// The ID in the app, for an item whose name can change with its content.
    id: Option<Value>,
    /// For the target: the new values, still with names in place of IDs and markers in place of secrets.
    wanted: Map<String, Value>,
    /// The secrets that the address rule gives, by field.
    fill: Vec<(String, Secret)>,
}

impl Change {
    fn new(area: &str, item: &str, action: Action) -> Self {
        Self {
            area: area.to_owned(),
            item: item.to_owned(),
            action,
            fields: Vec::new(),
            runs_program: false,
            changes_access: false,
            reason: None,
            warnings: Vec::new(),
            id: None,
            wanted: Map::new(),
            fill: Vec::new(),
        }
    }

    fn create(area: &str, item: &str, wanted: Map<String, Value>) -> Self {
        Self {
            wanted,
            ..Self::new(area, item, Action::Create)
        }
    }

    fn update(area: &str, item: &str, changed: Map<String, Value>) -> Self {
        Self {
            fields: changed.keys().cloned().collect(),
            wanted: changed,
            ..Self::new(area, item, Action::Update)
        }
    }

    fn skipped(mut self, reason: Reason) -> Self {
        self.action = Action::Skip;
        self.reason = Some(reason);
        self
    }

    fn warn(&mut self, text: impl Into<String>) {
        self.warnings.push(text.into());
    }
}

#[derive(Debug, Default)]
pub struct Exported {
    pub files: Files,
    pub warnings: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Plan {
    /// In the order in which they are sent.
    pub changes: Vec<Change>,
    pub warnings: Vec<String>,
}

/// What became of a change that the app took, at least in part. An error means that nothing changed, except for
/// `unknown_outcome`.
#[derive(Debug)]
pub enum Sent {
    Done,
    /// The app took some settings of the item and not the others.
    Partly(Error),
    /// The app could not reach what the item connects to, so it is saved, but switched off.
    Disabled(Error),
}

/// One app, as it was when it was read.
pub trait Target: Send {
    fn export(&self) -> Result<Exported>;

    /// For files that `check` accepted. An error is a mistake in the files that only the app shows. Nothing may be sent
    /// then, also not to another app.
    fn plan(&self, runtime: &Runtime, files: &Files) -> Result<Plan>;

    fn send(&mut self, runtime: &Runtime, change: &Change) -> Result<Sent>;
}

/// Finds the mistakes in the files that show without the app. `Target::plan` finds the rest.
pub fn check(app: App, files: &Files) -> Result<()> {
    for (area, content) in files {
        let items = match content {
            Value::Array(_) => objects(area, content)?,
            _ => vec![object(area, content)?],
        };
        if let Some(name) = items.into_iter().find_map(find_plain_secret) {
            return Err(bad_file(area, &plain_secret(name)));
        }
    }
    match app {
        App::Radarr | App::Sonarr => arr::check(files),
        App::Transmission => transmission::check(files),
        App::Jackett => jackett::check(files),
        App::Plex => plex::check(files),
        App::Tdarr => tdarr::check(files),
        App::Flaresolverr => Ok(()),
    }
}

/// Connects and reads. `files` tells what will be compared.
pub fn read(runtime: &Runtime, service: &Service, files: &Files) -> Result<Box<dyn Target>> {
    Ok(match service.app {
        App::Radarr | App::Sonarr => Box::new(arr::ArrSettings::read(runtime, service)?),
        App::Transmission => Box::new(transmission::TransmissionSettings::read(runtime, service)?),
        App::Jackett => Box::new(jackett::JackettSettings::read(runtime, service, files)?),
        App::Plex => Box::new(plex::PlexSettings::read(runtime, service)?),
        App::Tdarr => Box::new(tdarr::TdarrSettings::read(runtime, service)?),
        App::Flaresolverr => return Err(Error::usage("FlareSolverr has no settings to export")),
    })
}

/// Whether the app runs a program or loads code because of this setting.
fn runs_program(name: &str) -> bool {
    name.to_ascii_lowercase().contains("script")
        || matches!(name, "communityPluginRepo" | "pluginPinnedSha")
}

/// One change for the ordinary settings, one for those that run a program and one for those that change the access, so
/// each can be left out alone.
fn split(
    area: &str,
    item: &str,
    changed: Map<String, Value>,
    runs_program: impl Fn(&str) -> bool,
    changes_access: impl Fn(&str) -> bool,
) -> Vec<Change> {
    let (programs, others): (Map<_, _>, Map<_, _>) = changed
        .into_iter()
        .partition(|(name, _)| runs_program(name));
    let (access, ordinary): (Map<_, _>, Map<_, _>) = others
        .into_iter()
        .partition(|(name, _)| changes_access(name));
    [
        (ordinary, false, false),
        (programs, true, false),
        (access, false, true),
    ]
    .into_iter()
    .filter(|(fields, ..)| !fields.is_empty())
    .map(|(fields, runs_program, changes_access)| Change {
        runs_program,
        changes_access,
        ..Change::update(area, item, fields)
    })
    .collect()
}

/// Compares what the app has after a write with what was sent. These apps say "success" and keep the old value of a
/// setting that they do not take, and the others of the same request are set.
fn read_back(
    app: App,
    wanted: &Map<String, Value>,
    before: &Map<String, Value>,
    now: &Map<String, Value>,
) -> Result<Sent> {
    let is_same = |one: Option<&Value>, other: Option<&Value>| match (one, other) {
        (Some(one), Some(other)) => same(one, other),
        (one, other) => one.is_none() && other.is_none(),
    };
    let refused: Vec<&str> = wanted
        .iter()
        .filter(|(name, value)| !is_same(now.get(*name), Some(*value)))
        .map(|(name, _)| name.as_str())
        .collect();
    if refused.is_empty() {
        return Ok(Sent::Done);
    }
    // An app can also make a third value of the one that it got.
    let has_changed = refused.len() < wanted.len()
        || wanted
            .keys()
            .any(|name| !is_same(before.get(name), now.get(name)));
    let error = Error::new(
        ErrorKind::Rejected,
        format!(
            "{} did not take the value of {}",
            app.title(),
            first_names(refused)
        ),
    );
    if has_changed {
        Ok(Sent::Partly(error))
    } else {
        Err(error)
    }
}

/// For the look at the app after a write. The write was sent, so its failure must not read as if nothing happened.
fn after_write<T>(result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        Error::new(
            ErrorKind::UnknownOutcome,
            format!(
                "The change was sent, and then the app could not be read: {}",
                error.message
            ),
        )
        .with_hint(format!("Look before you try again: {STATE_COMMAND}"))
    })
}

fn bad_file(area: &str, problem: &str) -> Error {
    Error::usage(format!("{area}.json: {}", line(problem)))
}

fn object<'v>(area: &str, value: &'v Value) -> Result<&'v Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| bad_file(area, "it must be an object"))
}

/// The items of a file that is a list of objects.
fn objects<'v>(area: &str, value: &'v Value) -> Result<Vec<&'v Map<String, Value>>> {
    let items = value.as_array().and_then(|items| {
        items
            .iter()
            .map(Value::as_object)
            .collect::<Option<Vec<_>>>()
    });
    items.ok_or_else(|| bad_file(area, "it must be a list of objects"))
}

fn text<'v>(area: &str, item: &'v Map<String, Value>, key: &str) -> Result<&'v str> {
    item.get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| bad_file(area, &format!("each item needs a text in {key}")))
}

fn unknown_settings(place: &str, names: &[String]) -> Option<String> {
    (!names.is_empty()).then(|| {
        format!(
            "{place}: this version of the app does not have {}, so it is left out",
            names.join(", ")
        )
    })
}

/// Items that apply leaves alone, because it never deletes.
fn only_in_app<'t>(
    area: &str,
    live: impl IntoIterator<Item = &'t str>,
    files: &[&str],
) -> Option<String> {
    let mut names: Vec<&str> = live.into_iter().collect();
    names.retain(|name| !files.contains(name));
    (!names.is_empty()).then(|| {
        format!(
            "{area}: only in the app, and apply never deletes: {}",
            first_names(names)
        )
    })
}

/// `a, b and 3 more`
fn first_names(mut names: Vec<&str>) -> String {
    const MOST_NAMES: usize = 10;
    let more = names.len().saturating_sub(MOST_NAMES);
    names.truncate(MOST_NAMES);
    let names = names.join(", ");
    if more == 0 {
        names
    } else {
        format!("{names} and {more} more")
    }
}

/// The first text that is there twice.
fn repeated<'t>(names: impl IntoIterator<Item = &'t str>) -> Option<&'t str> {
    let mut seen = std::collections::BTreeSet::new();
    names.into_iter().find(|name| !seen.insert(*name))
}
