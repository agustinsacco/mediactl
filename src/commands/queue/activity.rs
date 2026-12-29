//! What really happens to a download. The app calls it `downloading` also when it waits for a slot or has no peers, so
//! this asks Transmission. What nobody can tell is said, and never called stalled.

use std::collections::HashMap;

use crate::adapters::arr::queue::Download;
use crate::adapters::transmission::TransmissionClient;
use crate::adapters::transmission::torrents::Torrent;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::runtime::{Runtime, in_parallel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Downloading,
    Waiting,
    Stalled,
    Paused,
    Importing,
    ImportBlocked,
    Failed,
    Unknown,
}

impl Activity {
    pub const ALL: [Self; 8] = [
        Self::Downloading,
        Self::Waiting,
        Self::Stalled,
        Self::Paused,
        Self::Importing,
        Self::ImportBlocked,
        Self::Failed,
        Self::Unknown,
    ];

    pub const NAMES: &[&str] = &[
        "downloading",
        "waiting",
        "stalled",
        "paused",
        "importing",
        "import_blocked",
        "failed",
        "unknown",
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Downloading => "downloading",
            Self::Waiting => "waiting",
            Self::Stalled => "stalled",
            Self::Paused => "paused",
            Self::Importing => "importing",
            Self::ImportBlocked => "import_blocked",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }

    /// It does not go on without help.
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Stalled | Self::ImportBlocked | Self::Failed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doing {
    pub activity: Activity,
    pub reason: Option<String>,
}

impl Doing {
    fn because(activity: Activity, reason: impl Into<String>) -> Self {
        Self {
            activity,
            reason: Some(reason.into()),
        }
    }
}

/// The torrents of every Transmission in the config, by info hash in lower case. Each one is asked once, so a login that
/// is wrong counts once for its lock.
pub struct Torrents<'c> {
    pub services: Vec<&'c Service>,
    pub results: Vec<Result<HashMap<String, Torrent>>>,
}

impl<'c> Torrents<'c> {
    pub fn read(runtime: &Runtime, services: Vec<&'c Service>) -> Self {
        let results = in_parallel(&services, |service| {
            let torrents = TransmissionClient::connect(runtime, service)?.torrents(runtime)?;
            Ok(torrents
                .into_iter()
                .filter_map(|torrent| Some((torrent.hash.as_ref()?.to_lowercase(), torrent)))
                .collect())
        });
        Self { services, results }
    }

    /// The torrent of a download, or why it is not known.
    fn find(&self, download: &Download) -> std::result::Result<(&Service, &Torrent), String> {
        let hash = download.download_id.as_deref().map(str::to_lowercase);
        let hash = hash.ok_or("the app gives no ID for the download client")?;
        let all = || self.services.iter().zip(&self.results);
        let found = all().find_map(|(service, result)| {
            let torrent = result.as_ref().ok()?.get(&hash)?;
            Some((*service, torrent))
        });
        found.ok_or_else(|| {
            if self.services.is_empty() {
                return "there is no Transmission in the config".to_owned();
            }
            match all().find(|(_, result)| result.is_err()) {
                Some((service, _)) => format!("{} could not be read", service.name),
                None => "no Transmission in the config has this torrent".to_owned(),
            }
        })
    }
}

/// Whether only the download client knows more, and it can be Transmission.
pub fn needs_torrent(download: &Download) -> bool {
    is_torrent(download) && download.download_id.is_some() && by_app(download).is_none()
}

fn is_torrent(download: &Download) -> bool {
    download.protocol.as_deref() == Some("torrent")
}

pub fn of(download: &Download, torrents: &Torrents) -> Doing {
    let mut doing = by_app(download).unwrap_or_else(|| {
        if !is_torrent(download) {
            return by_client_word(download, None);
        }
        match torrents.find(download) {
            Ok((service, torrent)) => by_torrent(service, torrent),
            Err(unknown) => by_client_word(download, Some(&unknown)),
        }
    });
    // Radarr and Sonarr give the size 0 to a torrent whose metadata Transmission does not have yet.
    if download.progress().is_none() && doing.reason.is_none() {
        doing.reason = Some("the app gives no size yet".to_owned());
    }
    doing
}

