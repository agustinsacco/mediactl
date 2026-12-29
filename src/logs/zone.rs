//! Which zone the times of a log are in. A wrong answer moves `--since` by hours, so in doubt there is none.

use jiff::civil::DateTime;
use jiff::tz::{Offset, TimeZone};
use jiff::{SignedDuration, Timestamp};

use super::line::{Stamp, as_utc};

/// Every zone of the world is a multiple of this away from UTC.
const STEP_SECONDS: i64 = 15 * 60;
/// What a request and a slow clock may take.
const TOLERANCE_SECONDS: i64 = 2 * 60;
const FARTHEST_SECONDS: [i64; 2] = [-12 * 3600, 14 * 3600];

/// Where the zone of the times comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneSource {
    /// The times in the log have their zone.
    Source,
    /// `timezone` of the service.
    Config,
    /// A local time of the app, against the moment that it stands for.
    Derived,
}

impl ZoneSource {
    pub const NAMES: &'static [&'static str] = &["source", "config", "derived"];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Config => "config",
            Self::Derived => "derived",
        }
    }
}

/// How the times of one log are read.
#[derive(Debug, Clone)]
pub enum Clock {
    /// They have their zone. A line that has none is in `local`, if that is known.
    Zoned {
        local: Option<TimeZone>,
    },
    Local {
        zone: TimeZone,
        source: ZoneSource,
    },
    /// They have none, and nothing tells it.
    UnknownZone,
    /// The log has no times.
    Timeless,
}

impl Clock {
    /// `newest` is the time of the newest line, and `written` is when the app wrote that line, if that is known.
    #[must_use]
    pub fn choose(
        newest: Option<Stamp>,
        configured: Option<&TimeZone>,
        written: Option<Timestamp>,
    ) -> Self {
        Self::choose_with(newest, configured, |local| derive(local, written?))
    }

    /// For a file. `written` is its modification time, and a copy or a `touch` changes that. The difference would then
    /// look like any zone, so only the zone of this `machine` and UTC count, which nearly every program uses.
    #[must_use]
    pub fn choose_for_file(
        newest: Option<Stamp>,
        configured: Option<&TimeZone>,
        written: Option<Timestamp>,
        machine: &TimeZone,
    ) -> Self {
        Self::choose_with(newest, configured, |local| {
            let written = written?;
            let zone = derive(local, written)?;
            let offset = zone.to_offset(written);
            (offset == Offset::UTC || offset == machine.to_offset(written)).then_some(zone)
        })
    }

    /// For an app that tells its local time and the moment of its answer. `ask` is called only when the zone depends on
    /// it. The age of the newest line does not matter, but a zone that puts it in the future is wrong.
    #[must_use]
    pub fn choose_by_app(
        newest: Option<Stamp>,
        configured: Option<&TimeZone>,
        ask: impl FnOnce() -> Option<(DateTime, Timestamp)>,
    ) -> Self {
        Self::choose_with(newest, configured, |newest| {
            let (local, now) = ask()?;
            let zone = derive(local, now)?;
            let written = zone.to_timestamp(newest).ok()?;
            let is_past = written.as_second() - now.as_second() <= TOLERANCE_SECONDS;
            is_past.then_some(zone)
        })
    }

    fn choose_with(
        newest: Option<Stamp>,
        configured: Option<&TimeZone>,
        derived: impl FnOnce(DateTime) -> Option<TimeZone>,
    ) -> Self {
        let local = match newest {
            None => return Self::Timeless,
            Some(Stamp::Zoned(_)) => {
                return Self::Zoned {
                    local: configured.cloned(),
                };
            }
            Some(Stamp::Local(local)) => local,
        };
        if let Some(zone) = configured {
            return Self::Local {
                zone: zone.clone(),
                source: ZoneSource::Config,
            };
        }
        match derived(local) {
            Some(zone) => Self::Local {
                zone,
                source: ZoneSource::Derived,
            },
            None => Self::UnknownZone,
        }
    }

    #[must_use]
    pub fn zone_source(&self) -> Option<ZoneSource> {
        match self {
            Self::Zoned { .. } => Some(ZoneSource::Source),
            Self::Local { source, .. } => Some(*source),
            Self::UnknownZone | Self::Timeless => None,
        }
    }

    /// The time of a line. `previous` is the one of the line above it: it tells the two passes of the hour apart that
    /// a clock shows twice when daylight saving time ends.
    #[must_use]
    pub fn resolve(&self, stamp: Stamp, previous: Option<Timestamp>) -> Option<Timestamp> {
        let local = match stamp {
            Stamp::Zoned(time) => return Some(time),
            Stamp::Local(local) => local,
        };
        let (Self::Local { zone, .. } | Self::Zoned { local: Some(zone) }) = self else {
            return None;
        };
        let times = zone.to_ambiguous_timestamp(local);
        let first = times.compatible().ok()?;
        // Lines of two threads can be a moment out of order, so a small step back means nothing.
        let went_back = previous
            .is_some_and(|previous| previous.duration_since(first) > SignedDuration::from_mins(5));
        if times.is_ambiguous() && went_back {
            return times.later().ok();
        }
        Some(first)
    }
}

