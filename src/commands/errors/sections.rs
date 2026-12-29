//! Reads each section with the public function of the area that it belongs to.

use std::collections::HashSet;

use jiff::Timestamp;

use super::{Entry, Indexer, Kind};
use crate::adapters::adapter;
use crate::adapters::arr::ArrClient;
use crate::adapters::transmission::TransmissionClient;
use crate::commands::check::{CheckResult, run_checks};
use crate::commands::encode::{FailedEncode, failed_since, guarded_tdarr, warnings_since};
use crate::core::app::App;
use crate::core::config::{Config, Service};
use crate::core::error::Result;
use crate::core::output::{redacted_words, without_links};
use crate::core::runtime::Runtime;
use crate::logs::{Coverage, Target, errors_since};

/// Each of them costs a request for its report. The others are counted.
const MOST_ENCODES: usize = 40;

/// One place that is read on its own.
pub enum Section<'c> {
    Health(&'c Service),
    Queue(&'c Service),
    Torrents(&'c Service),
    Downloads(&'c Service),
    Encodes(&'c Service),
    Guard(&'c Service),
    Log(Target<'c>),
    Checks,
}

#[derive(Default)]
pub struct Found {
    pub entries: Vec<Entry>,
    /// Only for a log.
    pub coverage: Option<Coverage>,
}

/// The sections of the named services, or of everything in the config. Checks and log sources belong to no service, so
/// names leave them out.
pub fn all<'c>(config: &'c Config, names: &[String]) -> Result<Vec<Section<'c>>> {
    let has_more = !config.checks.is_empty() || !config.logs.sources.is_empty();
    let services: Vec<&Service> = if names.is_empty() && has_more {
        config.services().collect()
    } else {
        config.select_many(&App::ALL, names)?
    };
    let mut sections = Vec::new();
    for service in &services {
        match service.app {
            App::Radarr | App::Sonarr => sections.extend([
                Section::Health(service),
                Section::Queue(service),
                Section::Downloads(service),
            ]),
            // It has no health of its own. Without a login that works, each call counts for its lock.
            App::Transmission => sections.push(Section::Torrents(service)),
            App::Tdarr => sections.extend([Section::Health(service), Section::Encodes(service)]),
            App::Plex | App::Jackett | App::Flaresolverr => {
                sections.push(Section::Health(service));
            }
        }
    }
    let is_wanted = |service: &Service| services.iter().any(|wanted| wanted.name == service.name);
    sections.extend(
        guarded_tdarr(config)
            .filter(|tdarr| is_wanted(tdarr))
            .map(Section::Guard),
    );
    let targets = Target::all(config).into_iter();
    sections.extend(
        targets
            .filter(|target| target.service.map_or(names.is_empty(), is_wanted))
            .map(Section::Log),
    );
    if names.is_empty() && !config.checks.is_empty() {
        sections.push(Section::Checks);
    }
    Ok(sections)
}

impl Section<'_> {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Health(_) => Kind::Health,
            Self::Queue(_) => Kind::Queue,
            Self::Torrents(_) => Kind::Torrent,
            Self::Downloads(_) => Kind::Download,
            Self::Encodes(_) => Kind::Encode,
            Self::Guard(_) => Kind::Guard,
            Self::Log(_) => Kind::Log,
            Self::Checks => Kind::Check,
        }
    }

    /// The service or the log source. `None` for all checks together.
    pub fn service(&self) -> Option<&str> {
        match self {
            Self::Health(service)
            | Self::Queue(service)
            | Self::Torrents(service)
            | Self::Downloads(service)
            | Self::Encodes(service)
            | Self::Guard(service) => Some(&service.name),
            Self::Log(target) => Some(target.name),
            Self::Checks => None,
        }
    }

    pub fn read(&self, runtime: &Runtime, since: Timestamp) -> Result<Found> {
        let entries = match self {
            Self::Health(service) => self.health(runtime, service)?,
            Self::Queue(service) => self.queue(runtime, service)?,
            Self::Torrents(service) => self.torrents(runtime, service)?,
            Self::Downloads(service) => self.downloads(runtime, service, since)?,
            Self::Encodes(service) => self.encodes(runtime, service, since)?,
            Self::Guard(_) => self.guard(runtime, since)?,
            Self::Checks => self.checks(runtime)?,
            Self::Log(target) => return self.log(runtime, target, since),
        };
        Ok(Found {
            entries,
            coverage: None,
        })
    }

    /// `errors` reads the secrets of every service before any section, so the message can be cut after it is hidden. A link
    /// can hold a passkey that nobody recognizes, so only its host stays. `logs` has the whole line.
    fn entry(&self, runtime: &Runtime, group: &str, message: &str) -> Entry {
        Entry {
            service: self.service().unwrap_or_default().to_owned(),
            kind: self.kind(),
            group: group.to_owned(),
            message: redacted_words(&without_links(message, &runtime.redactor)),
            count: 1,
            last_at: None,
            torrent: None,
            indexer: None,
        }
    }

    fn health(&self, runtime: &Runtime, service: &Service) -> Result<Vec<Entry>> {
        let warnings = if matches!(service.app, App::Radarr | App::Sonarr) {
            // Its report would read the queue too, which is a section of its own.
            ArrClient::new(runtime, service)?.health_problems()?
        } else {
            adapter(service.app).report(runtime, service)?.warnings
        };
        Ok(warnings
            .iter()
            .map(|text| self.entry(runtime, text, text))
            .collect())
    }

    fn queue(&self, runtime: &Runtime, service: &Service) -> Result<Vec<Entry>> {
        let queue = ArrClient::new(runtime, service)?.queue()?;
        let stuck = queue.iter().filter(|download| download.is_stuck());
        Ok(stuck
            .map(|download| {
                let title = download.title.as_deref().unwrap_or("a download");
                let reason = if download.messages.is_empty() {
                    "the app gives no reason".to_owned()
                } else {
                    download.messages.join("; ")
                };
                let message = format!("{title}: {reason}");
                Entry {
                    torrent: download.download_id.as_deref().map(str::to_lowercase),
                    ..self.entry(runtime, &download.id.to_string(), &message)
                }
            })
            .collect())
    }

    /// One tracker that is down is one item, however many torrents it has. A stalled torrent is an item of its own. It is
    /// here and not with the queue, so that a wrong login reaches Transmission once in a run.
    fn torrents(&self, runtime: &Runtime, service: &Service) -> Result<Vec<Entry>> {
        let torrents = TransmissionClient::connect(runtime, service)?.torrents(runtime)?;
        Ok(torrents
            .iter()
            .filter_map(|torrent| {
                let entry = match (&torrent.error, torrent.stalled(service.stalled_after)) {
                    (Some(error), _) => {
                        self.entry(runtime, error, &format!("{error}: {}", torrent.name))
                    }
                    (None, Some(reason)) => {
                        let group = torrent.hash.as_deref().unwrap_or(&torrent.name);
                        let message = format!("stalled, {reason}: {}", torrent.name);
                        self.entry(runtime, group, &message)
                    }
                    (None, None) => return None,
                };
                Some(Entry {
                    torrent: torrent.hash.as_deref().map(str::to_lowercase),
                    ..entry
                })
            })
            .collect())
    }

    fn downloads(
        &self,
        runtime: &Runtime,
        service: &Service,
        since: Timestamp,
    ) -> Result<Vec<Entry>> {
        let events = ArrClient::new(runtime, service)?.history(since)?;
        // A season pack has an event for each episode.
        let mut seen = HashSet::new();
        let failed = events.iter().filter(|event| {
            event.kind == Some("failed")
                && !event.was_given_up()
                && event
                    .download_id
                    .as_ref()
                    .is_none_or(|download| seen.insert(download.clone()))
        });
        Ok(failed
            .map(|event| {
                let title = event.title.as_deref().unwrap_or("a download");
                let message = match &event.message {
                    Some(reason) => format!("{title}: {reason}"),
                    None => title.to_owned(),
                };
                Entry {
                    last_at: Some(event.at),
                    ..self.entry(runtime, title, &message)
                }
            })
            .collect())
    }

    fn encodes(
        &self,
        runtime: &Runtime,
        service: &Service,
        since: Timestamp,
    ) -> Result<Vec<Entry>> {
        let (failed, total) = failed_since(runtime, service, since, MOST_ENCODES)?;
        let mut entries: Vec<Entry> = failed
            .iter()
            .filter(|failed| !failed.was_only_cancelled())
            .map(|failed| self.encode(runtime, failed))
            .collect();
        let others = total - failed.len();
        if others > 0 {
            entries.push(Entry {
                count: others as u64,
                ..self.entry(
                    runtime,
                    "",
                    "older failed jobs, or cancelled ones: their reports were not read. See: mediactl encode errors",
                )
            });
        }
        Ok(entries)
    }

    fn encode(&self, runtime: &Runtime, failed: &FailedEncode) -> Entry {
        let cause = match &failed.cause {
            Ok(Some(cause)) => Some(cause.as_str()),
            Ok(None) | Err(_) => None,
        };
        let shown = match &failed.cause {
            Err(_) => "the report was not read",
            Ok(_) => cause.unwrap_or("unknown cause"),
        };
        Entry {
            last_at: failed.at,
            // Two unknown causes can be two causes.
            ..self.entry(
                runtime,
                cause.unwrap_or(&failed.file),
                &format!("{shown}: {}", failed.file),
            )
        }
    }

    fn guard(&self, runtime: &Runtime, since: Timestamp) -> Result<Vec<Entry>> {
        let warnings = warnings_since(runtime, since)?;
        Ok(warnings
            .iter()
            .map(|warning| Entry {
                count: warning.count,
                last_at: Some(warning.at),
                ..self.entry(runtime, &warning.text, &warning.text)
            })
            .collect())
    }

    fn checks(&self, runtime: &Runtime) -> Result<Vec<Entry>> {
        let results = run_checks(runtime, &[])?;
        let failed = results.iter().filter(|result| !result.passed);
        Ok(failed
            .map(|result| Entry {
                service: result.name.clone(),
                ..self.entry(runtime, &result.name, &check_message(result))
            })
            .collect())
    }

    fn log(&self, runtime: &Runtime, target: &Target<'_>, since: Timestamp) -> Result<Found> {
        let report = errors_since(runtime, target, since);
        if let Some(error) = report.problem {
            return Err(error);
        }
        let entries = report
            .groups
            .iter()
            .map(|group| Entry {
                count: group.count,
                last_at: group.last_at,
                indexer: group.indexer.as_ref().map(|id| Indexer {
                    id: id.clone(),
                    worth: (target.app() == Some(App::Jackett), group.level),
                    services: vec![target.name.to_owned()],
                    messages: 1,
                }),
                ..self.entry(runtime, &group.message, &group.message)
            })
            .collect();
        Ok(Found {
            entries,
            coverage: report.coverage,
        })
    }
}

/// The last line that it printed is mostly the reason.
fn check_message(result: &CheckResult) -> String {
    let last = result.output.lines().rev().find(|line| !line.is_empty());
    let reason = match (&result.problem, result.exit_code) {
        (Some(error), _) => error.message.clone(),
        (None, Some(code)) => format!("exit code {code}"),
        (None, None) => "it failed".to_owned(),
    };
    match last {
        Some(last) => format!("{reason}: {}", last.trim()),
        None => reason,
    }
}
