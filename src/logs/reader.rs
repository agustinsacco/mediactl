//! Turns the raw text of a log into `LogLine`s since a time: joins the lines of a stack trace, hides secrets, and
//! notes how far back the log goes.

use jiff::{SignedDuration, Timestamp};

use super::line::{self, Level, LineSplitter, Stamp};
use super::zone::Clock;
use crate::core::redact::Redactor;

/// The end of a line that was cut can hold the beginning of a secret, which nothing would recognize. This much of it
/// is dropped after the known secrets are hidden.
const CUT_MARGIN_BYTES: usize = 4 << 10;
/// More lines of one stack trace than this are dropped.
const MAX_ENTRY_BYTES: usize = 16 << 10;
/// A program writes the lines of one message at once.
const SAME_MOMENT: SignedDuration = SignedDuration::from_millis(10);

/// One entry of a log, with the lines that belong to it. Its secrets are already hidden.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    /// `None` when the line has no time, or the zone of the log is not known.
    pub time: Option<Timestamp>,
    /// For the order of the lines and the time between two of them, also when the zone is not known.
    pub order: Timestamp,
    pub level: Option<Level>,
    /// Without the time, unless `time` is `None`.
    pub text: String,
    /// The line was too long, and its end is not in `text`.
    pub is_cut: bool,
}

/// What a reader has seen, also of lines before `since`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Extent {
    pub oldest: Option<Timestamp>,
    /// A line has a time whose zone is not known. It was given out, however old it is.
    pub has_unknown_zone: bool,
}

pub type OnLine<'a> = dyn FnMut(LogLine) + 'a;

/// Reads one stream of lines that are in the order of their time.
pub struct Reader<'a> {
    clock: &'a Clock,
    since: Timestamp,
    now: Timestamp,
    redactor: &'a Redactor,
    /// Every line has a time that the source added, so a stack trace is known by how its lines start.
    has_time_on_each_line: bool,
    splitter: LineSplitter,
    entries: Entries,
}

#[derive(Default)]
struct Entries {
    current: Option<LogLine>,
    /// The line above is older than `since`, so the lines that belong to it are not wanted either.
    is_skipping: bool,
    previous: Option<Timestamp>,
    extent: Extent,
}

impl<'a> Reader<'a> {
    pub fn new(clock: &'a Clock, since: Timestamp, now: Timestamp, redactor: &'a Redactor) -> Self {
        Self {
            clock,
            since,
            now,
            redactor,
            has_time_on_each_line: false,
            splitter: LineSplitter::default(),
            entries: Entries::default(),
        }
    }

    /// For Docker, Kubernetes and journald.
    #[must_use]
    pub fn with_time_on_each_line(mut self) -> Self {
        self.has_time_on_each_line = true;
        self
    }

    pub fn feed(&mut self, bytes: &[u8], on_line: &mut OnLine<'_>) {
        let mut splitter = std::mem::take(&mut self.splitter);
        splitter.feed(bytes, &mut |raw, is_cut| self.line(raw, is_cut, on_line));
        self.splitter = splitter;
    }

    /// Gives the last entry.
    pub fn finish(mut self, on_line: &mut OnLine<'_>) -> Extent {
        let mut splitter = std::mem::take(&mut self.splitter);
        splitter.finish(&mut |raw, is_cut| self.line(raw, is_cut, on_line));
        self.entries.flush(on_line);
        self.entries.extent
    }

    fn line(&mut self, raw: &[u8], is_cut: bool, on_line: &mut OnLine<'_>) {
        let text = line::clean(raw);
        if text.is_empty() {
            return;
        }
        match line::split_stamp(&text, self.now) {
            Some((Stamp::Zoned(time), rest))
                if self.has_time_on_each_line && self.entries.is_continued_by(time, rest) =>
            {
                self.entries.previous = Some(time);
                self.belongs_above(rest, is_cut);
            }
            Some((stamp, rest)) => {
                let level = level_behind_own_time(rest, self.now);
                self.entry(stamp, level, &text, rest, is_cut, on_line);
            }
            // journald and docker write notes of their own without a time.
            None if self.has_time_on_each_line => {}
            None if self.entries.previous.is_some() => self.belongs_above(&text, is_cut),
            // Nothing says when this was. With a known zone it is the end of an older line, whose start is gone.
            None if self.clock.zone_source().is_none() => {
                self.entries.flush(on_line);
                let (text, is_cut) = self.shown(&text, is_cut);
                on_line(LogLine {
                    time: None,
                    order: Timestamp::MIN,
                    level: line::level_of(&text),
                    text,
                    is_cut,
                });
            }
            None => {}
        }
    }

