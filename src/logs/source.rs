//! Where a log comes from: the app itself, a container, a cluster, the journal, a file, or a command of the user.

use std::borrow::Cow;
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::{Duration, Instant};

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::line::{self, Level, LineSplitter, Stamp};
use super::reader::{Extent, LogLine, OnLine, Reader};
use super::zone::{Clock, ZoneSource};
use crate::adapters::arr::ArrClient;
use crate::adapters::jackett;
use crate::adapters::plex::PlexClient;
use crate::adapters::plex::logs::LogBundle;
use crate::adapters::tdarr::TdarrClient;
use crate::core::app::App;
use crate::core::child::{self, ChildOutput, ChildSpec, Exit, Stream};
use crate::core::config::{Config, LogSource, LogSourceKind, Service};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::directory_of;
use crate::core::output::{redacted_words, shown_text};
use crate::core::redact::Redactor;
use crate::core::runtime::Runtime;

/// The end of a log, in which the newest line with a time is looked for.
const TAIL_BYTES: u64 = 256 << 10;
/// How much of the end of a file is read at most.
const MAX_FILE_BYTES: u64 = 256 << 20;
/// How much of the output of a command is kept. The newest lines are at its end.
const MAX_COMMAND_BYTES: usize = 64 << 20;
/// Docker writes the oldest line first, but its two streams arrive on their own. After this much of one stream, an
/// older line of the other one would be here.
const MAX_OLDEST_BYTES: usize = 1 << 20;
/// Plex can pack its log before the line about the request is in it. After this time the next log has that line.
const PLEX_LINE_DELAY: Duration = Duration::from_millis(200);
/// What a program says on stderr is only for the message.
const MAX_NOTE_BYTES: usize = 8 << 10;

/// What `logs <name>` can read.
#[derive(Clone, Copy)]
pub struct Target<'c> {
    pub name: &'c str,
    /// `None` for a source in `[logs.sources]`.
    pub service: Option<&'c Service>,
    /// `None` when neither the config nor the app has a log.
    source: Option<&'c LogSourceKind>,
    /// Of the source, or else of the service.
    time_zone: Option<&'c TimeZone>,
    timeout: Duration,
}

/// The names and values of a coverage in a JSON result.
pub type CoverageFields = [(&'static str, Value); 4];

/// How much of the wanted time the log covers, and how sure that is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coverage {
    pub zone_source: Option<ZoneSource>,
    /// False: the lines can be older than `--since`, because nobody knows when they were written.
    pub since_applied: bool,
    /// `None` when it can't be told.
    pub reaches_since: Option<bool>,
    pub oldest_at: Option<Timestamp>,
}

/// What the source has before the lines that were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    Nothing,
    /// Lines from before `since`.
    Older,
    Unknown,
}

impl Coverage {
    fn new(clock: &Clock, extent: Extent, since: Timestamp, before: Before) -> Self {
        // One line that passed without a check is enough to make the answer wrong.
        let zone_source = clock.zone_source().filter(|_| !extent.has_unknown_zone);
        let since_applied = zone_source.is_some();
        let oldest_at = extent.oldest.filter(|_| since_applied);
        let reaches_since = match (before, oldest_at) {
            _ if !since_applied => None,
            (Before::Older, _) => Some(true),
            (_, Some(oldest)) if oldest <= since => Some(true),
            (Before::Nothing, Some(_)) => Some(false),
            (Before::Unknown, _) | (_, None) => None,
        };
        Self {
            zone_source,
            since_applied,
            reaches_since,
            oldest_at,
        }
    }

    #[must_use]
    pub fn fields(&self) -> CoverageFields {
        Self::fields_of(Some(self))
    }

    /// Without a coverage each value is `null`.
    #[must_use]
    pub fn fields_of(coverage: Option<&Self>) -> CoverageFields {
        [
            (
                "time_zone_source",
                json!(
                    coverage
                        .and_then(|it| it.zone_source)
                        .map(ZoneSource::as_str)
                ),
            ),
            ("since_applied", json!(coverage.map(|it| it.since_applied))),
            (
                "reaches_since",
                json!(coverage.and_then(|it| it.reaches_since)),
            ),
            (
                "oldest_at",
                json!(
                    coverage
                        .and_then(|it| it.oldest_at)
                        .map(|time| time.to_string())
                ),
            ),
        ]
    }

