//! Counts lines that say the same. Numbers and IDs differ from one time to the next, so they don't count.

use std::collections::HashMap;
use std::sync::LazyLock;

use jiff::Timestamp;
use regex::Regex;

use super::line::{Level, message_of};
use super::reader::LogLine;
use crate::core::app::App;
use crate::core::output::app_words;

/// A log can have more different messages than anybody reads. The rest is counted together.
const MAX_GROUPS: usize = 1000;
const KEY_CHARACTERS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorGroup {
    pub level: Level,
    /// The newest line of the group: its first line, without the time and the level.
    pub message: String,
    pub count: u64,
    pub last_at: Option<Timestamp>,
}

/// Lines that apps write all the time as a warning or an error, and that nobody can act on.
pub fn is_harmless(app: Option<App>, text: &str) -> bool {
    static PLEX: LazyLock<Regex> = LazyLock::new(|| {
        harmless(&[
            r"Crash reporting disabled",
            r"Request for plug-in \[[^\]]*\] but it doesn't exist",
            r"Missing X-Plex-Container-Size header",
            r"NAT: PMP",
            r"QueryParser: Invalid field",
            r"Range could not be satisfied",
            r"Unrecognized MediaProvider feature",
            r"incomplete marker attributes",
        ])
    });
    static ARR: LazyLock<Regex> =
        LazyLock::new(|| harmless(&[r"(?i)rss sync didn't cover the period"]));
    static JACKETT: LazyLock<Regex> =
        LazyLock::new(|| harmless(&[r"Invalid category for value", r"No categories provided"]));
    static TDARR: LazyLock<Regex> =
        LazyLock::new(|| harmless(&[r"Exit approved\. Closing process"]));
    match app {
        Some(App::Plex) => PLEX.is_match(text),
        Some(App::Radarr | App::Sonarr) => ARR.is_match(text),
        Some(App::Jackett) => JACKETT.is_match(text),
        Some(App::Tdarr) => TDARR.is_match(text),
        Some(App::Transmission | App::Flaresolverr) | None => false,
    }
}

fn harmless(patterns: &[&str]) -> Regex {
    // Invariant: the patterns are constants, and a test uses each list.
    Regex::new(&patterns.join("|")).expect("a constant pattern compiles")
}

/// What stays the same when a message comes again.
fn key(message: &str) -> String {
    static CHANGING: LazyLock<Regex> = LazyLock::new(|| {
        // Invariant: the pattern is a constant, and a test uses it.
        Regex::new(
            r"(?i)\bReq#[0-9a-f]+|\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b|\b0x[0-9a-f]+|\b[0-9a-f]*[0-9][0-9a-f]{7,}\b|\b[0-9a-f]{7,}[0-9][0-9a-f]*\b|\d+",
        )
        .expect("a constant pattern compiles")
    });
    let short: String = message.chars().take(4 * KEY_CHARACTERS).collect();
    let same = CHANGING.replace_all(&short, "N");
    same.chars().take(KEY_CHARACTERS).collect()
}

#[derive(Default)]
pub struct Groups {
    groups: HashMap<String, ErrorGroup>,
}

impl Groups {
    pub fn add(&mut self, line: &LogLine) {
        let first = line.text.lines().next().unwrap_or_default();
        let level = line.level.unwrap_or(Level::Error);
        self.count(level, message_of(first), line.time);
    }

    pub fn count(&mut self, level: Level, message: &str, time: Option<Timestamp>) {
        let mut key = key(message);
        let mut message = app_words(message);
        if self.groups.len() >= MAX_GROUPS && !self.groups.contains_key(&key) {
            key = String::new();
            "(other messages)".clone_into(&mut message);
        }
        let group = self.groups.entry(key).or_insert_with(|| ErrorGroup {
            level,
            message: message.clone(),
            count: 0,
            last_at: time,
        });
        group.count += 1;
        group.level = group.level.max(level);
        if time >= group.last_at {
            group.last_at = time;
            group.message = message;
        }
    }

