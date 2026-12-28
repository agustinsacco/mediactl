//! The session of Transmission. A file has the names of the new protocol, whichever one the server speaks.

use serde_json::{Map, Value, json};

use super::value::{compare, hidden, same};
use super::{
    Action, Change, Exported, Files, Plan, Reason, Sent, Target, after_write, bad_file, object,
    split_programs, unknown_settings,
};
use crate::adapters::transmission::TransmissionClient;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::runtime::Runtime;

const AREA: &str = "session";

/// Every key that a server takes, checked one by one on real servers.
const SETTABLE: &[&str] = &[
    "alt_speed_down",
    "alt_speed_enabled",
    "alt_speed_time_begin",
    "alt_speed_time_day",
    "alt_speed_time_enabled",
    "alt_speed_time_end",
    "alt_speed_up",
    "anti_brute_force_enabled",
    "anti_brute_force_threshold",
    "blocklist_enabled",
    "blocklist_url",
    "cache_size_mib",
    "default_trackers",
    "dht_enabled",
    "download_dir",
    "download_queue_enabled",
    "download_queue_size",
    "encryption",
    "idle_seeding_limit",
    "idle_seeding_limit_enabled",
    "incomplete_dir",
    "incomplete_dir_enabled",
    "lpd_enabled",
    "peer_limit_global",
    "peer_limit_per_torrent",
    "peer_port",
    "peer_port_random_on_start",
    "pex_enabled",
    "port_forwarding_enabled",
    "preferred_transports",
    "queue_stalled_enabled",
    "queue_stalled_minutes",
    "rename_partial_files",
    "reqq",
    "script_torrent_added_enabled",
    "script_torrent_added_filename",
    "script_torrent_done_enabled",
    "script_torrent_done_filename",
    "script_torrent_done_seeding_enabled",
    "script_torrent_done_seeding_filename",
    "seed_queue_enabled",
    "seed_queue_size",
    "seed_ratio_limit",
    "seed_ratio_limited",
    "sequential_download",
    "speed_limit_down",
    "speed_limit_down_enabled",
    "speed_limit_up",
    "speed_limit_up_enabled",
    "start_added_torrents",
    "trash_original_torrent_files",
    "utp_enabled",
];

/// Facts about the server, and keys that it takes without a change.
const NOT_SETTABLE: &[&str] = &[
    "blocklist_size",
    "config_dir",
    "download_dir_free_space",
    "rpc_version",
    "rpc_version_minimum",
    "rpc_version_semver",
    "session_id",
    "tcp_enabled",
    "units",
    "version",
];

/// `alt-speed-down`, `seedRatioLimit` and `cache-size-mb` in the new protocol.
fn new_name(name: &str) -> String {
    let snake = name.chars().fold(String::new(), |mut out, character| {
        if character == '-' {
            out.push('_');
        } else if character.is_ascii_uppercase() {
            out.push('_');
            out.push(character.to_ascii_lowercase());
        } else {
            out.push(character);
        }
        out
    });
    if snake == "cache_size_mb" {
        "cache_size_mib".to_owned()
    } else {
        snake
    }
}

pub struct TransmissionSettings {
    client: TransmissionClient,
    session: Map<String, Value>,
}

impl TransmissionSettings {
    pub fn read(runtime: &Runtime, service: &Service) -> Result<Self> {
        let client = TransmissionClient::connect(runtime, service)?;
        let session = read_session(&client, runtime)?;
        Ok(Self { client, session })
    }
}

fn read_session(client: &TransmissionClient, runtime: &Runtime) -> Result<Map<String, Value>> {
    let session = client.read(runtime, "session_get", &json!({}))?;
    if session.keys().any(|name| new_name(name) == "download_dir") {
        return Ok(session);
    }
    Err(Error::new(
        ErrorKind::BadResponse,
        "Transmission gave no settings",
    ))
}

fn settable(session: &Map<String, Value>) -> Map<String, Value> {
    session
        .iter()
        .map(|(name, value)| (new_name(name), value))
        .filter(|(name, _)| SETTABLE.contains(&name.as_str()))
        .map(|(name, value)| {
            let value = hidden(&name, value);
            (name, value)
        })
        .collect()
}