    /// What a person must know to read the lines right.
    #[must_use]
    pub fn notes(&self) -> Vec<String> {
        if !self.since_applied {
            return vec![
                "! --since was not applied: some lines have no time, or its zone is not known. Set timezone on the service or the log source".to_owned(),
            ];
        }
        let mut notes = Vec::new();
        if self.zone_source == Some(ZoneSource::Derived) {
            notes.push("! The time zone is derived. Times from before a change of daylight saving time are one hour off. Set timezone on the service or the log source".to_owned());
        }
        match (self.reaches_since, self.oldest_at) {
            (Some(true), _) => {}
            (Some(false), Some(oldest)) => notes.push(format!(
                "! The log does not go back to --since. Its oldest line is from {oldest}"
            )),
            _ => notes.push("! Nobody can tell whether the log goes back to --since".to_owned()),
        }
        notes
    }
}

impl<'c> Target<'c> {
    /// The service or the source with this name.
    pub fn find(config: &'c Config, name: &str) -> Result<Self> {
        if let Some((name, source)) = config.logs.sources.get_key_value(name) {
            return Ok(Self::of_source(name, source));
        }
        config.service(name).map(Self::of_service).map_err(|error| {
            let sources: Vec<&str> = config.logs.sources.keys().map(String::as_str).collect();
            if sources.is_empty() {
                return error;
            }
            let hint = error.hint.clone().unwrap_or_default();
            Error::not_configured("There is no service and no log source with this name")
                .with_hint(format!("{hint}. Log sources: {}", sources.join(", ")))
        })
    }

    /// Everything that has a log: the services, then the sources.
    #[must_use]
    pub fn all(config: &'c Config) -> Vec<Self> {
        let services = config.services().map(Self::of_service);
        let sources = config
            .logs
            .sources
            .iter()
            .map(|(name, source)| Self::of_source(name, source));
        services
            .chain(sources)
            .filter(|target| target.source.is_some())
            .collect()
    }

    #[must_use]
    pub fn of_service(service: &'c Service) -> Self {
        let built_in = (!matches!(service.app, App::Transmission | App::Flaresolverr))
            .then_some(&LogSourceKind::Api);
        Self {
            name: &service.name,
            service: Some(service),
            source: match &service.logs {
                Some(LogSource {
                    kind: LogSourceKind::Api,
                    ..
                })
                | None => built_in,
                Some(source) => Some(&source.kind),
            },
            time_zone: service
                .logs
                .as_ref()
                .and_then(|logs| logs.time_zone.as_ref())
                .or(service.time_zone.as_ref()),
            timeout: service
                .logs
                .as_ref()
                .map_or(Duration::ZERO, |logs| logs.timeout),
        }
    }

    fn of_source(name: &'c str, source: &'c LogSource) -> Self {
        Self {
            name,
            service: None,
            source: Some(&source.kind),
            time_zone: source.time_zone.as_ref(),
            timeout: source.timeout,
        }
    }

    #[must_use]
    pub fn app(&self) -> Option<App> {
        self.service.map(|service| service.app)
    }

    /// Radarr or Sonarr, read over its own API.
    #[must_use]
    pub fn arr_api(&self) -> Option<&'c Service> {
        self.service.filter(|service| {
            matches!(service.app, App::Radarr | App::Sonarr)
                && self.source == Some(&LogSourceKind::Api)
        })
    }
}

