//! Times that a user writes. Results use RFC 3339 in UTC, which is how `Timestamp` prints itself.

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

use super::error::{Error, Result};

const SINCE_HINT: &str =
    "Use a span such as 30m, 24h, 7d or 2w, a date such as 2026-01-31, or 2026-01-31T18:00:00Z";

/// Reads `--since`. A date without a zone is in `zone`, the zone of the machine that runs mediactl.
pub fn parse_since(text: &str, now: Timestamp, zone: &TimeZone) -> Result<Timestamp> {
    parse_span(text, now)
        .or_else(|| text.parse().ok())
        .or_else(|| parse_local(text, zone))
        .ok_or_else(|| Error::usage(format!("\"{text}\" is not a time")).with_hint(SINCE_HINT))
}

fn parse_span(text: &str, now: Timestamp) -> Option<Timestamp> {
    let unit = text.chars().next_back()?;
    let digits = &text[..text.len() - unit.len_utf8()];
    // `parse` alone would also take a sign.
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds: i64 = match unit {
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        'w' => 604_800,
        _ => return None,
    };
    let span = digits.parse::<i64>().ok()?.checked_mul(seconds)?;
    now.checked_sub(SignedDuration::from_secs(span)).ok()
}

fn parse_local(text: &str, zone: &TimeZone) -> Option<Timestamp> {
    let local = match text.len() {
        10 => Date::strptime("%Y-%m-%d", text)
            .ok()?
            .to_datetime(jiff::civil::Time::midnight()),
        16 => DateTime::strptime("%Y-%m-%d %H:%M", text).ok()?,
        _ => return None,
    };
    zone.to_timestamp(local).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::ErrorKind;
    use proptest::prelude::*;

    fn since(text: &str) -> Result<String> {
        let now = "2026-06-15T12:00:00Z".parse().unwrap();
        let zone = TimeZone::get("Europe/Amsterdam").unwrap();
        parse_since(text, now, &zone).map(|time| time.to_string())
    }

    #[test]
    fn reads_each_documented_form() {
        for (text, expected) in [
            ("30m", "2026-06-15T11:30:00Z"),
            ("24h", "2026-06-14T12:00:00Z"),
            ("7d", "2026-06-08T12:00:00Z"),
            ("2w", "2026-06-01T12:00:00Z"),
            ("2026-06-10T08:00:00+02:00", "2026-06-10T06:00:00Z"),
            ("2026-06-10", "2026-06-09T22:00:00Z"),
            ("2026-06-10 08:30", "2026-06-10T06:30:00Z"),
        ] {
            assert_eq!(since(text).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn everything_else_is_a_usage_error() {
        for text in [
            "",
            "h",
            "-1h",
            "+1h",
            "1.5h",
            "1y",
            "yesterday",
            "2026-13-01",
            "2026-06-10 8:30",
            "99999999999999999999h",
            "9999999999w",
            "é",
        ] {
            assert_eq!(since(text).unwrap_err().kind, ErrorKind::Usage, "{text}");
        }
    }

    proptest! {
        #[test]
        fn never_panics(text in ".{0,20}") {
            let _ = since(&text);
        }
    }
}