fn export(session: &Map<String, Value>) -> Exported {
    let names = session.keys().map(|name| new_name(name));
    let unknown: Vec<String> = names
        .filter(|name| !SETTABLE.contains(&name.as_str()) && !NOT_SETTABLE.contains(&name.as_str()))
        .collect();
    let warning = format!(
        "mediactl does not know these settings, so they are left out: {}",
        unknown.join(", ")
    );
    Exported {
        files: Files::from([(AREA.to_owned(), Value::Object(settable(session)))]),
        warnings: (!unknown.is_empty())
            .then_some(warning)
            .into_iter()
            .collect(),
    }
}

pub fn check(files: &Files) -> Result<()> {
    let Some(content) = files.get(AREA) else {
        return Ok(());
    };
    let mut names = object(AREA, content)?.keys();
    match names.find(|name| NOT_SETTABLE.contains(&name.as_str())) {
        Some(name) => Err(bad_file(AREA, &format!("{name} can't be set"))),
        None => Ok(()),
    }
}

fn plan(session: &Map<String, Value>, files: &Files) -> Result<Plan> {
    let mut plan = Plan::default();
    let Some(content) = files.get(AREA) else {
        return Ok(plan);
    };
    let file = object(AREA, content)?;
    let found = compare(file, &settable(session)).map_err(|problem| bad_file(AREA, &problem))?;
    plan.warnings.extend(unknown_settings(AREA, &found.unknown));
    if !found.missing_secrets.is_empty() {
        let mut change = Change::new(AREA, AREA, Action::Skip).skipped(Reason::SecretNeeded);
        change.fields = found.missing_secrets;
        plan.changes.push(change);
    }
    plan.changes
        .extend(split_programs(AREA, AREA, found.changed));
    Ok(plan)
}

impl Target for TransmissionSettings {
    fn export(&self) -> Result<Exported> {
        Ok(export(&self.session))
    }

    fn plan(&self, _runtime: &Runtime, files: &Files) -> Result<Plan> {
        plan(&self.session, files)
    }

    fn send(&mut self, runtime: &Runtime, change: &Change) -> Result<Sent> {
        let own_name = |wanted: &str| self.session.keys().find(|name| new_name(name) == wanted);
        let arguments: Map<String, Value> = change
            .wanted
            .iter()
            .filter_map(|(name, value)| Some((own_name(name)?.clone(), value.clone())))
            .collect();
        self.client
            .write(runtime, "session_set", &Value::Object(arguments))?;
        // The server says "success" to a value that it does not take, so only a second look tells.
        self.session = after_write(read_session(&self.client, runtime))?;
        let now = settable(&self.session);
        let refused: Vec<&str> = change
            .wanted
            .iter()
            .filter(|(name, value)| {
                !now.get(*name)
                    .is_some_and(|now| same(now, &hidden(name, value)))
            })
            .map(|(name, _)| name.as_str())
            .collect();
        if refused.is_empty() {
            return Ok(Sent::Done);
        }
        Err(Error::new(
            ErrorKind::Rejected,
            format!(
                "Transmission did not take the value of {}",
                refused.join(", ")
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_old_name_has_its_new_name() {
        for (old, new) in [
            ("alt-speed-down", "alt_speed_down"),
            ("seedRatioLimit", "seed_ratio_limit"),
            ("cache-size-mb", "cache_size_mib"),
            ("cache_size_mib", "cache_size_mib"),
            ("sequential_download", "sequential_download"),
        ] {
            assert_eq!(new_name(old), new);
        }
    }

    /// The facts of the lab say which key a real server took.
    #[test]
    fn exactly_the_keys_that_a_server_takes_can_be_set() {
        for facts in [
            include_str!("../../tests/fixtures/transmission/oldest/facts.json"),
            include_str!("../../tests/fixtures/transmission/latest/facts.json"),
        ] {
            let facts: Value = serde_json::from_str(facts).unwrap();
            for list in ["settable_old_protocol", "settable_jsonrpc"] {
                for (name, fact) in facts[list].as_object().into_iter().flatten() {
                    let name = new_name(name);
                    assert_eq!(
                        fact["set"] == true,
                        SETTABLE.contains(&name.as_str()),
                        "{name}"
                    );
                    assert_ne!(
                        fact["set"] == true,
                        NOT_SETTABLE.contains(&name.as_str()),
                        "{name}"
                    );
                }
            }
        }
    }
}