/// The zone in which `local` is this `moment`.
fn derive(local: DateTime, moment: Timestamp) -> Option<TimeZone> {
    let ahead = as_utc(local).as_second() - moment.as_second();
    let steps = (ahead + STEP_SECONDS / 2).div_euclid(STEP_SECONDS);
    let offset = steps * STEP_SECONDS;
    let [west, east] = FARTHEST_SECONDS;
    if (ahead - offset).abs() > TOLERANCE_SECONDS || !(west..=east).contains(&offset) {
        return None;
    }
    let offset = Offset::from_seconds(i32::try_from(offset).ok()?).ok()?;
    Some(offset.to_time_zone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offset(local: &str, written: &str) -> Option<String> {
        let clock = Clock::choose(
            Some(Stamp::Local(local.parse().unwrap())),
            None,
            Some(written.parse().unwrap()),
        );
        let time = clock.resolve(Stamp::Local("2026-01-01T12:00:00".parse().unwrap()), None)?;
        Some(time.to_string())
    }

    #[test]
    fn a_zone_is_derived_only_near_a_quarter_of_an_hour() {
        for (local, expected) in [
            ("2026-06-15T17:45:00", Some("2026-01-01T06:15:00Z")), // Kathmandu
            ("2026-06-15T17:31:59", Some("2026-01-01T06:30:00Z")),
            ("2026-06-15T17:28:01", Some("2026-01-01T06:30:00Z")),
            ("2026-06-15T08:30:00", Some("2026-01-01T15:30:00Z")),
            ("2026-06-16T02:00:00", Some("2025-12-31T22:00:00Z")),
            ("2026-06-15T12:07:00", None), // The clock is 7 minutes wrong.
            ("2026-06-15T17:32:01", None),
            ("2026-06-16T02:15:00", None), // No zone is this far away.
            ("2026-06-14T12:00:00", None),
        ] {
            let found = offset(local, "2026-06-15T12:00:00Z");
            assert_eq!(found.as_deref(), expected, "{local}");
        }
    }

    #[test]
    fn a_file_is_in_the_zone_of_the_machine_or_in_utc() {
        let machine = TimeZone::get("America/Toronto").unwrap();
        for (written, machine_or_utc) in [
            ("2026-06-15T16:00:05Z", true), // 4 hours behind
            ("2026-06-15T12:00:05Z", true),
            // Copied one, three and a half and five hours later.
            ("2026-06-15T17:00:05Z", false),
            ("2026-06-15T19:30:05Z", false),
            ("2026-06-15T21:00:05Z", false),
            ("2026-06-15T10:00:05Z", false),
        ] {
            let clock = Clock::choose_for_file(
                Some(Stamp::Local("2026-06-15T12:00:00".parse().unwrap())),
                None,
                Some(written.parse().unwrap()),
                &machine,
            );
            assert_eq!(clock.zone_source().is_some(), machine_or_utc, "{written}");
        }
    }

    /// The newest line can be old, and the zone comes only from the clock of the app.
    #[test]
    fn an_app_tells_its_zone_on_both_sides_of_utc() {
        for (hours, expected) in [(-5, "2026-06-15T17:00:00Z"), (14, "2026-06-14T22:00:00Z")] {
            let now: Timestamp = "2026-06-15T12:00:00Z".parse().unwrap();
            let local = Offset::from_hours(hours).unwrap().to_datetime(now);
            for age in [0, 60] {
                let newest = local - SignedDuration::from_mins(age);
                let clock =
                    Clock::choose_by_app(Some(Stamp::Local(newest)), None, || Some((local, now)));
                assert_eq!(clock.zone_source(), Some(ZoneSource::Derived));
                let noon = Stamp::Local("2026-06-15T12:00:00".parse().unwrap());
                let time = clock.resolve(noon, None).unwrap();
                assert_eq!(time.to_string(), expected, "{hours} {age}");
            }
            // A line from the future proves that the zone is wrong.
            let late = local + SignedDuration::from_mins(5);
            let clock = Clock::choose_by_app(Some(Stamp::Local(late)), None, || Some((local, now)));
            assert!(matches!(clock, Clock::UnknownZone));
        }
    }

    #[test]
    fn without_the_time_of_writing_there_is_no_zone() {
        let newest = Some(Stamp::Local("2026-06-15T12:00:00".parse().unwrap()));
        assert!(matches!(
            Clock::choose(newest, None, None),
            Clock::UnknownZone
        ));
        assert!(matches!(Clock::choose(None, None, None), Clock::Timeless));
        let zone = TimeZone::get("Asia/Tokyo").unwrap();
        let clock = Clock::choose(newest, Some(&zone), Some(Timestamp::UNIX_EPOCH));
        assert_eq!(clock.zone_source(), Some(ZoneSource::Config));
    }

    #[test]
    fn a_change_of_daylight_saving_time_is_followed() {
        let zone = TimeZone::get("Europe/Amsterdam").unwrap();
        let clock = Clock::Local {
            zone,
            source: ZoneSource::Config,
        };
        let mut previous = None;
        let times = [
            // The clocks go forward.
            ("2026-03-29T01:59:00", "2026-03-29T00:59:00Z"),
            ("2026-03-29T03:00:00", "2026-03-29T01:00:00Z"),
            // They go back, and 02:00 to 03:00 comes twice.
            ("2026-10-25T01:59:00", "2026-10-24T23:59:00Z"),
            ("2026-10-25T02:30:00", "2026-10-25T00:30:00Z"),
            ("2026-10-25T02:29:59.9", "2026-10-25T00:29:59.9Z"),
            ("2026-10-25T02:10:00", "2026-10-25T01:10:00Z"),
            ("2026-10-25T02:50:00", "2026-10-25T01:50:00Z"),
            ("2026-10-25T03:00:00", "2026-10-25T02:00:00Z"),
        ];
        for (local, expected) in times {
            let time = clock.resolve(Stamp::Local(local.parse().unwrap()), previous);
            assert_eq!(time.unwrap().to_string(), expected, "{local}");
            previous = time;
        }
    }
}
