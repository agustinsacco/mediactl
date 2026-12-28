//! Counts lines that say the same. Numbers and IDs differ from one time to the next, so they don't count.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::LazyLock;

use jiff::Timestamp;
use regex::{Captures, Regex};

use super::line::{Level, message_of, split_stamp};
use super::reader::LogLine;
use crate::core::app::App;
use crate::core::output::redacted_words;

/// A log can have more different messages than anybody reads. The rest is counted together.
const MAX_GROUPS: usize = 1000;
const KEY_CHARACTERS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorGroup {
    pub level: Level,
    /// The newest line of the group: its first line, without the time and the level. When the time is not known, it
    /// keeps the one that the app wrote.
    pub message: String,
    pub count: u64,
    pub last_at: Option<Timestamp>,
}

/// Lines that apps write all the time as a warning or an error, and that nobody can act on. Each pattern begins where the
/// message of the app begins. A message can repeat a title, a path or a file name that a stranger chose, and that must
/// not hide a real problem.
pub fn is_harmless(app: Option<App>, text: &str) -> bool {
    // Plex can name the request and its own components first: `[Req#1d] [MediaProviderManager] `. They have no space and
    // no quote, which most titles have.
    static PLEX: LazyLock<Regex> = LazyLock::new(|| {
        harmless(
            r#"(?:\[[^\]\s"']+\] )*"#,
            &[
                r"(?:Crash: )?Crash reporting disabled",
                r"Request for plug-in \[[^\]]*\] but it doesn't exist",
                r"Missing X-Plex-Container-Size header",
                r"NAT: PMP",
                r"QueryParser: Invalid field",
                r"(?:[A-Za-z]+: )?Range could not be satisfied",
                r"Unrecognized MediaProvider feature",
                r"incomplete marker attributes",
            ],
        )
    });
    // The logger comes first: `Torznab|` in a file, `Torznab: ` in the API and in a container. An indexer has the name
    // that the user gave it.
    static ARR: LazyLock<Regex> = LazyLock::new(|| {
        harmless(
            r"(?:\w+(?:\||: ))?",
            &[r#"(?:Indexer [^|:"]{1,80} )?(?i:rss sync) didn't cover the period between "#],
        )
    });
    static JACKETT: LazyLock<Regex> = LazyLock::new(|| {
        harmless(
            r"(?:\w+(?:\||: ))?(?:\[[\w.-]+\] )?",
            &[r"Invalid category for value", r"No categories provided"],
        )
    });
    static TDARR: LazyLock<Regex> =
        LazyLock::new(|| harmless(r"(?:Tdarr_\w+ - )?", &[r"Exit approved\. Closing process"]));
    let pattern = match app {
        Some(App::Plex) => &PLEX,
        Some(App::Radarr | App::Sonarr) => &ARR,
        Some(App::Jackett) => &JACKETT,
        Some(App::Tdarr) => &TDARR,
        Some(App::Transmission | App::Flaresolverr) | None => return false,
    };
    pattern.is_match(own_message(text))
}

/// The first line without what stands before the message. The line of a container can still have the time of the app.
fn own_message(text: &str) -> &str {
    let first = text.lines().next().unwrap_or_default();
    // Only what follows the time counts here, so any "now" will do.
    let behind_time =
        split_stamp(first, Timestamp::UNIX_EPOCH).map_or(first, |(_, behind)| behind.trim_start());
    message_of(behind_time)
}

fn harmless(start: &str, patterns: &[&str]) -> Regex {
    // Invariant: the patterns are constants, and a test uses each list.
    Regex::new(&format!("^{start}(?:{})", patterns.join("|"))).expect("a constant pattern compiles")
}

/// What stays the same when a message comes again. The status of a request and the version in a path stay, because they
/// say what went wrong.
fn key(message: &str) -> String {
    // It can stand directly behind a word: `logs.zipedab1a3c-ded0-4046-8abc-bc8dc3617d4a`.
    static UUID: LazyLock<Regex> =
        LazyLock::new(|| changing(r"(?i)[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"));
    static CHANGING: LazyLock<Regex> = LazyLock::new(|| {
        changing(concat!(
            r"(?P<stays>(?i:\b(?:HTTP|status|code|error)[ :=]+[1-5][0-9]{2}\b)|\b[1-5][0-9]{2} [A-Z]{3,7} /|/v[0-9]+\b)",
            r"|(?i:\bReq#[0-9a-f]+|\b0x[0-9a-f]+|\b[0-9a-f]*[0-9][0-9a-f]{7,}\b|\b[0-9a-f]{7,}[0-9][0-9a-f]*\b)",
            r"|[0-9]+",
        ))
    });
    let short: String = message.chars().take(4 * KEY_CHARACTERS).collect();
    let same = UUID.replace_all(&short, "N");
    let same = without_random_ids(&same);
    let same = CHANGING.replace_all(&same, |found: &Captures<'_>| {
        found
            .name("stays")
            .map_or("N", |stays| stays.as_str())
            .to_owned()
    });
    same.chars().take(KEY_CHARACTERS).collect()
}