/// Reads one log and gives each entry since `since`, without the secrets of any service.
pub fn read(
    runtime: &Runtime,
    target: &Target<'_>,
    since: Timestamp,
    on_line: &mut OnLine<'_>,
) -> Result<Coverage> {
    runtime.hide_all_secrets()?;
    let reading = Reading {
        runtime,
        target,
        since,
        now: runtime.now(),
    };
    let Some(source) = target.source else {
        return Err(no_log(target));
    };
    match (source, target.service) {
        (LogSourceKind::Api, Some(service)) => match service.app {
            App::Radarr | App::Sonarr => reading.arr_files(service, on_line),
            App::Plex => reading.plex_bundle(service, &mut |line, about| {
                if !about.is_from_mediactl {
                    on_line(line);
                }
            }),
            App::Jackett => reading.jackett(service, on_line),
            App::Tdarr => reading.tdarr(service, on_line),
            App::Transmission | App::Flaresolverr => Err(no_log(target)),
        },
        (LogSourceKind::Api, None) => Err(Error::internal("A source without an app has no API")),
        (LogSourceKind::File(path), _) => reading.file(path, on_line),
        (LogSourceKind::Command(argv), _) => reading.command(argv, on_line),
        (
            LogSourceKind::Docker(_)
            | LogSourceKind::Kubernetes { .. }
            | LogSourceKind::Journald(_),
            _,
        ) => reading.with_times(source, on_line),
    }
}

/// What a line of the Plex log has to do with the requests of this run for that log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlexLine {
    /// It is about one of them. That is no use of the server.
    pub is_from_mediactl: bool,
    /// Plex had answered the last one that the log has.
    pub is_after_answer: bool,
}

pub type OnPlexLine<'a> = dyn FnMut(LogLine, PlexLine) + 'a;

/// Reads the log of the Plex server from Plex itself, also when `logs` of the service names another source.
pub fn read_plex(
    runtime: &Runtime,
    service: &Service,
    since: Timestamp,
    on_line: &mut OnPlexLine<'_>,
) -> Result<Coverage> {
    runtime.hide_all_secrets()?;
    let reading = Reading {
        runtime,
        target: &Target::of_service(service),
        since,
        now: runtime.now(),
    };
    reading.plex_bundle(service, on_line)
}

fn no_log(target: &Target<'_>) -> Error {
    let name = target.name;
    let title = target.app().map_or("", App::title);
    Error::not_configured(format!(
        "{title} gives no log over HTTP, and {name} has no log source"
    ))
    .with_hint(format!(
        "Set one in the config, for example: [services.{name}] logs = {{ docker = \"{name}\" }}"
    ))
}

struct Reading<'a, 'h> {
    runtime: &'a Runtime<'h>,
    target: &'a Target<'a>,
    since: Timestamp,
    now: Timestamp,
}

impl Reading<'_, '_> {
    fn reader<'r>(&'r self, clock: &'r Clock) -> Reader<'r> {
        Reader::new(clock, self.since, self.now, &self.runtime.redactor)
    }

