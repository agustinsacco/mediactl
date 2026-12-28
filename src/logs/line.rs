//! What one line of a log says: when, how bad, and what. Lines come from strangers, so none of this ever fails.

use std::sync::LazyLock;

use jiff::civil::{Date, DateTime, Time};
use jiff::{SignedDuration, Timestamp};
use regex::Regex;

use crate::core::output::printable;

/// More of one line than this is read and dropped.
pub const MAX_LINE_BYTES: usize = 16 << 10;

/// The invariant behind each `expect` in this file: the pattern is a constant, and a test uses it.
const CONSTANT_PATTERN: &str = "a constant pattern compiles";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warning,
    Error,
    Fatal,
}

impl Level {
    pub const NAMES: &'static [&'static str] =
        &["trace", "debug", "info", "warning", "error", "fatal"];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Fatal => "fatal",
        }
    }

    /// Reads the word that an app uses, in any case.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word.to_ascii_lowercase().as_str() {
            "trace" | "trc" | "verbose" => Self::Trace,
            "debug" | "dbg" => Self::Debug,
            "info" | "information" | "inf" | "notice" => Self::Info,
            "warn" | "warning" | "wrn" => Self::Warning,
            "error" | "err" => Self::Error,
            "fatal" | "critical" | "crit" | "crt" | "panic" => Self::Fatal,
            _ => return None,
        })
    }
}

/// The time at the start of a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stamp {
    /// With its zone.
    Zoned(Timestamp),
    /// In the zone of the app.
    Local(DateTime),
}

/// Puts the pieces of a log together to lines, and never holds more than `MAX_LINE_BYTES` of one.
#[derive(Default)]
pub struct LineSplitter {
    line: Vec<u8>,
    is_cut: bool,
}

impl LineSplitter {
    /// `on_line` gets each complete line, and whether its end was dropped.
    pub fn feed(&mut self, mut bytes: &[u8], on_line: &mut dyn FnMut(&[u8], bool)) {
        while let Some(end) = bytes.iter().position(|byte| *byte == b'\n') {
            self.append(&bytes[..end]);
            self.finish(on_line);
            bytes = &bytes[end + 1..];
        }
        self.append(bytes);
    }

    /// Gives the last line, which can have no line end.
    pub fn finish(&mut self, on_line: &mut dyn FnMut(&[u8], bool)) {
        if !self.line.is_empty() {
            on_line(&self.line, self.is_cut);
        }
        self.line.clear();
        self.is_cut = false;
    }

    fn append(&mut self, bytes: &[u8]) {
        let room = (MAX_LINE_BYTES - self.line.len()).min(bytes.len());
        self.line.extend_from_slice(&bytes[..room]);
        self.is_cut |= room < bytes.len();
    }
}

/// The text of a line without colours and control characters.
#[must_use]
pub fn clean(raw: &[u8]) -> String {
    static ESCAPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
            .expect(CONSTANT_PATTERN)
    });
    let text = String::from_utf8_lossy(raw);
    let mut shown = if text.contains('\u{1b}') {
        printable(&ESCAPE.replace_all(&text, ""))
    } else {
        printable(&text)
    };
    shown.truncate(shown.trim_end().len());
    shown
}