    /// Takes an entry that the app gives in parts and not as text.
    pub fn push(
        &mut self,
        time: Timestamp,
        level: Option<Level>,
        text: &str,
        on_line: &mut OnLine<'_>,
    ) {
        let is_cut = text.len() > MAX_ENTRY_BYTES;
        let end = text.floor_char_boundary(MAX_ENTRY_BYTES);
        let text = line::clean(&text.as_bytes()[..end]);
        self.entry(Stamp::Zoned(time), level, &text, &text, is_cut, on_line);
    }

    fn entry(
        &mut self,
        stamp: Stamp,
        level: Option<Level>,
        whole: &str,
        rest: &str,
        is_cut: bool,
        on_line: &mut OnLine<'_>,
    ) {
        self.entries.flush(on_line);
        let time = self.clock.resolve(stamp, self.entries.previous);
        let order = time.unwrap_or(match stamp {
            Stamp::Zoned(time) => time,
            Stamp::Local(local) => line::as_utc(local),
        });
        self.entries.previous = Some(order);
        let extent = &mut self.entries.extent;
        extent.oldest = extent.oldest.into_iter().chain(time).min();
        extent.has_unknown_zone |= time.is_none();
        self.entries.is_skipping = time.is_some_and(|time| time < self.since);
        if self.entries.is_skipping {
            return;
        }
        let (text, is_cut) = self.shown(if time.is_some() { rest } else { whole }, is_cut);
        self.entries.current = Some(LogLine {
            time,
            order,
            level,
            text,
            is_cut,
        });
    }

    fn belongs_above(&mut self, text: &str, is_cut: bool) {
        if self.entries.is_skipping {
            return;
        }
        let (text, is_cut) = self.shown(text, is_cut);
        let Some(entry) = &mut self.entries.current else {
            return;
        };
        if entry.text.len() + text.len() > MAX_ENTRY_BYTES {
            entry.is_cut = true;
            return;
        }
        entry.text.push('\n');
        entry.text.push_str(&text);
        entry.is_cut |= is_cut;
    }

    fn shown(&self, text: &str, is_cut: bool) -> (String, bool) {
        let mut shown = self.redactor.text(text);
        if is_cut {
            let end = shown.len().saturating_sub(CUT_MARGIN_BYTES);
            shown.truncate(shown.floor_char_boundary(end));
        }
        (shown, is_cut)
    }
}

impl Entries {
    fn flush(&mut self, on_line: &mut OnLine<'_>) {
        if let Some(entry) = self.current.take() {
            on_line(entry);
        }
    }

    /// Whether a line with this time and text is a further line of the message above, such as a stack trace. Some
    /// programs indent every line, so the start of a line alone does not tell it.
    fn is_continued_by(&self, time: Timestamp, text: &str) -> bool {
        let Some(previous) = self.previous else {
            return false;
        };
        let is_indented = text.starts_with([' ', '\t']);
        let is_at_once = time.duration_since(previous).abs() <= SAME_MOMENT;
        text.starts_with("--- End of ")
            || (is_indented && (is_at_once || text.trim_start().starts_with("at ")))
    }
}