/// A random ID looks like the name of a film, a node or a directory. So it counts only in the places where Tdarr writes
/// one: `[arE8MMo]`, `Job A2YIDou` and `Tdarr_Server - lMnyVee:Ignoring result`.
fn without_random_ids(message: &str) -> Cow<'_, str> {
    static PLACES: LazyLock<Regex> = LazyLock::new(|| {
        changing(concat!(
            r"\[(?P<tag>[A-Za-z0-9]{7,14})\]",
            r"|^Tdarr_\w+ - (?P<first>[A-Za-z0-9]{7,14}):",
            r"|\bJob (?P<job>[A-Za-z0-9]{7,14})\b",
        ))
    });
    PLACES.replace_all(message, |found: &Captures<'_>| {
        let whole = &found[0];
        let in_place = found.name("tag").or_else(|| found.name("first"));
        let id = in_place
            .filter(|word| is_random(word.as_str()))
            .or_else(|| found.name("job").filter(|word| is_mixed(word.as_str())));
        id.map_or_else(|| whole.to_owned(), |id| whole.replace(id.as_str(), "N"))
    })
}

fn changing(pattern: &str) -> Regex {
    // Invariant: the pattern is a constant, and a test uses it.
    Regex::new(pattern).expect("a constant pattern compiles")
}

/// `arE8MMo`, and also `LaKVHyD`, but not `HTTPServer` or `PlexTV`.
fn is_random(word: &str) -> bool {
    static WORDS: LazyLock<Regex> =
        LazyLock::new(|| changing("^(?:[A-Z]*[a-z]{2,})+(?:[A-Z]{2,})?[0-9]*$|^[A-Z]+[0-9]*$"));
    !WORDS.is_match(word)
}

/// `A2YIDou`: capital letters, small ones and a digit. A sentence can go on behind `Job`, so this asks for more.
fn is_mixed(word: &str) -> bool {
    let has = |is_wanted: fn(&char) -> bool| word.chars().any(|character| is_wanted(&character));
    has(char::is_ascii_uppercase) && has(char::is_ascii_lowercase) && has(char::is_ascii_digit)
}

#[derive(Default)]
pub struct Groups {
    groups: HashMap<String, ErrorGroup>,
}

impl Groups {
    pub fn add(&mut self, line: &LogLine) {
        let level = line.level.unwrap_or(Level::Error);
        let own = own_message(&line.text);
        let shown = if line.time.is_some() {
            own
        } else {
            message_of(line.text.lines().next().unwrap_or_default())
        };
        self.count_as(key(own), level, shown, line.time);
    }

    /// `message` must have no secret any more, because it is cut here.
    pub fn count(&mut self, level: Level, message: &str, time: Option<Timestamp>) {
        self.count_as(key(message), level, message, time);
    }

