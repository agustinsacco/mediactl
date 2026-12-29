//! What the guard remembers between two passes: `guard.json` in the state directory.
//!
//! Nothing in it is optional to read. A file that lost its hold must be an error, or the guard would take its own pause
//! for the pause of a person and never undo it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::{self, FileLock};
use crate::core::runtime::Runtime;

const VERSION: u64 = 1;
/// Actions and warnings.
pub const LOG_ENTRIES: usize = 200;

/// RFC 3339 in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Time(pub Timestamp);

impl TryFrom<String> for Time {
    type Error = jiff::Error;

    fn try_from(text: String) -> std::result::Result<Self, Self::Error> {
        text.parse().map(Self)
    }
}

impl From<Time> for String {
    fn from(time: Time) -> Self {
        time.0.to_string()
    }
}

impl Time {
    /// Seconds from this time until `now`. A clock that went backwards counts as zero.
    pub fn seconds_until(self, now: Timestamp) -> i64 {
        now.duration_since(self.0).as_secs().max(0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuardState {
    version: u64,
    #[serde(deserialize_with = "must_be_there")]
    pub hold: Option<Hold>,
    /// The last pass that was busy, or that held the node and could not see. Quiet counts from here.
    #[serde(deserialize_with = "must_be_there")]
    pub last_busy_at: Option<Time>,
    /// The files whose job was cancelled, until they are queued again for sure.
    pub requeue: Vec<Cancelled>,
    #[serde(deserialize_with = "must_be_there")]
    pub plex_refresh: Option<PlexRefresh>,
    /// The oldest first.
    pub log: VecDeque<LogEntry>,
}

/// A pause that the guard made, and has to undo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hold {
    pub service: String,
    pub node: String,
    pub phase: Phase,
    pub reason: String,
    pub since: Time,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Written before the request. The pause may have happened or not.
    Pausing,
    Held,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cancelled {
    pub file: String,
    pub job: String,
    pub since: Time,
    /// Tdarr took the cancel. Before that it may have arrived or not.
    pub confirmed: bool,
    /// The library had no file at its place after the cancel. Absent in the file when it is false, as in a state from
    /// before this field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlexRefresh {
    /// Tdarr's transcode count at the last refresh.
    pub transcodes: u64,
    pub at: Time,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogEntry {
    pub at: Time,
    pub kind: LogKind,
    pub text: String,
    /// How often this warning came. `at` is the last time.
    pub count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogKind {
    Action,
    Warning,
}

/// serde takes a missing `Option` for `None`, unless the field has a function of its own.
fn must_be_there<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    input: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::deserialize(input)
}

impl Default for GuardState {
    fn default() -> Self {
        Self {
            version: VERSION,
            hold: None,
            last_busy_at: None,
            requeue: Vec::new(),
            plex_refresh: None,
            log: VecDeque::new(),
        }
    }
}

impl GuardState {
    pub fn log_action(&mut self, now: Timestamp, text: String) {
        self.push(LogEntry {
            at: Time(now),
            kind: LogKind::Action,
            text,
            count: 1,
        });
    }

    /// The same warning every minute is one entry with a count, so it does not push out the others.
    pub fn log_warning(&mut self, now: Timestamp, text: &str) {
        let is_same = |entry: &LogEntry| entry.kind == LogKind::Warning && entry.text == text;
        let before = self.log.iter().position(is_same);
        let count = before
            .and_then(|index| self.log.remove(index))
            .map_or(0, |entry| entry.count);
        self.push(LogEntry {
            at: Time(now),
            kind: LogKind::Warning,
            text: text.to_owned(),
            count: count + 1,
        });
    }

    fn push(&mut self, entry: LogEntry) {
        self.log.push_back(entry);
        while self.log.len() > LOG_ENTRIES {
            self.log.pop_front();
        }
    }

    /// The bytes can be anything: a file that is cut can end inside a character.
    fn parse(bytes: &[u8], path: &Path) -> Result<Self> {
        let value: Option<Value> = serde_json::from_slice(bytes).ok();
        if is_newer(value.as_ref()) {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!("{} is from a newer mediactl", path.display()),
            )
            .with_hint("Use the newer mediactl. This one changed nothing."));
        }
        value
            .and_then(|value| serde_json::from_value(value).ok())
            .filter(|state: &Self| state.version == VERSION)
            .ok_or_else(|| {
                Error::new(ErrorKind::Conflict, format!("{} is damaged", path.display())).with_hint(
                    "The guard does not know any more whether it paused the node. Look with: mediactl encode status. Then run: mediactl encode resume, which also puts the damaged file aside.",
                )
            })
    }
}

fn is_newer(value: Option<&Value>) -> bool {
    value.and_then(|value| value["version"].as_u64()) > Some(VERSION)
}

/// Where the state is, and the lock that belongs to it.
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(runtime: &Runtime) -> Result<Self> {
        let path = runtime.env.state_dir()?.join("guard.json");
        Ok(Self { path })
    }

    /// `None` when another run still has the lock after `wait`.
    pub fn lock(&self, wait: Duration) -> Result<Option<FileLock>> {
        FileLock::acquire(&self.path.with_file_name("guard.lock"), wait)
    }

    /// A guard that never ran has an empty state.
    pub fn load(&self) -> Result<GuardState> {
        match files::read_trusted_bytes(&self.path)? {
            Some(bytes) => GuardState::parse(&bytes, &self.path),
            None => Ok(GuardState::default()),
        }
    }

    /// The caller holds the lock.
    pub fn save(&self, state: &GuardState) -> Result<()> {
        let text = serde_json::to_vec_pretty(state)
            .map_err(|_| Error::internal("The state of the guard can't be written as JSON"))?;
        files::write_atomic(&self.path, &text)
    }

    /// `None` when the file is damaged. A file from a newer mediactl is an error.
    pub fn load_unless_damaged(&self) -> Result<Option<GuardState>> {
        let Some(bytes) = files::read_trusted_bytes(&self.path)? else {
            return Ok(Some(GuardState::default()));
        };
        match GuardState::parse(&bytes, &self.path) {
            Err(error) if is_newer(serde_json::from_slice(&bytes).ok().as_ref()) => Err(error),
            state => Ok(state.ok()),
        }
    }

    /// Starts with an empty state, and keeps the old file for a look. Returns its new place. The caller holds the lock.
    pub fn put_aside(&self) -> Result<PathBuf> {
        let aside = self.path.with_file_name("guard.json.damaged");
        if let Some(bytes) = files::read_trusted_bytes(&self.path)? {
            files::write_atomic(&aside, &bytes)?;
        }
        self.save(&GuardState::default())?;
        Ok(aside)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<GuardState> {
        GuardState::parse(text.as_bytes(), Path::new("/s"))
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn full() -> GuardState {
        let time = Time(at("2026-06-15T12:00:00.123456789Z"));
        let mut state = GuardState {
            hold: Some(Hold {
                service: "tdarr".into(),
                node: "gpu".into(),
                phase: Phase::Pausing,
                reason: "x".into(),
                since: time,
            }),
            last_busy_at: Some(time),
            requeue: vec![Cancelled {
                file: "/Amélie.mkv".into(),
                job: "j1".into(),
                since: time,
                confirmed: false,
                is_missing: false,
            }],
            plex_refresh: Some(PlexRefresh {
                transcodes: 3,
                at: time,
            }),
            ..GuardState::default()
        };
        state.log_action(time.0, "paused".into());
        state
    }

    #[test]
    fn a_state_survives_the_file() {
        for state in [full(), GuardState::default()] {
            let text = serde_json::to_string(&state).unwrap();
            assert_eq!(parse(&text).unwrap(), state);
        }
    }

    #[test]
    fn a_file_that_lost_anything_is_damaged_and_never_an_empty_state() {
        let text = serde_json::to_string(&full()).unwrap();
        for length in 0..text.len() {
            let error = GuardState::parse(&text.as_bytes()[..length], Path::new("/s")).unwrap_err();
            assert!(error.message.contains("damaged"), "{length}");
        }
        let value: Value = serde_json::from_str(&text).unwrap();
        for key in value.as_object().unwrap().keys() {
            let mut cut = value.clone();
            cut.as_object_mut().unwrap().remove(key);
            let error = parse(&cut.to_string()).unwrap_err();
            assert_eq!(error.kind, ErrorKind::Conflict, "{key}");
            assert!(error.message.contains("damaged"), "{key}");
        }
        let mut newer = value;
        newer["version"] = 2.into();
        newer["new_field"] = 1.into();
        let error = parse(&newer.to_string()).unwrap_err();
        assert!(error.message.contains("newer"), "{}", error.message);
    }

    #[test]
    fn the_log_has_a_limit_and_a_repeated_warning_is_one_entry() {
        let mut state = GuardState::default();
        let now = at("2026-06-15T12:00:00Z");
        state.log_action(now, "first".into());
        for _ in 0..1000 {
            state.log_warning(now, "Plex is down");
        }
        assert_eq!(state.log.len(), 2);
        assert_eq!(
            (state.log[0].text.as_str(), state.log[1].count),
            ("first", 1000)
        );
        for number in 0..1000 {
            state.log_action(now, number.to_string());
        }
        assert_eq!(state.log.len(), LOG_ENTRIES);
        assert_eq!(state.log.back().unwrap().text, "999");
    }
}