/// Splits the time from the start of a line. `now` gives the year to a format that has none.
#[must_use]
pub fn split_stamp(line: &str, now: Timestamp) -> Option<(Stamp, &str)> {
    // 2026-12-28 02:49:13.5|Info|..., [2026-12-28T02:48:15.995] [INFO] ..., 2026-12-27T21:19:12.123456789Z ...
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^\[?(\d{4}-\d\d-\d\d)[T ](\d\d:\d\d:\d\d)(?:[.,](\d{1,9})\d*)?(Z|[+-]\d\d:?\d\d)?(?:\]|\b|$)",
        )
        .expect(CONSTANT_PATTERN)
    });
    // Dec 28, 2026 02:48:10.227 [139999] INFO - ... from Plex, and Dec 28 02:48:10 host ... from syslog.
    static MONTH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"^(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) +(\d{1,2})(?:, (\d{4}))? (\d\d:\d\d:\d\d)(?:\.(\d{1,9}))?(?:\b|$)",
        )
        .expect(CONSTANT_PATTERN)
    });
    let first = line.bytes().next()?;
    let (stamp, end) = if first == b'[' || first.is_ascii_digit() {
        let found = ISO.captures(line)?;
        let date = Date::strptime("%Y-%m-%d", &found[1]).ok()?;
        let local = date.to_datetime(time_of(&found[2], found.get(3).map(|part| part.as_str()))?);
        let stamp = match found.get(4) {
            None => Stamp::Local(local),
            Some(offset) => Stamp::Zoned(with_offset(local, offset.as_str())?),
        };
        (stamp, found.get(0)?.end())
    } else if first.is_ascii_uppercase() {
        let found = MONTH.captures(line)?;
        let month = month_number(&found[1])?;
        let day = found[2].parse().ok()?;
        let time = time_of(&found[4], found.get(5).map(|part| part.as_str()))?;
        let local = match found.get(3) {
            Some(year) => Date::new(year.as_str().parse().ok()?, month, day)
                .ok()?
                .to_datetime(time),
            None => in_latest_year(month, day, time, now)?,
        };
        (Stamp::Local(local), found.get(0)?.end())
    } else {
        return None;
    };
    // Only one, because more spaces mean that the line belongs to the one above.
    let rest = &line[end..];
    Some((stamp, rest.strip_prefix([' ', '|']).unwrap_or(rest)))
}

fn month_number(name: &str) -> Option<i8> {
    let names = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let index = names.iter().position(|known| *known == name)?;
    i8::try_from(index + 1).ok()
}

fn time_of(clock: &str, fraction: Option<&str>) -> Option<Time> {
    let mut parts = clock.split(':').map(str::parse::<i8>);
    let mut next = || parts.next()?.ok();
    // Nine digits are nanoseconds.
    let nanoseconds = format!("{:0<9}", fraction.unwrap_or_default())
        .parse()
        .ok()?;
    Time::new(next()?, next()?, next()?, nanoseconds).ok()
}

fn with_offset(local: DateTime, offset: &str) -> Option<Timestamp> {
    let seconds = if offset == "Z" {
        0
    } else {
        let digits = offset[1..].replace(':', "");
        let hours: i64 = digits.get(..2)?.parse().ok()?;
        let minutes: i64 = digits.get(2..)?.parse().ok()?;
        let seconds = hours * 3600 + minutes * 60;
        if offset.starts_with('-') {
            -seconds
        } else {
            seconds
        }
    };
    as_utc(local)
        .checked_sub(SignedDuration::from_secs(seconds))
        .ok()
}

/// The time as if it were UTC, to compare and sort times whose zone is not known.
#[must_use]
pub fn as_utc(local: DateTime) -> Timestamp {
    // It fails only at the very end of year 9999.
    jiff::tz::Offset::UTC
        .to_timestamp(local)
        .unwrap_or(Timestamp::MAX)
}

/// The last such day that is not in the future. The app can be a day ahead of UTC.
fn in_latest_year(month: i8, day: i8, time: Time, now: Timestamp) -> Option<DateTime> {
    let latest = now.checked_add(SignedDuration::from_hours(24)).ok()?;
    let year = jiff::tz::Offset::UTC.to_datetime(latest).year();
    // 29 February can be up to 8 years back.
    (0..=8).find_map(|back| {
        let local = Date::new(year - back, month, day).ok()?.to_datetime(time);
        (as_utc(local) <= latest).then_some(local)
    })
}

