//! Where a log comes from: the app itself, a container, a cluster, the journal, a file, or a command of the user.

use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::Duration;

use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::line::{self, Level, LineSplitter, Stamp};
use super::reader::{LogLine, OnLine, Reader};
use super::zone::{Clock, ZoneSource};
use crate::adapters::arr::ArrClient;
use crate::adapters::jackett;
use crate::adapters::plex::PlexClient;
use crate::adapters::tdarr::TdarrClient;
use crate::core::app::App;
use crate::core::child::{self, ChildOutput, ChildSpec, Exit, Stream};
use crate::core::config::{Config, LogSource, LogSourceKind, Service};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::directory_of;
use crate::core::output::app_words;
use crate::core::runtime::Runtime;

/// The end of a log, in which the newest line with a time is looked for.
const TAIL_BYTES: u64 = 256 << 10;
/// How much of the end of a file is read at most.
const MAX_FILE_BYTES: u64 = 256 << 20;
/// How much of the output of a command is kept. The newest lines are at its end.
const MAX_COMMAND_BYTES: usize = 64 << 20;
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

impl Coverage {
    /// `has_older`: the source has lines before `since` that were not read.
    fn new(clock: &Clock, oldest: Option<Timestamp>, since: Timestamp, has_older: bool) -> Self {
        let since_applied = clock.zone_source().is_some();
        let reaches = match oldest {
            _ if !since_applied => None,
            _ if has_older => Some(true),
            Some(oldest) => Some(oldest <= since),
            None => None,
        };
        Self {
            zone_source: clock.zone_source(),
            since_applied,
            reaches_since: reaches,
            oldest_at: oldest.filter(|_| since_applied),
        }
    }

    #[must_use]
    pub fn fields(&self) -> CoverageFields {
        [
            (
                "time_zone_source",
                json!(self.zone_source.map(ZoneSource::as_str)),
            ),
            ("since_applied", json!(self.since_applied)),
            ("reaches_since", json!(self.reaches_since)),
            (
                "oldest_at",
                json!(self.oldest_at.map(|time| time.to_string())),
            ),
        ]
    }