    fn count_as(&mut self, mut key: String, level: Level, message: &str, time: Option<Timestamp>) {
        let mut message = redacted_words(message);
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
    use crate::core::redact::Redactor;
    use crate::logs::reader::Reader;
    use crate::logs::zone::Clock;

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
    fn a_random_id_does_not_make_a_new_group() {
        for lines in [
            &[
                "EXTERNAL [arE8MMo] 401 GET /api/v2/get-nodes",
                "EXTERNAL [LaKVHyD] 401 GET /api/v2/get-nodes",
                "EXTERNAL [qPwU3AeGK] 401 GET /api/v2/get-nodes",
            ][..],
            &[
                "Deleted file \"/tmp/PlexMediaServer-911/logs.zipedab1a3c-ded0-4046-8abc-bc8dc3617d4a\" after connection reset",
                "Deleted file \"/tmp/PlexMediaServer-911/logs.zip0dab1a3c-ded0-4046-8abc-bc8dc3617d4b\" after connection reset",
            ],
            &["Job A2YIDou failed", "Job pWLpsQ5VP failed"],
            &[
                "Tdarr_Server - 5fpszHc:Ignoring result, no longer staged for this job",
                "Tdarr_Server - lMnyVee:Ignoring result, no longer staged for this job",
                "Tdarr_Server - P4azGAgUT:Ignoring result, no longer staged for this job",
            ],
            &["Job d0d97642848 failed", "Job 1d0f7642848 failed"],
        ] {
            let keys: Vec<String> = lines.iter().map(|line| key(line)).collect();
            assert!(keys.iter().all(|other| *other == keys[0]), "{keys:?}");
        }
    }

    /// The log of a container has the time of Tdarr behind the one of Docker.
    #[test]
    fn a_job_id_behind_the_time_of_the_app_makes_no_new_group() {
        let ignoring = "Ignoring result \"transcodeError\", no longer staged for this job";
        let mut groups = Groups::default();
        for (minute, id) in [(44, "5fpszHc"), (53, "lMnyVee"), (55, "P4azGAgUT")] {
            let time = format!("2026-12-28T04:{minute}:14");
            groups.add(&LogLine {
                time: Some(format!("{time}Z").parse().unwrap()),
                order: format!("{time}Z").parse().unwrap(),
                level: Some(Level::Warning),
                text: format!("[{time}.851] [WARN] Tdarr_Server - {id}:{ignoring}"),
                is_cut: false,
            });
        }
        let found: Vec<(u64, String)> = groups
            .sorted()
            .into_iter()
            .map(|group| (group.count, group.message))
            .collect();
        assert_eq!(found, [(3, format!("Tdarr_Server - P4azGAgUT:{ignoring}"))]);
    }

    /// Nobody knows the moment of such a line, so the message keeps the local time that the app wrote.
    #[test]
    fn a_line_of_an_unknown_zone_keeps_its_own_time_in_the_message() {
        let clock = Clock::UnknownZone;
        let now = "2026-12-28T12:00:00Z".parse().unwrap();
        let redactor = Redactor::new();
        let mut groups = Groups::default();
        let mut reader = Reader::new(&clock, Timestamp::MIN, now, &redactor);
        let log = "[2026-12-28T04:44:14.851] [WARN] Tdarr_Server - 5fpszHc:Ignoring result\n\
                   [2026-12-28T04:53:14.063] [WARN] Tdarr_Server - lMnyVee:Ignoring result\n";
        reader.feed(log.as_bytes(), &mut |line| groups.add(&line));
        reader.finish(&mut |line| groups.add(&line));
        let expected = ErrorGroup {
            level: Level::Warning,
            message: "[2026-12-28T04:53:14.063] [WARN] Tdarr_Server - lMnyVee:Ignoring result"
                .to_owned(),
            count: 2,
            last_at: None,
        };
        assert_eq!(groups.sorted(), [expected]);
    }

    #[test]
    fn another_status_path_or_word_is_another_group() {
        for (one, other) in [
            (
                "EXTERNAL [arE8MMo] 401 GET /api/v2/get-nodes",
                "EXTERNAL [arE8MMo] 403 GET /api/v2/get-nodes",
            ),
            (
                "EXTERNAL [arE8MMo] 401 GET /api/v2/get-nodes",
                "EXTERNAL [arE8MMo] 401 GET /api/v2/cruddb",
            ),
            ("401 GET /api/v2/x", "401 GET /api/v3/x"),
            (
                "MyPlex: Error 401 requesting",
                "MyPlex: Error 500 requesting",
            ),
            ("HTTP 502 from the app", "HTTP 504 from the app"),
            ("[Request] gone", "[Scanner] gone"),
            ("[PlexTranscoder] gone", "[PlexScanner] gone"),
            ("[HTTPServer] gone", "[HTTPClient] gone"),
            ("[WARNING] gone", "[UNKNOWN] gone"),
            ("Can't read /media/Films4K/a", "Can't read /media/Shows4K/a"),
            (
                "Can't read /media/x/Dune2021",
                "Can't read /media/x/Alien1979",
            ),
            (
                "Can't read \"/a/Heat1995.mkv\"",
                "Can't read \"/a/Jaws1975b.mkv\"",
            ),
            ("GET /Items2/Users1a gone", "GET /Items2/Movies1a gone"),
            ("Indexer Tracker1a is down", "Indexer Backup1a is down"),
            ("Node GpuBox1 is gone", "Node CpuBox1 is gone"),
            ("Dune2021 is missing", "Alien1979 is missing"),
            (
                "Tdarr_Server - TypeError: gone",
                "Tdarr_Server - RangeError: gone",
            ),
        ] {
            assert_ne!(key(one), key(other));
        }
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

    #[test]
    fn each_form_of_a_harmless_line_is_known() {
        for (app, text) in [
            (App::Plex, "[1399] WARN - Crash: Crash reporting disabled"),
            (App::Plex, "[2] WARN - NAT: PMP, no answer"),
            (
                App::Plex,
                "WARN - [Req#1d] Missing X-Plex-Container-Size header. This",
            ),
            (
                App::Plex,
                "Jun 15, 2026 11:12:00.000 [2] WARN - NAT: PMP, no answer",
            ),
            (
                App::Plex,
                "[2] ERROR - [CreditsDetectionManager/Response::fetch/MarkerResponse] incomplete marker attributes",
            ),
            (
                App::Plex,
                "[2] WARN - [EventSourceClient/pubsub/192.0.2.7:443] NAT: PMP, got an error: Not Supported by gateway.",
            ),
            (
                App::Plex,
                "[2] WARN - [MediaProviderManager] Unrecognized MediaProvider feature: hero",
            ),
            (
                App::Plex,
                "[2] WARN - [Req#1d] [MediaProviderManager] Unrecognized MediaProvider feature: hero",
            ),
            (
                App::Plex,
                "[2] WARN - [MediaProviderManager] [Req#1d/Worker] Unrecognized MediaProvider feature: hero",
            ),
            (
                App::Radarr,
                "Warn|Torznab|Indexer Lab (Prowlarr) rss sync didn't cover the period between a and b UTC. Search may be required.",
            ),
            (
                App::Sonarr,
                "Torznab: Indexer Lab rss sync didn't cover the period between a and b UTC.",
            ),
            (
                App::Tdarr,
                "[2026-12-28T04:34:53.049] [WARN] Tdarr_Server - Exit approved. Closing process.",
            ),
        ] {
            assert!(is_harmless(Some(app), text), "{text}");
        }
    }

    /// A release, a path and a file have the names that a stranger gave them.
    #[test]
    fn a_text_that_the_app_repeats_makes_no_line_harmless() {
        for (app, text) in [
            (
                App::Radarr,
                "Import: Can't import X.rss sync didn't cover the period.1080p",
            ),
            (
                App::Radarr,
                "Warn|Import|Can't import X.rss sync didn't cover the period between a and b",
            ),
            (
                App::Sonarr,
                "Import: failed\nRSS Sync didn't cover the period between a and b",
            ),
            (App::Plex, "[2] ERROR - Can't read \"/media/NAT: PMP.mkv\""),
            (
                App::Plex,
                "[2] ERROR - Can't read /media/Range could not be satisfied.mkv",
            ),
            (
                App::Plex,
                "[2] ERROR - Can't read \"/media/incomplete marker attributes.mkv\"",
            ),
            (
                App::Plex,
                "[2] ERROR - [Req#1] GET /Crash reporting disabled",
            ),
            // A title in brackets, later in the line and behind a real prefix.
            (
                App::Plex,
                "[2] ERROR - [Scanner] Can't read [Film] NAT: PMP.mkv",
            ),
            (
                App::Plex,
                "[2] ERROR - No match for [Film] incomplete marker attributes",
            ),
            (
                App::Plex,
                "[2] ERROR - [Scanner] No match for Film incomplete marker attributes",
            ),
            (
                App::Plex,
                "[2] ERROR - No match for Film incomplete marker attributes",
            ),
            (
                App::Plex,
                "[2] ERROR - Film: Unrecognized MediaProvider feature",
            ),
            // Plex writes no space and no quote into a prefix.
            (App::Plex, "[2] ERROR - [A Film] NAT: PMP.mkv"),
            (App::Plex, "[2] ERROR - [\"Film\"] NAT: PMP.mkv"),
            (App::Plex, "[2] ERROR - ['Film'] NAT: PMP.mkv"),
            (App::Plex, "[2] ERROR - [Scanner] Film: NAT: PMP.mkv"),
            (App::Jackett, "Search for \"No categories provided\" failed"),
            (
                App::Tdarr,
                "[ERROR] Tdarr_Server - /media/Exit approved. Closing process.mkv",
            ),
        ] {
            assert!(!is_harmless(Some(app), text), "{text}");
        }
    }
}