/// The level at the start of a line, in the form of each app: `[1399] WARN - `, `Warn|`, `[WARN] `, `WARNING  `.
static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    let word = "trace|verbose|debug|info|information|notice|warn|warning|error|fatal|critical";
    let upper =
        "TRACE|VERBOSE|DEBUG|INFO|NOTICE|WARN|WARNING|ERROR|FATAL|CRITICAL|TRC|DBG|INF|WRN|ERR|CRT";
    Regex::new(&format!(
        r"^(?:\[(?:0x)?[0-9a-f]+\] )?(?:(?i:({word}) - )|(?i:({word})\|)|(?i:\[({word})\]:? *)|({upper})(?::| ) *)"
    ))
    .expect(CONSTANT_PATTERN)
});

/// How bad a line is. It has already lost its time.
#[must_use]
pub fn level_of(text: &str) -> Option<Level> {
    static FIELD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\b(?:level|severity|lvl)"?\s*[=:]\s*"?([A-Za-z]{3,11})\b"#)
            .expect(CONSTANT_PATTERN)
    });
    // systemd has no level in a line, and says only this when a unit fails.
    static BAD_WORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\b(?:ERROR|Error|error|FATAL|Fatal|fatal|\w*Exception|exception)\b|\bFailed (?:with result|to start)\b",
        )
        .expect(CONSTANT_PATTERN)
    });
    static WARNING_WORD: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(?:WARNING|Warning|warning|WARN|Warn|warn)\b").expect(CONSTANT_PATTERN)
    });
    let stated = |pattern: &Regex| {
        let found = pattern.captures(text)?;
        let word = found.iter().skip(1).flatten().next()?;
        Level::parse(word.as_str())
    };
    stated(&HEADER)
        .or_else(|| stated(&FIELD))
        .or_else(|| BAD_WORD.is_match(text).then_some(Level::Error))
        .or_else(|| WARNING_WORD.is_match(text).then_some(Level::Warning))
}