    /// What a person must know to read the lines right.
    #[must_use]
    pub fn note(&self) -> Option<String> {
        if !self.since_applied {
            return Some(
                "! --since was not applied: the lines have no time, or its zone is not known. Set timezone on the service".to_owned(),
            );
        }
        match (self.reaches_since, self.oldest_at) {
            (Some(true), _) => None,
            (Some(false), Some(oldest)) => Some(format!(
                "! The log does not go back to --since. Its oldest line is from {oldest}"
            )),
            _ => Some("! Nobody can tell whether the log goes back to --since".to_owned()),
        }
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

    fn time_zone(&self) -> Option<&'c TimeZone> {
        self.service?.time_zone.as_ref()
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
            App::Plex => reading.plex_bundle(service, on_line),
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

/// Reads the log of the Plex server from Plex itself, also when `logs` of the service names another source.
pub fn read_plex(
    runtime: &Runtime,
    service: &Service,
    since: Timestamp,
    on_line: &mut OnLine<'_>,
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
            return Ok(Coverage::new(&Clock::Timeless, None, self.since, false));
        };
        let last = client.log_file(newest)?;
        // The app gives the time of the last write in UTC. The date of the answer would not do: the newest line of an
        // idle app can be hours old, and then any zone could be right.
        let clock = Clock::choose(
            newest_stamp(&last.body, self.now),
            self.target.time_zone(),
            Some(newest.last_write_time),
        );
        let is_known = clock.zone_source().is_some();
        // A minute more, because the time of a file has no exact order with the time in its last line.
        let too_old = self.since - SignedDuration::from_mins(1);
        let is_wanted = |time: Timestamp| !is_known || time >= too_old;
        let mut reader = self.reader(&clock);
        let mut has_older = false;
        for file in rotated {
            if !is_wanted(file.last_write_time) {
                has_older = true;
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
        let oldest = reader.finish(on_line);
        Ok(Coverage::new(&clock, oldest, self.since, has_older))
    }

    fn plex_bundle(&self, service: &Service, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let mut bundle = PlexClient::new(self.runtime, service)?.log_bundle()?;
        let tail = bundle.tail()?;
        // Plex logs our own request, so that line was written when Plex answered. Without it, for example when debug
        // logging is off, the newest line of an idle server can be hours old, and then any zone could be right.
        let own = newest_line(&tail, self.now, &|text| text.contains("/diagnostics/logs"));
        let written = own.and(bundle.answered_at);
        let clock = Clock::choose(
            own.or_else(|| newest_stamp(&tail, self.now)),
            self.target.time_zone(),
            written,
        );
        let mut reader = self.reader(&clock);
        bundle.read(&mut |bytes| reader.feed(bytes, on_line))?;
        let oldest = reader.finish(on_line);
        Ok(Coverage::new(&clock, oldest, self.since, false))
    }

    fn jackett(&self, service: &Service, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let entries = jackett::logs::entries(self.runtime, service)?;
        let clock = Clock::Zoned;
        let mut reader = self.reader(&clock);
        for entry in entries {
            reader.push(
                entry.when,
                Level::parse(&entry.level),
                &entry.message,
                on_line,
            );
        }
        let oldest = reader.finish(on_line);
        Ok(Coverage::new(&clock, oldest, self.since, false))
    }

    fn tdarr(&self, service: &Service, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let answer = TdarrClient::new(self.runtime, service)?.server_log()?;
        let clock = Clock::choose(
            newest_stamp(&answer.body, self.now),
            self.target.time_zone(),
            answer.date(),
        );
        Ok(self.bytes(&clock, &answer.body, on_line))
    }

    fn bytes(&self, clock: &Clock, log: &[u8], on_line: &mut OnLine<'_>) -> Coverage {
        let mut reader = self.reader(clock);
        reader.feed(log, on_line);
        let oldest = reader.finish(on_line);
        Coverage::new(clock, oldest, self.since, false)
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
        let clock = Clock::choose(
            newest_stamp(&tail, self.now),
            self.target.time_zone(),
            written,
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
        let oldest = reader.finish(on_line);
        Ok(Coverage::new(&clock, oldest, self.since, false))
    }

    /// The output of a command of the user. Nothing tells when it wrote its newest line, so local times stay unknown
    /// unless the service has a `timezone`.
    fn command(&self, argv: &[String], on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let mut log = Vec::new();
        let mut note = Vec::new();
        let mut is_cut = false;
        let output = self.run(argv, &mut |stream, chunk| match stream {
            Stream::Stdout => is_cut |= append_tail(&mut log, chunk, MAX_COMMAND_BYTES),
            Stream::Stderr => {
                append_tail(&mut note, chunk, MAX_NOTE_BYTES);
            }
        })?;
        self.require_success(argv, &output, &note)?;
        let log = if is_cut { after_first_line(&log) } else { &log };
        let clock = Clock::choose(newest_stamp(log, self.now), self.target.time_zone(), None);
        Ok(self.bytes(&clock, log, on_line))
    }

    /// Docker, Kubernetes and journald: each line has a time with its zone, and the program drops the older ones.
    fn with_times(&self, source: &LogSourceKind, on_line: &mut OnLine<'_>) -> Result<Coverage> {
        let clock = Clock::Zoned;
        // Docker gives what the app wrote to stderr on stderr. The others say only something about themselves there.
        let has_stderr = matches!(source, LogSourceKind::Docker(_));
        let argv = argv(source, Some(self.since));
        let mut stdout = self.reader(&clock).with_time_on_each_line();
        let mut stderr = self.reader(&clock).with_time_on_each_line();
        let mut note = Vec::new();
        let mut count = 0_u64;
        let output = self.run(&argv, &mut |stream, chunk| {
            let mut counted = |line: LogLine| {
                count += 1;
                on_line(line);
            };
            match stream {
                Stream::Stdout => stdout.feed(chunk, &mut counted),
                Stream::Stderr => {
                    append_tail(&mut note, chunk, MAX_NOTE_BYTES);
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
        let oldest = ends.into_iter().flatten().chain(self.oldest(source)).min();
        Ok(Coverage::new(&clock, oldest, self.since, false))
    }

    /// The time of the first line that the source still has. The program is stopped as soon as it gave one.
    fn oldest(&self, source: &LogSourceKind) -> Option<Timestamp> {
        let argv = argv(source, None);
        let has_stderr = matches!(source, LogSourceKind::Docker(_));
        let mut splitters = [LineSplitter::default(), LineSplitter::default()];
        let mut oldest = None;
        let result = self.spec(&argv, &mut |spec| {
            child::run_until(spec, &mut |stream, chunk| {
                let splitter = match stream {
                    Stream::Stdout => &mut splitters[0],
                    Stream::Stderr if has_stderr => &mut splitters[1],
                    Stream::Stderr => return ControlFlow::Continue(()),
                };
                splitter.feed(chunk, &mut |raw, _| {
                    if let Some((Stamp::Zoned(time), _)) =
                        line::split_stamp(&line::clean(raw), self.now)
                    {
                        oldest = Some(oldest.map_or(time, |known: Timestamp| known.min(time)));
                    }
                });
                match oldest {
                    Some(_) => ControlFlow::Break(()),
                    None => ControlFlow::Continue(()),
                }
            })
        });
        // The log itself was read. Without this answer nobody knows how far back it goes, and the result says so.
        result.ok()?;
        oldest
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
            env: &self.runtime.env,
            config_dir: directory_of(&config_file),
            timeout: self.target.timeout,
            max_output_bytes: 0,
        })
    }

    fn require_success(&self, argv: &[String], output: &ChildOutput, note: &[u8]) -> Result<()> {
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
        let words = last_words(note)
            .map(|words| format!(": {words}"))
            .unwrap_or_default();
        Err(Error::new(
            ErrorKind::BadResponse,
            format!("Cannot read the log of {name}, because {program} {reason}{words}"),
        ))
    }

    /// journalctl succeeds when the user may not read the journal. Then "no lines" would look like "no errors".
    fn require_journal_access(&self, source: &LogSourceKind, note: &[u8]) -> Result<()> {
        let note = String::from_utf8_lossy(note);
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
        } => {
            add(&["kubectl"]);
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
    newest_line(log, now, &|_| true)
}

/// The time of the last line that has one and that is wanted.
fn newest_line(log: &[u8], now: Timestamp, is_wanted: &dyn Fn(&str) -> bool) -> Option<Stamp> {
    let start = log.len().saturating_sub(usize::try_from(TAIL_BYTES).ok()?);
    log[start..].rsplit(|byte| *byte == b'\n').find_map(|raw| {
        let text = line::clean(&raw[..raw.len().min(line::MAX_LINE_BYTES)]);
        let (stamp, _) = line::split_stamp(&text, now)?;
        is_wanted(&text).then_some(stamp)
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

/// Keeps the end. Returns whether something was dropped.
pub fn append_tail(buffer: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    buffer.extend_from_slice(chunk);
    let is_over = buffer.len() > limit;
    // Not at each piece, because moving the rest costs time.
    if buffer.len() > 2 * limit {
        buffer.drain(..buffer.len() - limit);
    }
    is_over
}

/// The last line that a program printed about itself.
fn last_words(note: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(note);
    let last = text.lines().rev().find(|line| !line.trim().is_empty())?;
    Some(app_words(last))
}