    /// The most frequent first.
    #[must_use]
    pub fn sorted(self) -> Vec<ErrorGroup> {
        let mut groups: Vec<ErrorGroup> = self.groups.into_values().collect();
        groups.sort_by(|a, b| {
            (b.count, b.last_at, &a.message).cmp(&(a.count, a.last_at, &b.message))
        });
        groups
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grouped(messages: &[(&str, &str)]) -> Vec<(u64, String, String)> {
        let mut groups = Groups::default();
        for (time, message) in messages {
            groups.count(Level::Error, message, Some(time.parse().unwrap()));
        }
        let sorted = groups.sorted();
        sorted
            .into_iter()
            .map(|group| {
                let last = group.last_at.unwrap().to_string();
                (group.count, group.message, last)
            })
            .collect()
    }

    #[test]
    fn numbers_and_ids_do_not_make_a_new_group() {
        let found = grouped(&[
            ("2026-06-15T10:00:00Z", "Job 12 failed after 3.5 s"),
            ("2026-06-15T12:00:00Z", "Job 7 failed after 11.25 s"),
            ("2026-06-15T11:00:00Z", "Job 9 failed after 1.0 s"),
            (
                "2026-06-15T09:00:00Z",
                "No item 0a1b2c3d-0a1b-0a1b-0a1b-0a1b2c3d4e5f",
            ),
            (
                "2026-06-15T09:30:00Z",
                "No item ffffffff-0a1b-0a1b-0a1b-0a1b2c3d4e5f",
            ),
            ("2026-06-15T08:00:00Z", "[Req#1b] No plug-in"),
            ("2026-06-15T08:00:00Z", "[Req#2c4] No plug-in"),
            ("2026-06-15T09:00:00Z", "Bad address 0x7f00ab"),
            ("2026-06-15T09:00:00Z", "Bad commit d0d976428480bd3c55"),
            ("2026-06-15T09:00:00Z", "Bad defaced"),
        ]);
        assert_eq!(
            found[0],
            (
                3,
                "Job 7 failed after 11.25 s".to_owned(),
                "2026-06-15T12:00:00Z".to_owned()
            ),
            "the newest message stands for the group"
        );
        assert_eq!((found[1].0, found[2].0), (2, 2));
        assert_eq!(found.len(), 6);
        assert_eq!(key("Bad commit d0d976428480bd3c55"), "Bad commit N");
        assert_eq!(key("Bad defaced"), "Bad defaced");
    }

    #[test]
    fn endless_different_messages_are_counted_together() {
        let mut groups = Groups::default();
        let word = |number: usize| -> String {
            // Letters only, because a number would not make a difference.
            format!("{number:05}")
                .bytes()
                .map(|digit| char::from(digit - b'0' + b'g'))
                .collect()
        };
        for number in 0..MAX_GROUPS + 50 {
            groups.count(Level::Warning, &word(number), None);
        }
        let sorted = groups.sorted();
        assert_eq!(sorted.len(), MAX_GROUPS + 1);
        assert_eq!(
            (sorted[0].count, sorted[0].message.as_str()),
            (50, "(other messages)")
        );
    }

    #[test]
    fn harmless_lines_belong_to_one_app() {
        let plex = "[Req#15] Request for plug-in [com.plexapp.agents.none] but it doesn't exist.";
        assert!(is_harmless(Some(App::Plex), plex));
        assert!(!is_harmless(Some(App::Tdarr), plex));
        assert!(!is_harmless(None, plex));
        for (app, text) in [
            (
                App::Radarr,
                "RSS Sync didn't cover the period between a and b",
            ),
            (App::Jackett, "Invalid category for value: 5"),
            (App::Tdarr, "Tdarr_Server - Exit approved. Closing process."),
        ] {
            assert!(is_harmless(Some(app), text), "{text}");
            assert!(!is_harmless(Some(app), "disk is full"));
        }
    }
}