/// The line without the level and the number of the thread at its start.
#[must_use]
pub fn message_of(text: &str) -> &str {
    HEADER
        .find(text)
        .map_or(text, |header| &text[header.end()..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn now() -> Timestamp {
        "2027-01-02T12:00:00Z".parse().unwrap()
    }

    fn local(line: &str) -> Option<(String, String)> {
        match split_stamp(line, now())? {
            (Stamp::Local(time), rest) => Some((time.to_string(), rest.to_owned())),
            (Stamp::Zoned(time), rest) => Some((time.to_string(), rest.to_owned())),
        }
    }

    #[test]
    fn every_known_format_has_its_time() {
        for (line, time, rest) in [
            (
                "Dec 28, 2026 02:48:10.227 [1400] INFO - Plex",
                "2026-12-28T02:48:10.227",
                "[1400] INFO - Plex",
            ),
            (
                "2026-12-28 02:49:13.5|Fatal|RadarrErrorPipeline|Request Failed",
                "2026-12-28T02:49:13.5",
                "Fatal|RadarrErrorPipeline|Request Failed",
            ),
            (
                "[2026-12-28T02:48:15.995] [INFO] Tdarr_Server - x",
                "2026-12-28T02:48:15.995",
                "[INFO] Tdarr_Server - x",
            ),
            (
                "2026-06-15 12:00:00,123 INFO     Challenge solved",
                "2026-06-15T12:00:00.123",
                "INFO     Challenge solved",
            ),
            (
                "2026-12-28T02:55:31.7213471+05:30 x",
                "2026-12-27T21:25:31.7213471Z",
                "x",
            ),
            ("2026-06-15T12:00:00-0545 x", "2026-06-15T17:45:00Z", "x"),
            (
                "2026-06-15T12:00:00.123456789Z",
                "2026-06-15T12:00:00.123456789Z",
                "",
            ),
        ] {
            assert_eq!(
                local(line),
                Some((time.to_owned(), rest.to_owned())),
                "{line}"
            );
        }
        for line in [
            "",
            "   at System.Linq",
            "[v7.1.2.11103] System.InvalidOperationException",
            "2026-13-28 02:49:13 x",
            "2026-12-28 25:49:13 x",
            "2026-12-28 is a day",
            "Dec 32, 2026 02:48:10 x",
            "December 28, 2026 02:48:10 x",
            "[1400] INFO",
        ] {
            assert_eq!(local(line), None, "{line}");
        }
    }

    #[test]
    fn a_time_without_a_year_is_in_the_past() {
        for (line, expected) in [
            ("Dec 31 23:59:59 nas backup: done", "2026-12-31T23:59:59"),
            ("Jan  1 00:00:01 nas backup: done", "2027-01-01T00:00:01"),
            ("Jan  3 01:00:00 nas is ahead of UTC", "2027-01-03T01:00:00"),
            ("Feb 29 00:00:00 nas", "2024-02-29T00:00:00"),
        ] {
            assert_eq!(local(line).unwrap().0, expected, "{line}");
        }
    }

    #[test]
    fn the_level_is_where_each_app_writes_it() {
        for (text, level) in [
            ("[1399] WARN - Crash", Some(Level::Warning)),
            ("[1399] DEBUG - Error in a request", Some(Level::Debug)),
            ("[0x7f00ab] ERROR - x", Some(Level::Error)),
            ("Fatal|RadarrErrorPipeline|x", Some(Level::Fatal)),
            ("Info|X|1 Error found", Some(Level::Info)),
            ("[ERROR] Tdarr_Server - x", Some(Level::Error)),
            ("[Warn] DownloadMonitoringService: x", Some(Level::Warning)),
            ("WARNING  slow", Some(Level::Warning)),
            ("ERR rpc-server.cc:12 x", Some(Level::Error)),
            ("time=x level=error msg=y", Some(Level::Error)),
            (r#"{"level":"warn","msg":"x"}"#, Some(Level::Warning)),
            (
                "backup.service: Failed with result 'exit-code'.",
                Some(Level::Error),
            ),
            ("System.IO.IOException: gone", Some(Level::Error)),
            ("Found 0 errors", None),
            ("terror and forewarning", None),
            ("Information about a film", None),
        ] {
            assert_eq!(level_of(text), level, "{text}");
        }
        assert_eq!(message_of("[1399] WARN - Crash"), "Crash");
        assert_eq!(message_of("no level"), "no level");
    }

    #[test]
    fn a_line_is_whole_whatever_the_pieces_are_and_has_a_limit() {
        let mut lines = Vec::new();
        let mut splitter = LineSplitter::default();
        let mut keep = |line: &[u8], cut: bool| lines.push((line.to_vec(), cut));
        for piece in ["a", "b\nc\n", "\n", "d"] {
            splitter.feed(piece.as_bytes(), &mut keep);
        }
        splitter.feed(&vec![b'x'; MAX_LINE_BYTES], &mut keep);
        splitter.feed(b"more\nlast", &mut keep);
        splitter.finish(&mut keep);
        assert_eq!(lines[0], (b"ab".to_vec(), false));
        assert_eq!(lines[1], (b"c".to_vec(), false));
        assert_eq!((lines[2].0.len(), lines[2].1), (MAX_LINE_BYTES, true));
        assert_eq!(lines[3], (b"last".to_vec(), false));
    }

    #[test]
    fn a_line_has_no_control_characters() {
        assert_eq!(
            clean(b"\x1b[31;1mred\x1b[0m\x07 \x1b]0;title\x07x\xff\x1b[2J\r"),
            "red x\u{fffd}"
        );
    }

    proptest! {
        #[test]
        fn nothing_in_a_line_makes_it_panic(raw in proptest::collection::vec(any::<u8>(), 0..200), date in r"\[?[0-9]{4}-[0-9]{2}-[0-9]{2}[T ][0-9]{2}:[0-9]{2}:[0-9]{2}[.,]?[0-9]{0,12}[Z+-]?[0-9:]{0,5}.{0,5}") {
            for text in [clean(&raw), date] {
                let rest = split_stamp(&text, now()).map_or(text.as_str(), |(_, rest)| rest);
                let _ = (level_of(rest), message_of(rest));
            }
        }
    }
}