    fn arr_files(&self, service: &Service, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let client = ArrClient::new(self.runtime, service)?;
        let files = client.log_files()?;
        let Some((newest, rotated)) = files.split_last() else {
            let nothing = Extent::default();
            return Ok(Coverage::new(
                &Clock::Timeless,
                nothing,
                self.since,
                Before::Nothing,
            ));
        };
        let last = client.log_file(newest)?;
        // The app gives the time of the last write in UTC. The date of the answer would not do: the newest line of an
        // idle app can be hours old, and then any zone could be right.
        let clock = Clock::choose(
            newest_local_stamp(&last.body, self.now),
            self.target.time_zone,
            Some(newest.last_write_time),
        );
        let is_known = clock.zone_source().is_some();
        // A minute more, because the time of a file has no exact order with the time in its last line.
        let too_old = self
            .since
            .checked_sub(SignedDuration::from_mins(1))
            .unwrap_or(Timestamp::MIN);
        let is_wanted = |time: Timestamp| !is_known || time >= too_old;
        let mut reader = self.reader(&clock);
        let mut before = Before::Nothing;
        for file in rotated {
            if !is_wanted(file.last_write_time) {
                before = Before::Older;
                continue;
            }
            let mut stream = client.stream_log_file(file)?;
            let mut buffer = vec![0; 64 << 10];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => reader.feed(&buffer[..count], on_line),
                    Err(_) => return Err(stream.error()),
                }
            }
            reader.feed(b"\n", on_line);
        }
        reader.feed(&last.body, on_line);
        let extent = reader.finish(on_line);
        Ok(Coverage::new(&clock, extent, self.since, before))
    }

    fn plex_bundle(&self, service: &Service, on_line: &mut OnPlexLine<'_>) -> Result<Coverage> {
        let (mut bundle, tail) = self.plex_logs(service)?;
        // Plex logs our own request, so that line was written when Plex answered. Without it, for example when debug
        // logging is off, the newest line of an idle server can be hours old, and then any zone could be right. The
        // mark is new for each run, because the request of an earlier run would give a wrong zone too.
        let own = self.own_line(&bundle, &tail);
        let clock = Clock::choose(
            own.map(|(stamp, _)| stamp)
                .or_else(|| newest_stamp(&tail, self.now)),
            self.target.time_zone,
            own.map(|(_, answered_at)| answered_at),
        );
        let mut reader = self.reader(&clock);
        let requests = bundle.own_requests.clone();
        let mut own_prefixes: Vec<String> = Vec::new();
        let mut answered_at = None;
        let mut on_line = |line: LogLine| {
            let own = requests
                .iter()
                .find(|request| line.text.contains(&request.mark));
            if let Some(request) = own {
                own_prefixes.extend(request_prefix(&line.text));
                answered_at = request.answered_at;
            }
            // Further lines about a request have its number, and no newer request has it yet.
            let is_from_mediactl =
                own.is_some() || own_prefixes.iter().any(|prefix| line.text.contains(prefix));
            // The `Date` of an answer has no part of a second.
            let is_after_answer = line.time.zip(answered_at).is_some_and(|(time, answered)| {
                time.duration_since(answered) >= SignedDuration::from_secs(1)
            });
            let about = PlexLine {
                is_from_mediactl,
                is_after_answer,
            };
            on_line(line, about);
        };
        bundle.read(&mut |bytes| reader.feed(bytes, &mut on_line))?;
        let extent = reader.finish(&mut on_line);
        Ok(Coverage::new(&clock, extent, self.since, Before::Nothing))
    }

    /// The log of Plex and its end. It asks a second time when only the line about our own request is missing.
    fn plex_logs(&self, service: &Service) -> Result<(LogBundle, Vec<u8>)> {
        let started = Instant::now();
        let client = PlexClient::new(self.runtime, service)?;
        let mut bundle = client.log_bundle()?;
        let tail = bundle.tail()?;
        if !self.misses_own_line(&bundle, &tail) {
            return Ok((bundle, tail));
        }
        let left = || service.timeout.saturating_sub(started.elapsed());
        if left() <= PLEX_LINE_DELAY || !self.runtime.pause(PLEX_LINE_DELAY) {
            return Ok((bundle, tail));
        }
        // The first log is still good without the line, so a failure here is no failure of the command.
        let newer = client
            .newer_log_bundle(&bundle, left())
            .and_then(|mut newer| Ok((newer.tail()?, newer)));
        Ok(newer.map_or((bundle, tail), |(tail, newer)| (newer, tail)))
    }

    /// Whether a second look can help. Without debug logging Plex logs no request at all, and never will.
    fn misses_own_line(&self, bundle: &LogBundle, tail: &[u8]) -> bool {
        let was_marked = bundle
            .own_requests
            .iter()
            .any(|request| request.answered_at.is_some());
        let logs_requests = || {
            let is_request = |_, text: &str| text.contains("Request: ");
            newest_line(tail, self.now, &is_request).is_some()
        };
        self.target.time_zone.is_none()
            && was_marked
            && self.own_line(bundle, tail).is_none()
            && logs_requests()
    }

    /// The time in the line about a request of this run, and when Plex answered that request. A second log often has
    /// only the line about the first request.
    fn own_line(&self, bundle: &LogBundle, tail: &[u8]) -> Option<(Stamp, Timestamp)> {
        bundle.own_requests.iter().rev().find_map(|request| {
            let answered_at = request.answered_at?;
            let is_own = |_, text: &str| text.contains("Request: ") && text.contains(&request.mark);
            Some((newest_line(tail, self.now, &is_own)?, answered_at))
        })
    }

    fn jackett(&self, service: &Service, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let entries = jackett::logs::entries(self.runtime, service)?;
        let clock = Clock::Zoned { local: None };
        let mut reader = self.reader(&clock);
        for entry in entries {
            reader.push(
                entry.when,
                Level::parse(&entry.level),
                &entry.message,
                on_line,
            );
        }
        let extent = reader.finish(on_line);
        Ok(Coverage::new(&clock, extent, self.since, Before::Nothing))
    }

    fn tdarr(&self, service: &Service, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let client = TdarrClient::new(self.runtime, service)?;
        let answer = client.server_log()?;
        // Tdarr gives the end of its log, and that can start in the middle of a line.
        let first = answer.body.split(|byte| *byte == b'\n').next();
        let log = if first.is_some_and(|line| first_stamp(line, self.now).is_none()) {
            after_first_line(&answer.body)
        } else {
            &answer.body
        };
        // An idle Tdarr writes about one line an hour, so the date of the answer tells nothing about the newest line.
        let clock = Clock::choose_by_app(
            newest_local_stamp(log, self.now),
            self.target.time_zone,
            || client.local_time(),
        );
        Ok(self.bytes(&clock, log, on_line))
    }

    fn bytes(&self, clock: &Clock, log: &[u8], on_line: &mut OnLine<'_>) -> Coverage {
        let mut reader = self.reader(clock);
        reader.feed(log, on_line);
        let extent = reader.finish(on_line);
        Coverage::new(clock, extent, self.since, Before::Nothing)
    }

    /// Reads a file from its end, so a huge one costs no more than the wanted part.
    fn file(&self, path: &Path, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let problem = |reason: String| {
            Error::not_configured(format!(
                "The log file {} can't be read ({reason})",
                path.display()
            ))
        };
        let failed = |error: std::io::Error| problem(error.kind().to_string());
        // Before the open, which would wait forever for the other side of a pipe.
        if !fs::metadata(path).map_err(failed)?.is_file() {
            return Err(problem("it is not a file".to_owned()));
        }
        let mut file = File::open(path).map_err(failed)?;
        let metadata = file.metadata().map_err(failed)?;
        let length = metadata.len();
        let written = metadata
            .modified()
            .ok()
            .and_then(|time| Timestamp::try_from(time).ok());
        let tail =
            read_part(&mut file, length.saturating_sub(TAIL_BYTES), TAIL_BYTES).map_err(failed)?;
        let clock = Clock::choose_for_file(
            newest_stamp(&tail, self.now),
            self.target.time_zone,
            written,
            &self.runtime.time_zone,
        );

        let mut window = 4 * TAIL_BYTES;
        let start = loop {
            let start = length.saturating_sub(window);
            if start == 0 || window >= MAX_FILE_BYTES {
                break start;
            }
            let head = read_part(&mut file, start, TAIL_BYTES).map_err(failed)?;
            let first = first_stamp(after_first_line(&head), self.now);
            let time = first.and_then(|stamp| clock.resolve(stamp, None));
            if time.is_some_and(|time| time < self.since) {
                break start;
            }
            window *= 4;
        };
        file.seek(SeekFrom::Start(start)).map_err(failed)?;
        let mut rest = file.take(length - start);
        let mut reader = self.reader(&clock);
        let mut buffer = vec![0; 64 << 10];
        let mut is_inside_line = start > 0;
        loop {
            let count = rest.read(&mut buffer).map_err(failed)?;
            if count == 0 {
                break;
            }
            let mut bytes = &buffer[..count];
            if is_inside_line {
                bytes = after_first_line(bytes);
                is_inside_line = bytes.is_empty();
            }
            reader.feed(bytes, on_line);
        }
        let extent = reader.finish(on_line);
        Ok(Coverage::new(&clock, extent, self.since, Before::Nothing))
    }

    /// The output of a command of the user. Nothing tells when it wrote its newest line, so local times stay unknown
    /// unless the source or the service has a `timezone`.
    fn command(&self, argv: &[String], on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let mut log = Vec::new();
        let mut note = Note::default();
        let mut is_cut = false;
        let output = self.run(argv, &mut |stream, chunk| match stream {
            Stream::Stdout => is_cut |= append_tail(&mut log, chunk, MAX_COMMAND_BYTES),
            Stream::Stderr => note.append(chunk),
        })?;
        self.require_success(argv, &output, &note)?;
        let log = last_lines(&log, is_cut, MAX_COMMAND_BYTES);
        let clock = Clock::choose(newest_stamp(log, self.now), self.target.time_zone, None);
        Ok(self.bytes(&clock, log, on_line))
    }

    /// Docker, Kubernetes and journald: each line has a time with its zone, and the program drops the older ones.
    fn with_times(&self, source: &LogSourceKind, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let clock = Clock::Zoned { local: None };
        // Docker gives what the app wrote to stderr on stderr. The others say only something about themselves there.
        let has_stderr = matches!(source, LogSourceKind::Docker(_));
        let argv = argv(source, Some(self.since));
        let mut stdout = self.reader(&clock).with_time_on_each_line();
        let mut stderr = self.reader(&clock).with_time_on_each_line();
        let mut note = Note::default();
        let mut count = 0_u64;
        let output = self.run(&argv, &mut |stream, chunk| {
            let mut counted = |line: LogLine| {
                count += 1;
                on_line(line);
            };
            match stream {
                Stream::Stdout => stdout.feed(chunk, &mut counted),
                Stream::Stderr => {
                    note.append(chunk);
                    if has_stderr {
                        stderr.feed(chunk, &mut counted);
                    }
                }
            }
        })?;
        self.require_success(&argv, &output, &note)?;
        let mut counted = |line: LogLine| {
            count += 1;
            on_line(line);
        };
        let ends = [stdout.finish(&mut counted), stderr.finish(&mut counted)];
        if count == 0 {
            self.require_journal_access(source, &note)?;
        }
        let oldest = self.oldest(source);
        let extent = Extent {
            oldest: ends.iter().filter_map(|end| end.oldest).chain(oldest).min(),
            has_unknown_zone: ends.iter().any(|end| end.has_unknown_zone),
        };
        // The program was asked for the lines since `since`, so those alone don't tell what else there is.
        let before = match oldest {
            Some(_) => Before::Nothing,
            None => Before::Unknown,
        };
        Ok(Coverage::new(&clock, extent, self.since, before))
    }

    /// The time of the first line that the source still has. The program is stopped as soon as that is known.
    fn oldest(&self, source: &LogSourceKind) -> Option<Timestamp> {
        let argv = argv(source, None);
        let has_stderr = matches!(source, LogSourceKind::Docker(_));
        let mut splitters = [LineSplitter::default(), LineSplitter::default()];
        let mut first: [Option<Timestamp>; 2] = [None, None];
        let mut bytes_after_first = 0;
        let result = self.spec(&argv, &mut |spec| {
            child::run_until(spec, &mut |stream, chunk| {
                let index = match stream {
                    Stream::Stdout => 0,
                    Stream::Stderr if has_stderr => 1,
                    Stream::Stderr => return ControlFlow::Continue(()),
                };
                if first.iter().any(Option::is_some) {
                    bytes_after_first += chunk.len();
                }
                if first[index].is_none() {
                    splitters[index].feed(chunk, &mut |raw, _| {
                        let text = line::clean(raw);
                        if let Some((Stamp::Zoned(time), _)) = line::split_stamp(&text, self.now) {
                            first[index] = first[index].or(Some(time));
                        }
                    });
                }
                let is_known = match first {
                    [Some(_), Some(_)] => true,
                    [None, None] => false,
                    _ => !has_stderr || bytes_after_first >= MAX_OLDEST_BYTES,
                };
                if is_known {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
        });
        // The log itself was read. Without this answer nobody knows how far back it goes, and the result says so.
        result.ok()?;
        first.into_iter().flatten().min()
    }

    fn run(
        &self,
        argv: &[String],
        on_output: &mut dyn FnMut(Stream, &[u8]),
    ) -> Result<ChildOutput> {
        self.spec(argv, &mut |spec| child::run_streaming(spec, on_output))
    }

    fn spec<T>(
        &self,
        argv: &[String],
        run: &mut dyn FnMut(&ChildSpec<'_>) -> Result<T>,
    ) -> Result<T> {
        let config_file = self.runtime.config_file()?;
        run(&ChildSpec {
            argv,
            env: &self.runtime.child_env(),
            config_dir: directory_of(&config_file),
            timeout: self.target.timeout,
            max_output_bytes: 0,
        })
    }

    fn require_success(&self, argv: &[String], output: &ChildOutput, note: &Note) -> Result<()> {
        let program = argv.first().map_or("", String::as_str);
        let name = self.target.name;
        let reason = match output.exit {
            Exit::Code(0) => return Ok(()),
            Exit::TimedOut => {
                return Err(Error::new(
                    ErrorKind::Timeout,
                    format!(
                        "{program} did not give the log of {name} within {} s",
                        self.target.timeout.as_secs()
                    ),
                )
                .with_hint(
                    "Ask for less with --since, or set timeout_seconds of the log source.",
                ));
            }
            Exit::Code(code) => format!("ended with exit code {code}"),
            Exit::Signal(signal) => format!("was stopped by signal {signal}"),
        };
        let words = note
            .last_words(&self.runtime.redactor)
            .map(|words| format!(": {words}"))
            .unwrap_or_default();
        Err(Error::new(
            ErrorKind::BadResponse,
            format!("Cannot read the log of {name}, because {program} {reason}{words}"),
        ))
    }

    /// journalctl succeeds when the user may not read the journal. Then "no lines" would look like "no errors".
    fn require_journal_access(&self, source: &LogSourceKind, note: &Note) -> Result<()> {
        let note = note.text();
        let is_refused = ["not seeing messages from", "insufficient permissions"]
            .iter()
            .any(|words| note.contains(words));
        if matches!(source, LogSourceKind::Journald(_)) && is_refused {
            return Err(Error::new(
                ErrorKind::Auth,
                format!("This user may not read the journal of {}", self.target.name),
            )
            .with_hint("Add the user to the group systemd-journal, then log in again."));
        }
        Ok(())
    }
}

/// Without `since`, the whole log.
fn argv(source: &LogSourceKind, since: Option<Timestamp>) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut add = |more: &[&str]| words.extend(more.iter().map(ToString::to_string));
    match source {
        LogSourceKind::Docker(name) => {
            add(&["docker", "logs", "--timestamps"]);
            if let Some(since) = since {
                add(&["--since", &since.to_string()]);
            }
            add(&[name]);
        }
        LogSourceKind::Kubernetes {
            namespace,
            target,
            context,
            kubeconfig,
        } => {
            add(&["kubectl"]);
            if let Some(path) = kubeconfig {
                add(&["--kubeconfig", &path.to_string_lossy()]);
            }
            if let Some(context) = context {
                add(&["--context", context]);
            }
            add(&["--namespace", namespace, "logs", target, "--timestamps"]);
            if let Some(since) = since {
                add(&["--since-time", &since.to_string()]);
            }
        }
        LogSourceKind::Journald(unit) => {
            add(&[
                "journalctl",
                "--unit",
                unit,
                "--output",
                "short-iso-precise",
            ]);
            add(&["--no-pager"]);
            if let Some(since) = since {
                add(&["--since", &format!("@{}", since.as_second())]);
            }
        }
        LogSourceKind::Api | LogSourceKind::File(_) | LogSourceKind::Command(_) => {}
    }
    words
}

fn newest_stamp(log: &[u8], now: Timestamp) -> Option<Stamp> {
    newest_line(log, now, &|_, _| true)
}

/// For an app that writes its times without a zone. A line inside a message can start with a time that has one, and
/// that line must not decide for the whole log.
fn newest_local_stamp(log: &[u8], now: Timestamp) -> Option<Stamp> {
    newest_line(log, now, &|stamp, _| matches!(stamp, Stamp::Local(_)))
        .or_else(|| newest_stamp(log, now))
}

/// How further lines about a request start, ` - [Req#1a] `, from its line `Request: [...] GET /x (2 live) #1a`.
fn request_prefix(line: &str) -> Option<String> {
    let (_, number) = line.split_once(" live) #")?;
    let end = number
        .find(|character: char| !character.is_ascii_hexdigit())
        .unwrap_or(number.len());
    (end > 0).then(|| format!(" - [Req#{}] ", &number[..end]))
}

/// The time of the last line that has one and that is wanted.
fn newest_line(
    log: &[u8],
    now: Timestamp,
    is_wanted: &dyn Fn(Stamp, &str) -> bool,
) -> Option<Stamp> {
    let start = log.len().saturating_sub(usize::try_from(TAIL_BYTES).ok()?);
    log[start..].rsplit(|byte| *byte == b'\n').find_map(|raw| {
        let text = line::clean(&raw[..raw.len().min(line::MAX_LINE_BYTES)]);
        let (stamp, _) = line::split_stamp(&text, now)?;
        is_wanted(stamp, &text).then_some(stamp)
    })
}

fn first_stamp(log: &[u8], now: Timestamp) -> Option<Stamp> {
    log.split(|byte| *byte == b'\n').find_map(|raw| {
        let text = line::clean(&raw[..raw.len().min(line::MAX_LINE_BYTES)]);
        Some(line::split_stamp(&text, now)?.0)
    })
}

fn after_first_line(bytes: &[u8]) -> &[u8] {
    match bytes.iter().position(|byte| *byte == b'\n') {
        Some(end) => &bytes[end + 1..],
        None => &[],
    }
}

fn read_part(file: &mut File, start: u64, length: u64) -> std::io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(start))?;
    let mut part = Vec::new();
    file.take(length).read_to_end(&mut part)?;
    Ok(part)
}