/// Behind the time of Docker, the line of the app often has one more.
fn level_behind_own_time(text: &str, now: Timestamp) -> Option<Level> {
    line::level_of(line::split_stamp(text, now).map_or(text, |(_, rest)| rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logs::zone::ZoneSource;
    use jiff::tz::TimeZone;

    const NOW: &str = "2026-06-15T12:00:00Z";

    fn read(clock: &Clock, since: &str, log: &[u8], redactor: &Redactor) -> Vec<LogLine> {
        let mut lines = Vec::new();
        let mut reader = Reader::new(
            clock,
            since.parse().unwrap(),
            NOW.parse().unwrap(),
            redactor,
        );
        reader.feed(log, &mut |line| lines.push(line));
        reader.finish(&mut |line| lines.push(line));
        lines
    }

    fn amsterdam() -> Clock {
        Clock::Local {
            zone: TimeZone::get("Europe/Amsterdam").unwrap(),
            source: ZoneSource::Config,
        }
    }

    const LOG: &[u8] = b"   at the end of an older trace
2026-06-15 12:00:00.0|Error|Old|too old
   at Old.Method()
2026-06-15 13:30:00.0|Warn|New|with a trace

[v1] System.Exception: x
   at New.Method()
2026-06-15 13:40:00.0|Info|New|last";

    #[test]
    fn lines_without_a_time_belong_to_the_line_above() {
        let lines = read(&amsterdam(), "2026-06-15T11:00:00Z", LOG, &Redactor::new());
        let texts: Vec<&str> = lines.iter().map(|line| line.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Warn|New|with a trace\n[v1] System.Exception: x\n   at New.Method()",
                "Info|New|last"
            ]
        );
        assert_eq!(lines[0].level, Some(Level::Warning));
        assert_eq!(lines[0].time.unwrap().to_string(), "2026-06-15T11:30:00Z");
    }

    #[test]
    fn without_a_zone_every_line_stays_as_it_is() {
        let lines = read(&Clock::UnknownZone, NOW, LOG, &Redactor::new());
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().all(|line| line.time.is_none()));
        assert!(lines[2].text.starts_with("2026-06-15 13:30:00.0|Warn|"));
        assert!(lines[2].order > lines[1].order);
        let lines = read(&Clock::Timeless, NOW, b"one\nERROR two\n", &Redactor::new());
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].level, Some(Level::Error));
    }

    #[test]
    fn an_indented_line_of_a_container_belongs_to_the_line_above_for_10_ms() {
        let texts = |milliseconds: u32| -> Vec<String> {
            let log = format!(
                "2026-06-15T11:59:00.100Z ERROR x\n2026-06-15T11:59:00.{}Z   more\n",
                100 + milliseconds
            );
            let clock = Clock::Zoned { local: None };
            let redactor = Redactor::new();
            let (since, now) = (Timestamp::UNIX_EPOCH, NOW.parse().unwrap());
            let mut lines = Vec::new();
            let mut reader = Reader::new(&clock, since, now, &redactor).with_time_on_each_line();
            reader.feed(log.as_bytes(), &mut |line| lines.push(line.text));
            reader.finish(&mut |line| lines.push(line.text));
            lines
        };
        assert_eq!(texts(10), ["ERROR x\n  more"]);
        assert_eq!(texts(11), ["ERROR x", "  more"]);
    }

    #[test]
    fn the_rest_of_a_secret_at_the_cut_is_not_shown() {
        let redactor = Redactor::new();
        redactor.add("s3cret-0123456789");
        let mut log = b"2026-06-15T11:59:00Z ".to_vec();
        log.resize(line::MAX_LINE_BYTES - 10, b'x');
        log.extend_from_slice(b" s3cret-0123456789 and more\n");
        let lines = read(
            &Clock::Zoned { local: None },
            "2026-06-15T11:00:00Z",
            &log,
            &redactor,
        );
        assert!(lines[0].is_cut);
        assert!(!lines[0].text.contains("s3c"), "{}", lines[0].text);
        assert!(lines[0].text.len() > 8000);
    }

    #[test]
    fn a_trace_without_end_has_a_limit() {
        let mut log = b"2026-06-15T11:59:00Z ERROR x\n".to_vec();
        for _ in 0..10_000 {
            log.extend_from_slice(b"   at Some.Method()\n");
        }
        let lines = read(
            &Clock::Zoned { local: None },
            "2026-06-15T11:00:00Z",
            &log,
            &Redactor::new(),
        );
        assert_eq!(lines.len(), 1);
        assert!(lines[0].is_cut && lines[0].text.len() <= MAX_ENTRY_BYTES);
    }

    #[test]
    fn a_secret_that_an_invisible_character_splits_is_hidden() {
        let redactor = Redactor::new();
        redactor.add("s3cret-0123456789");
        let log = "2026-06-15T11:59:00Z key s3cret\u{202e}-01234\u{7}56789\n";
        let lines = read(
            &Clock::Zoned { local: None },
            "2026-06-15T11:00:00Z",
            log.as_bytes(),
            &redactor,
        );
        assert_eq!(lines[0].text, "key <redacted>");
    }
}