/// What the app knows by itself. `None` while the download client has the download.
fn by_app(download: &Download) -> Option<Doing> {
    let words = || {
        if download.messages.is_empty() {
            "the app gives no reason".to_owned()
        } else {
            download.messages.join("; ")
        }
    };
    let status = download.status.as_deref().unwrap_or_default();
    let doing = match (download.state.as_deref().unwrap_or_default(), status) {
        ("failed" | "failedPending", _) | (_, "failed") => {
            Doing::because(Activity::Failed, words())
        }
        ("importBlocked", _) => Doing::because(Activity::ImportBlocked, words()),
        ("importing" | "imported", _) => Doing {
            activity: Activity::Importing,
            reason: None,
        },
        // Before `importBlocked` came, a blocked import was a pending one with a warning.
        ("importPending", _) | (_, "completed") if download.is_stuck() => {
            Doing::because(Activity::ImportBlocked, words())
        }
        ("importPending", _) | (_, "completed") => Doing::because(
            Activity::Importing,
            "it is downloaded, and the app has not imported it yet",
        ),
        (_, "delay") => Doing::because(Activity::Waiting, "the delay profile holds it back"),
        (_, "fallback") => Doing::because(
            Activity::Waiting,
            "the app waits for a release of the other protocol",
        ),
        (_, "downloadClientUnavailable") => {
            Doing::because(Activity::Waiting, "the app can't reach its download client")
        }
        _ => return None,
    };
    Some(doing)
}

fn by_torrent(service: &Service, torrent: &Torrent) -> Doing {
    let has_no_metadata = torrent.has_metadata == Some(false);
    match torrent.state {
        Some("stopped") => Doing::because(
            Activity::Paused,
            match &torrent.error {
                Some(error) => format!("Transmission stopped it: {error}"),
                None => "it is stopped in Transmission".to_owned(),
            },
        ),
        Some("check_queued" | "checking") => {
            Doing::because(Activity::Waiting, "Transmission checks its files")
        }
        Some("download_queued") if has_no_metadata => Doing::because(
            Activity::Waiting,
            "it waits for a free slot in Transmission, and has no metadata yet",
        ),
        Some("download_queued") => Doing::because(
            Activity::Waiting,
            "it waits for a free slot in Transmission",
        ),
        Some("downloading") => match torrent.stalled(service.stalled_after) {
            Some(reason) => Doing::because(Activity::Stalled, reason),
            None => Doing {
                activity: Activity::Downloading,
                reason: torrent
                    .idle_reason()
                    .filter(|_| has_no_metadata || torrent.down_bytes_per_second == Some(0)),
            },
        },
        Some("seed_queued" | "seeding") => Doing::because(
            Activity::Importing,
            "it is downloaded, and the app has not noticed it yet",
        ),
        _ => Doing::because(
            Activity::Unknown,
            "Transmission gives a state that mediactl does not know",
        ),
    }
}

/// The app repeats what its download client says. `unknown` is why a torrent could not be looked up.
fn by_client_word(download: &Download, unknown: Option<&str>) -> Doing {
    let (activity, words) = match download.status.as_deref() {
        // Without a size it is a torrent without metadata, which can wait or be stalled.
        Some("queued") if unknown.is_some() && download.progress().is_none() => (
            Activity::Unknown,
            Some("it has no size, so it has no metadata yet"),
        ),
        Some("queued") => (Activity::Waiting, Some("it waits in the download client")),
        Some("paused") => (
            Activity::Paused,
            Some("it is paused in the download client"),
        ),
        Some("downloading") => (Activity::Downloading, None),
        _ => (
            Activity::Unknown,
            Some("the app does not say what the download client does"),
        ),
    };
    let not_checked = unknown.map(|why| format!("whether it is stalled is not known: {why}"));
    let reason = match (words, not_checked) {
        (Some(words), Some(not_checked)) => Some(format!("{words}; {not_checked}")),
        (Some(words), None) => Some(words.to_owned()),
        (None, not_checked) => not_checked,
    };
    Doing { activity, reason }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_activity_has_a_declared_name() {
        assert_eq!(Activity::ALL.map(Activity::as_str), *Activity::NAMES);
    }
}