/// Keeps the end, for `last_lines`. Returns whether that must drop something.
pub fn append_tail(buffer: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    buffer.extend_from_slice(chunk);
    let is_over = buffer.len() > limit;
    // Not at each piece, because moving the rest costs time.
    if buffer.len() > 2 * limit {
        buffer.drain(..buffer.len() - limit);
    }
    is_over
}

/// The last `limit` bytes of what `append_tail` kept. The first line of a cut text can start inside a secret, which
/// nothing would recognize, so it is dropped.
#[must_use]
pub fn last_lines(buffer: &[u8], is_cut: bool, limit: usize) -> &[u8] {
    let end = &buffer[buffer.len().saturating_sub(limit)..];
    if is_cut { after_first_line(end) } else { end }
}

/// The end of what a program printed about itself.
#[derive(Default)]
struct Note {
    bytes: Vec<u8>,
    is_cut: bool,
}

impl Note {
    fn append(&mut self, chunk: &[u8]) {
        self.is_cut |= append_tail(&mut self.bytes, chunk, MAX_NOTE_BYTES);
    }

    fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(last_lines(&self.bytes, self.is_cut, MAX_NOTE_BYTES))
    }

    /// `redactor` knows the secrets of every service, as for each line of a log.
    fn last_words(&self, redactor: &Redactor) -> Option<String> {
        let text = shown_text(&self.text(), redactor);
        let last = text.lines().rev().find(|line| !line.trim().is_empty())?;
        Some(redacted_words(last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_output_over_the_limit_loses_its_start() {
        let kept = |pieces: &[&str]| {
            let mut buffer = Vec::new();
            let mut is_cut = false;
            for piece in pieces {
                is_cut |= append_tail(&mut buffer, piece.as_bytes(), 10);
            }
            String::from_utf8(last_lines(&buffer, is_cut, 10).to_vec()).unwrap()
        };
        assert_eq!(kept(&["one\n", "two\n"]), "one\ntwo\n");
        assert_eq!(kept(&["one\ntwo\n", "3\n"]), "one\ntwo\n3\n");
        // More than the limit, and not yet enough for `append_tail` to drop anything.
        assert_eq!(kept(&["one\ntwo\n", "three\n"]), "three\n");
        assert_eq!(kept(&["one\ntwo\nthree\n", "four\n", "five\n"]), "five\n");
    }
}
