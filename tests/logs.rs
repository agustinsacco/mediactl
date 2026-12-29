//! `logs`, and the grouped errors that the command `errors` reads, from every kind of source.

mod support;

use std::fmt::Write as _;
use std::fs;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use jiff::{SignedDuration, Timestamp};
use mediactl::core::error::ErrorKind;
use mediactl::logs::{Target, errors_since};
use serde_json::{Value, json};
use support::apps::{ADMIN_PASSWORD, JACKETT_KEY, RADARR_KEY, TDARR_KEY};
use support::home::write;
use support::logs::{
    arr_config, arr_with_files, arr_with_table, jackett, jackett_config, recorded_arr, tdarr,
    tdarr_config, time_in_india,
};
use support::plex::{
    EARLY_LINE, LINES_BETWEEN, LateBundles, OWN_REQUEST, VERSIONS, bundle, config as plex_config,
    fixture, fixture_text, patient_config, recorded, with_late_lines, with_log, with_mark,
};
use support::spaced::{SPACED_SECRET, around_the_cut, assert_no_part};
use support::{Clock, FakeApp, Home, Input, Reply, Run};

const NOON: &str = "Mon, 15 Jun 2026 12:00:00 GMT";

fn run_at(home: &Home, time: &str, argv: &[&str]) -> Run {
    let clock = Clock::at(time);
    home.run_with(
        argv,
        Input {
            clock: Some(&clock),
            ..Input::default()
        },
    )
}

fn texts(run: &Run) -> Vec<&str> {
    assert_eq!(run.code, 0, "{}", run.err);
    let items = run.json["items"].as_array().unwrap();
    items
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect()
}

fn times(run: &Run) -> Vec<&str> {
    let items = run.json["items"].as_array().unwrap();
    items
        .iter()
        .map(|item| item["at"].as_str().unwrap_or("?"))
        .collect()
}

/// `time_zone_source`, `since_applied`, `reaches_since`, `oldest_at`.
fn coverage(run: &Run) -> [Value; 4] {
    assert_eq!(run.code, 0, "{}", run.err);
    [
        "time_zone_source",
        "since_applied",
        "reaches_since",
        "oldest_at",
    ]
    .map(|key| run.json[key].clone())
}

// Radarr and Sonarr

#[test]
fn the_recorded_files_of_radarr_and_sonarr_have_the_zone_of_the_container() {
    for (app, version) in [
        ("radarr", "oldest"),
        ("radarr", "latest"),
        ("sonarr", "oldest"),
        ("sonarr", "latest"),
    ] {
        let fake = recorded_arr(app, version);
        let home = Home::with_config(&arr_config(app, &fake.url));
        let run = run_at(&home, "2026-12-27T23:10:00Z", &["logs", app]);
        assert_eq!(texts(&run).len(), 2, "the trace belongs to its line");
        assert!(
            times(&run).iter().all(|time| {
                time.starts_with("2026-12-27T23:05:") || time.starts_with("2026-12-27T23:06:")
            }),
            "{}",
            run.out
        );
        let [zone, applied, reaches, _] = coverage(&run);
        assert_eq!(
            (zone, applied, reaches),
            (json!("derived"), json!(true), json!(false))
        );

        let errors = run_at(&home, "2026-12-27T23:10:00Z", &["logs", app, "--errors"]);
        assert_eq!(errors.json["total"], 1);
        assert_eq!(errors.json["items"][0]["level"], "fatal");
        let text = texts(&errors)[0].to_owned();
        assert!(
            text.contains("Request Failed. POST /api/v3/release: Resource temporarily unavailable"),
            "{text}"
        );
        assert!(text.contains("\n   at System.Net.Http"), "{text}");
        let shown = run_at(
            &home,
            "2026-12-27T23:10:00Z",
            &["logs", app, "--errors", "-o", "text"],
        );
        for part in [
            "  fatal    Fatal|",
            "\n       at System.Net.Http",
            "! The log does not go back to --since.",
        ] {
            assert!(shown.out.contains(part), "{part}: {}", shown.out);
        }
    }
}

#[test]
fn rotated_files_are_read_in_order_and_only_when_needed() {
    let line = |time: &str, text: &str| format!("2026-06-15 {time}|Info|X|{text}\n");
    let fake = arr_with_files(vec![
        (
            "radarr.txt",
            "2026-06-15T11:50:00Z",
            line("11:40:00.0", "d") + &line("11:50:00.0", "e"),
        ),
        (
            "radarr.0.txt",
            "2026-06-15T11:30:00Z",
            line("10:30:00.0", "b") + &line("11:30:00.0", "c"),
        ),
        (
            "radarr.1.txt",
            "2026-06-15T10:00:00Z",
            line("10:00:00.0", "a"),
        ),
        (
            "radarr.debug.txt",
            "2026-06-15T11:50:00Z",
            line("11:50:00.0", "debug"),
        ),
    ]);
    let home = Home::with_config(&arr_config("radarr", &fake.url));
    let run = home.run(&["logs", "radarr"]);
    assert_eq!(texts(&run), ["Info|X|c", "Info|X|d", "Info|X|e"]);
    assert_eq!(coverage(&run)[2], true, "an older file exists");
    assert_eq!(
        fake.lines(),
        [
            "GET /api/v3/log/file",
            "GET /api/v3/log/file/radarr%2Etxt",
            "GET /api/v3/log/file/radarr%2E0%2Etxt"
        ]
    );
    let all = home.run(&["logs", "radarr", "--since", "1d"]);
    assert_eq!(texts(&all).len(), 5);
    let [zone, applied, reaches, oldest] = coverage(&all);
    assert_eq!(
        (zone, applied, reaches),
        (json!("derived"), json!(true), json!(false))
    );
    assert_eq!(oldest, "2026-06-15T10:00:00Z");
}

#[test]
fn an_idle_app_does_not_get_a_wrong_zone() {
    // The newest line is exactly three hours old, which looks like UTC-3 against the clock of the server.
    let fake = arr_with_files(vec![(
        "radarr.txt",
        "2026-06-15T09:00:00Z",
        "2026-06-15 09:00:00.0|Info|X|last\n".to_owned(),
    )]);
    let home = Home::with_config(&arr_config("radarr", &fake.url));
    let run = home.run(&["logs", "radarr", "--since", "4h"]);
    assert_eq!(times(&run), ["2026-06-15T09:00:00Z"]);
    assert_eq!(home.run(&["logs", "radarr"]).json["total"], 0);

    // Plex has the same problem. Its log does not hold our request when debug logging is off.
    let log = "Jun 15, 2026 09:00:00.000 [1] INFO - last\n";
    let app = with_log(log, NOON);
    let home = Home::with_config(&plex_config(&app.url));
    let run = home.run(&["logs", "plex"]);
    assert_eq!(
        coverage(&run),
        [json!(null), json!(false), json!(null), json!(null)]
    );
    assert_eq!(run.json["items"][0]["text"], log.trim_end());
    let text = home.run(&["logs", "plex", "-o", "text"]).out;
    assert!(text.contains("! --since was not applied"), "{text}");
}

// Plex

fn plex_log(lines: &[&str]) -> String {
    let mut log = String::new();
    for line in lines {
        let (time, text) = line.split_once(" - ").unwrap();
        writeln!(log, "{time} [1400] INFO - {text}").unwrap();
    }
    log
}

/// The line that Plex writes when it gets the request for its logs.
fn own_request(time: &str) -> String {
    format!(
        "{time} [1400] DEBUG - Request: [192.0.2.1:5 (Subnet)] GET {OWN_REQUEST} (2 live) #1 Token (Ann)\n"
    )
}

fn plex_home(log: &str, more: &str) -> (Home, FakeApp) {
    let app = with_log(log, NOON);
    (Home::with_config(&(plex_config(&app.url) + more)), app)
}

#[test]
fn the_recorded_bundle_of_plex_is_read() {
    for version in VERSIONS {
        let app = recorded(version);
        let home = Home::with_config(&plex_config(&app.url));
        let run = run_at(
            &home,
            "2026-12-27T23:10:00Z",
            &["logs", "plex", "--limit", "1000"],
        );
        let [zone, applied, reaches, oldest] = coverage(&run);
        assert_eq!(
            (zone, applied, reaches),
            (json!("derived"), json!(true), json!(false))
        );
        assert!(
            oldest.as_str().unwrap().starts_with("2026-12-27T23:04:"),
            "{oldest}"
        );
        let lines = fixture_text("plex", version, "log-lines.txt")
            .lines()
            .count();
        assert_eq!(
            run.json["total"],
            lines - 2,
            "all but the two about our own request"
        );
        assert!(
            !run.out.contains("not the server"),
            "another log is in the bundle"
        );
        let seen = app.seen();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].path(), "/diagnostics/logs");
        let mark = seen[0].query("mediactl").unwrap();
        assert!(mark.len() == 16 && mark.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!run.out.contains(&mark), "{}", run.out);

        // Known noise is dropped, and what is left is real.
        let errors = run_at(&home, "2026-12-27T23:10:00Z", &["logs", "plex", "--errors"]);
        let kept = texts(&errors).join("\n");
        assert!(
            !kept.contains("Crash reporting") && !kept.contains("plug-in ["),
            "{kept}"
        );
        let expected = if version == "oldest" {
            "last_write_time"
        } else {
            "Error 401 requesting"
        };
        assert!(kept.contains(expected), "{kept}");
    }
}

#[test]
fn a_zone_with_three_quarters_of_an_hour_is_derived() {
    let log = plex_log(&["Jun 15, 2026 16:44:00 - old", "Jun 15, 2026 16:46:00 - new"])
        + &own_request("Jun 15, 2026 17:45:01.500");
    let (home, _app) = plex_home(&log, "");
    let run = home.run(&["logs", "plex"]);
    assert_eq!(times(&run)[0], "2026-06-15T11:01:00Z");
    assert_eq!(
        (run.json["total"].clone(), coverage(&run)[2].clone()),
        (json!(1), json!(true))
    );
}

#[test]
fn a_clock_that_is_seven_minutes_wrong_gives_no_zone() {
    let log =
        plex_log(&["Jun 14, 2026 01:00:00 - old"]) + &own_request("Jun 15, 2026 12:07:00.000");
    let (home, _app) = plex_home(&log, "");
    let run = home.run(&["logs", "plex"]);
    assert_eq!(
        coverage(&run),
        [json!(null), json!(false), json!(null), json!(null)]
    );
    assert_eq!(run.json["total"], 1, "the old line is not dropped");
    let (home, _app) = plex_home(&log, "timezone = \"Etc/UTC\"\n");
    let run = home.run(&["logs", "plex"]);
    assert_eq!(
        (run.json["total"].clone(), coverage(&run)[0].clone()),
        (json!(0), json!("config"))
    );
}

#[test]
fn a_change_of_daylight_saving_time_in_the_window_is_followed() {
    let log = plex_log(&[
        "Oct 25, 2026 01:30:00 - a",
        "Oct 25, 2026 02:30:00 - b",
        "Oct 25, 2026 02:10:00 - c",
        "Oct 25, 2026 03:30:00 - d",
    ]) + &own_request("Oct 25, 2026 04:00:00.000");
    let app = with_log(&log, "Sun, 25 Oct 2026 03:00:00 GMT");
    let home = Home::with_config(&(plex_config(&app.url) + "timezone = \"Europe/Amsterdam\"\n"));
    let run = run_at(
        &home,
        "2026-10-25T03:00:00Z",
        &["logs", "plex", "--since", "2h30m"],
    );
    assert_eq!(run.kind(), "usage", "a span has one unit");
    let run = run_at(
        &home,
        "2026-10-25T03:00:00Z",
        &["logs", "plex", "--since", "150m"],
    );
    assert_eq!(
        times(&run)[..3],
        [
            "2026-10-25T00:30:00Z",
            "2026-10-25T01:10:00Z",
            "2026-10-25T02:30:00Z"
        ]
    );
    assert_eq!(coverage(&run)[2], true);
}

#[test]
fn a_log_that_crosses_new_year_keeps_its_order() {
    let log = plex_log(&[
        "Dec 31, 2026 22:59:59 - too old",
        "Dec 31, 2026 23:59:59 - last year",
        "Jan 1, 2027 00:00:01 - this year",
    ]) + &own_request("Jan 1, 2027 00:30:00.000");
    let app = with_log(&log, "Fri, 01 Jan 2027 00:30:00 GMT");
    let home = Home::with_config(&plex_config(&app.url));
    let run = run_at(&home, "2027-01-01T00:30:00Z", &["logs", "plex"]);
    assert_eq!(
        texts(&run)[..2],
        ["[1400] INFO - last year", "[1400] INFO - this year"]
    );
    assert_eq!(times(&run)[0], "2026-12-31T23:59:59Z");
}

#[test]
fn rotated_plex_files_are_one_log() {
    let app = FakeApp::start(|request| {
        let newest = plex_log(&["Jun 15, 2026 11:58:00 - three"])
            + &own_request("Jun 15, 2026 12:00:00.000");
        bundle(
            &[
                ("Plex Media Server.log", &with_mark(&newest, request)),
                (
                    "../../Plex Media Server.1.log",
                    "Jun 15, 2026 11:57:00.000 [1400] INFO - two",
                ),
                (
                    "logs/Plex Media Server.2.log",
                    "Jun 15, 2026 11:56:00.000 [1400] INFO - one\n",
                ),
            ],
            NOON,
        )
    });
    let home = Home::with_config(&plex_config(&app.url));
    let run = home.run(&["logs", "plex", "--grep", "INFO"]);
    assert_eq!(
        texts(&run),
        [
            "[1400] INFO - one",
            "[1400] INFO - two",
            "[1400] INFO - three"
        ]
    );
}

#[test]
fn a_bundle_that_is_no_zip_is_a_bad_response() {
    for answer in [
        Reply::text(200, "PK no zip"),
        Reply::html(),
        bundle(&[("Other.log", "x")], NOON),
    ] {
        let app = FakeApp::start(move |_| answer.clone());
        let run = Home::with_config(&plex_config(&app.url)).run(&["logs", "plex"]);
        assert_eq!(
            (run.kind().as_str(), run.out.as_str()),
            ("bad_response", "")
        );
    }
}

// Jackett and Tdarr

#[test]
fn the_recorded_log_of_jackett_has_its_zone() {
    for version in VERSIONS {
        let app = jackett(version);
        let home = Home::with_config(&jackett_config(&app.url));
        let run = run_at(&home, "2026-12-27T21:30:00Z", &["logs", "jackett"]);
        assert_eq!(run.json["total"], 5);
        assert!(times(&run).is_sorted(), "{:?}", times(&run));
        assert_eq!(coverage(&run)[0], "source");
        let last = &run.json["items"][4];
        assert_eq!(last["level"], "error");
        assert!(
            last["text"]
                .as_str()
                .unwrap()
                .starts_with("System.Exception: FlareSolverr API URL")
        );
        assert!(!run.out.contains("Set-Cookie"));
    }
    // Without the password there is no log, and the hint says what to do.
    let app = jackett("latest");
    let home = Home::with_config(&format!(
        "[services.jackett]\nurl = \"{}\"\napi_key = \"{JACKETT_KEY}\"\n",
        app.url
    ));
    let run = home.run(&["logs", "jackett"]);
    assert_eq!(run.kind(), "not_configured");
    assert!(
        run.hint().contains("jackett.admin_password"),
        "{}",
        run.hint()
    );
}

/// The recorded log, read so long after its newest line. Nothing happened in between.
fn recorded_tdarr(
    version: &str,
    idle_minutes: i64,
    time_now: impl FnOnce(Timestamp) -> Reply,
) -> FakeApp {
    let recorded = fixture("tdarr", version, "facts.json")["utc_now"].clone();
    let recorded: Timestamp = recorded.as_str().unwrap().parse().unwrap();
    let now = recorded + SignedDuration::from_mins(idle_minutes);
    let log = fixture_text("tdarr", version, "server-log.txt");
    tdarr(log, now, time_now(now))
}

fn tdarr_logs(app: &FakeApp, more: &str) -> Run {
    let home = Home::with_config(&(tdarr_config(&app.url) + more));
    run_at(
        &home,
        "2026-12-28T01:00:00Z",
        &["logs", "tdarr", "--since", "24h"],
    )
}

/// The time of the last line in each recording. The lab was in India, 5:30 ahead of UTC.
const NEWEST_OF_TDARR: [(&str, &str); 2] = [
    ("oldest", "2026-12-27T23:22:32.504Z"),
    ("latest", "2026-12-27T23:24:03.467Z"),
];

#[test]
fn an_idle_tdarr_has_the_right_times() {
    for (version, newest) in NEWEST_OF_TDARR {
        // At a multiple of 15 minutes, the age of the line looks like a part of the zone.
        for idle_minutes in [0, 15, 45, 60, 67, 600] {
            let app = recorded_tdarr(version, idle_minutes, time_in_india);
            let run = tdarr_logs(&app, "");
            assert_eq!(coverage(&run)[0], "derived", "{version} {idle_minutes}");
            assert_eq!(
                times(&run).last(),
                Some(&newest),
                "{version} {idle_minutes}"
            );
        }
    }
}

#[test]
fn without_the_clock_of_tdarr_its_zone_is_not_known() {
    let answers = [
        Reply::text(404, ""),
        Reply::text(401, ""),
        Reply::text(500, ""),
        Reply::dropped(),
        Reply::html(),
        Reply::text(200, ""),
        Reply::text(200, "now"),
        Reply::json(&json!("1798435766836")),
        Reply::json(&json!({"time": 1_798_435_766_836_i64})),
        Reply::json(&json!(null)),
        Reply::json(&json!(-1)),
        Reply::json(&json!(0)),
        Reply::json(&json!(i64::MIN)),
        Reply::json(&json!(i64::MAX)),
        Reply::json(&json!(1e300)),
    ];
    for (version, _) in NEWEST_OF_TDARR {
        for answer in &answers {
            // With a newest line of this moment, the old guess would find a zone.
            let app = recorded_tdarr(version, 0, |_| answer.clone());
            let run = tdarr_logs(&app, "");
            let [zone, applied, ..] = coverage(&run);
            assert_eq!((zone, applied), (json!(null), json!(false)), "{answer:?}");
            assert_ne!(run.json["total"], 0, "{answer:?}");
        }
    }
}

/// A clock that gives the true time would look like a server in UTC.
#[test]
fn a_zone_that_puts_the_newest_line_of_tdarr_in_the_future_is_wrong() {
    let true_time = |now: Timestamp| Reply::json(&now.as_millisecond().into());
    for (version, _) in NEWEST_OF_TDARR {
        let run = tdarr_logs(&recorded_tdarr(version, 0, true_time), "");
        let [zone, applied, ..] = coverage(&run);
        assert_eq!((zone, applied), (json!(null), json!(false)), "{version}");
    }
}

#[test]
fn tdarr_is_asked_for_its_time_only_when_that_helps() {
    let read_log = "GET /api/v2/get-server-log".to_owned();
    for (version, newest) in NEWEST_OF_TDARR {
        let app = recorded_tdarr(version, 60, time_in_india);
        tdarr_logs(&app, "");
        let ask = "POST /api/v2/get-time-now {}".to_owned();
        assert_eq!(app.lines(), [read_log.clone(), ask]);

        let app = recorded_tdarr(version, 60, time_in_india);
        let run = tdarr_logs(&app, "timezone = \"Asia/Kolkata\"\n");
        assert_eq!(coverage(&run)[0], "config");
        assert_eq!(times(&run).last(), Some(&newest));
        assert_eq!(app.lines(), std::slice::from_ref(&read_log));
    }
}

#[test]
fn the_recorded_log_of_tdarr_is_read() {
    for version in VERSIONS {
        let app = recorded_tdarr(version, 0, time_in_india);
        let home = Home::with_config(&tdarr_config(&app.url));
        let run = run_at(
            &home,
            "2026-12-27T23:30:00Z",
            &["logs", "tdarr", "--errors"],
        );
        let [zone, applied, ..] = coverage(&run);
        assert_eq!((zone, applied), (json!("derived"), json!(true)));
        assert!(run.json["total"].as_u64().unwrap() >= 5, "{}", run.out);
        assert!(
            times(&run)
                .iter()
                .all(|time| time.starts_with("2026-12-27T23:"))
        );
        assert!(!run.out.contains("Exit approved"));
        let trace = texts(&run)
            .into_iter()
            .any(|text| text.contains("TypeError") && text.contains("\n    at "));
        assert_eq!(trace, version == "oldest");
    }
}

/// Tdarr gives only the end of its log, and that can start in the middle of a line, so inside a secret.
#[test]
fn a_line_of_tdarr_without_its_start_is_not_shown() {
    let half = TDARR_KEY[4..].to_owned();
    let log = format!(
        "{half} is wrong ERROR\n[2026-06-15T10:00:00.000] [ERROR] Tdarr_Server - x\n    at y\n"
    );
    let now = "2026-06-15T03:07:00Z".parse().unwrap();
    let app = tdarr(log, now, Reply::text(404, ""));
    let home = Home::with_config(&tdarr_config(&app.url));
    let run = run_at(&home, "2026-06-15T00:00:00Z", &["logs", "tdarr"]);
    assert_eq!(coverage(&run)[0], Value::Null, "the zone is not known");
    assert!(!run.out.contains(&half), "{}", run.out);
    assert_eq!(texts(&run).len(), 1);
    assert!(texts(&run)[0].ends_with("Tdarr_Server - x\n    at y"));
}

/// The end of a very long note can start inside a secret too.
#[test]
fn a_note_without_its_start_is_not_shown() {
    let home = Home::with_config(&format!(
        "{}[logs.sources.app]\ncommand = [\"loud\"]\n[logs.sources.box]\ndocker = \"box\"\n",
        arr_config("radarr", "http://127.0.0.1:1")
    ));
    // The buffer drops its start when it has more than twice the limit. The second part does that, and what is left
    // starts 10 characters after the start of the key.
    let limit = 8 << 10;
    let before = limit + 90;
    let after = 2 * limit - 100 - before - RADARR_KEY.len();
    let script = format!(
        "fill() {{ head -c $1 /dev/zero | tr '\\0' \"$2\"; }}\n\
         {{ fill {before} x; printf %s '{RADARR_KEY}'; fill {after} ' '; }} >&2; sleep 0.3; fill 200 ' ' >&2; exit 1"
    );
    home.add_program("loud", &script);
    home.add_program("docker", &script);
    for name in ["app", "box"] {
        let run = home.run(&["logs", name]);
        assert_eq!(run.kind(), "bad_response");
        assert!(!run.err.contains(&RADARR_KEY[10..]), "{}", run.err);
    }
}

#[test]
fn a_note_shows_no_part_of_a_secret_with_spaces() {
    let home = Home::with_config(&format!(
        "{}[logs.sources.app]\ncommand = [\"loud\"]\n",
        arr_config("radarr", "http://127.0.0.1:1").replace(RADARR_KEY, SPACED_SECRET)
    ));
    for text in around_the_cut(300) {
        home.add_program("loud", &format!("echo '{text}' >&2; exit 1"));
        let run = home.run(&["logs", "app"]);
        assert_eq!(run.kind(), "bad_response");
        assert!(run.err.contains("exit code 1: z z"), "{}", run.err);
        assert_no_part(&run.err);
    }
}

// What is the same for each API

/// The config of a service at this address.
type ConfigOf = fn(&str) -> String;

#[test]
fn every_api_source_fails_with_the_right_kind() {
    let configs: [(&str, ConfigOf); 3] = [
        ("radarr", |url| arr_config("radarr", url)),
        ("plex", plex_config),
        ("tdarr", |url| tdarr_config(url) + "timeout_seconds = 1\n"),
    ];
    for (name, config) in configs {
        for (kind, answer) in [
            ("auth", Reply::text(401, "")),
            ("bad_response", Reply::html()),
            // It drops the connection after 3 s, so without our own limit the kind would be another one.
            ("timeout", Reply::slow()),
        ] {
            let app = FakeApp::start(move |_| answer.clone());
            let run = Home::with_config(&config(&app.url)).run(&["logs", name]);
            assert_eq!(
                (run.kind().as_str(), run.out.as_str()),
                (kind, ""),
                "{name}"
            );
        }
        let down = Home::with_config(&config("http://127.0.0.1:1")).run(&["logs", name]);
        assert_eq!(down.kind(), "unreachable", "{name}");
    }
}

/// The first and the last time that can be written, and one a moment away from each.
const FARTHEST: [&str; 4] = [
    "-009999-01-02T01:59:59Z",
    "-009999-01-02T02:00:30Z",
    "9999-12-30T22:00:00Z",
    "9999-12-30T21:59:30Z",
];

#[test]
fn a_time_at_the_end_of_all_times_is_read_by_every_source() {
    let [radarr, plex, jackett] = [
        recorded_arr("radarr", "latest"),
        support::plex::recorded("latest"),
        jackett("latest"),
    ];
    let tdarr = recorded_tdarr("latest", 0, time_in_india);
    let home = Home::with_config(&format!(
        "{}{}{}{}[logs.sources.nas]\nfile = \"nas.log\"\n[logs.sources.app]\ncommand = [\"give-log\"]\n",
        arr_config("radarr", &radarr.url),
        plex_config(&plex.url),
        jackett_config(&jackett.url),
        tdarr_config(&tdarr.url)
    ));
    fs::write(home.config_dir().join("nas.log"), "2026-06-15 11:00:00 x\n").unwrap();
    home.add_program("give-log", "echo '2026-06-15T11:00:00Z x'");
    for since in FARTHEST {
        for name in ["radarr", "plex", "jackett", "tdarr", "nas", "app"] {
            let run = home.run(&["logs", name, &format!("--since={since}")]);
            assert_eq!(run.code, 0, "{name} {since}: {}", run.err);
            if since.starts_with('-') {
                assert_ne!(run.json["total"], 0, "{name} {since}");
            }
        }
    }
}

#[test]
fn an_empty_log_is_not_an_error() {
    let empty = arr_with_files(Vec::new());
    let home = Home::with_config(&arr_config("radarr", &empty.url));
    let run = home.run(&["logs", "radarr"]);
    assert_eq!((run.code, &run.json["items"]), (0, &json!([])));
    let text = home.run(&["logs", "radarr", "-o", "text"]).out;
    assert!(text.starts_with("No lines\n"), "{text}");
    let now = "2026-06-15T12:00:00Z".parse().unwrap();
    let app = tdarr(String::new(), now, time_in_india(now));
    let run = Home::with_config(&tdarr_config(&app.url)).run(&["logs", "tdarr"]);
    assert_eq!((run.code, &run.json["total"]), (0, &json!(0)));
}

#[test]
fn a_name_must_be_a_service_or_a_source() {
    let home = Home::with_config(
        "[services.transmission]\nurl = \"http://127.0.0.1:1\"\n[logs.sources.backup]\nfile = \"backup.log\"\n",
    );
    let unknown = home.run(&["logs", "nope"]);
    assert_eq!(unknown.kind(), "not_configured");
    let hint = unknown.hint();
    assert!(
        hint.contains("transmission") && hint.contains("backup"),
        "{hint}"
    );
    let none = home.run(&["logs", "transmission"]);
    assert_eq!(none.kind(), "not_configured");
    assert!(none.hint().contains("docker ="), "{}", none.hint());
    assert_eq!(
        Home::new().run(&["logs", "radarr"]).kind(),
        "not_configured"
    );
}

// Files

/// A home with the source `nas`, which is a file with this text and this time of the last write.
fn file_home(text: &str, written: &str) -> Home {
    let home = Home::with_config("[logs.sources.nas]\nfile = \"nas.log\"\n");
    let path = home.config_dir().join("nas.log");
    write(&path, text, 0o600);
    set_written(&home, written);
    home
}

fn set_written(home: &Home, written: &str) {
    let time: jiff::Timestamp = written.parse().unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(time.as_second().unsigned_abs());
    let file = fs::File::options()
        .write(true)
        .open(home.config_dir().join("nas.log"))
        .unwrap();
    file.set_modified(time).unwrap();
}

#[test]
fn a_file_gets_its_zone_from_the_time_of_its_last_write() {
    let home = file_home(
        "Jun 15 11:00:00 nas backup: one\nJun 15 13:30:00 nas backup: Error two\n",
        "2026-06-15T11:30:01Z",
    );
    let amsterdam = || Input {
        time_zone: Some(jiff::tz::TimeZone::get("Europe/Amsterdam").unwrap()),
        ..Input::default()
    };
    let run = home.run_with(&["logs", "nas"], amsterdam());
    assert_eq!(times(&run), ["2026-06-15T11:30:00Z"]);
    assert_eq!(texts(&run), ["nas backup: Error two"]);
    assert_eq!(run.json["items"][0]["level"], "error");
    assert_eq!(
        coverage(&run),
        [
            json!("derived"),
            json!(true),
            json!(true),
            json!("2026-06-15T09:00:00Z")
        ]
    );
    // Somebody touched or copied the file, so nothing tells the zone. The second time looks like a zone, but it is not
    // the one of this machine.
    for written in ["2026-06-15T11:37:00Z", "2026-06-15T12:30:01Z"] {
        set_written(&home, written);
        let run = home.run_with(&["logs", "nas"], amsterdam());
        assert_eq!(coverage(&run)[1], false, "{written}");
    }
}

/// Such a source belongs to no service, so it can have a zone of its own.
#[test]
fn a_source_with_its_own_zone_applies_since() {
    let log = "2026-06-15 07:29:00 ERROR old\n2026-06-15 07:31:00 ERROR new\n";
    for (source, name) in [
        ("[logs.sources.app]\nfile = \"app.log\"", "app"),
        ("[logs.sources.app]\ncommand = [\"give-log\"]", "app"),
        // It goes before the one of the service.
        (
            "[services.plex]\nurl = \"http://127.0.0.1:1\"\ntimezone = \"UTC\"\n[services.plex.logs]\nfile = \"app.log\"",
            "plex",
        ),
    ] {
        let home = Home::with_config(&format!("{source}\ntimezone = \"America/Toronto\"\n"));
        write(&home.config_dir().join("app.log"), log, 0o600);
        home.add_program("give-log", &format!("printf '{log}'"));
        let run = home.run(&["logs", name, "--since", "30m"]);
        assert_eq!(texts(&run), ["ERROR new"], "{source}");
        assert_eq!(times(&run), ["2026-06-15T11:31:00Z"]);
        assert_eq!(coverage(&run)[0], "config");
    }
    for wrong in [
        "file = \"x\"\ntimezone = \"Mars/Base\"",
        "docker = \"x\"\ntimezone = \"UTC\"",
    ] {
        let run =
            Home::with_config(&format!("[logs.sources.app]\n{wrong}\n")).run(&["logs", "app"]);
        assert_eq!(run.kind(), "not_configured");
        assert!(run.err.contains("logs.sources.app.timezone"), "{}", run.err);
    }
}

#[test]
fn a_huge_file_is_read_from_its_end() {
    let home = file_home("", "2026-06-15T12:00:00Z");
    let path = home.config_dir().join("nas.log");
    // 3 GB without a line end, which no test could read in time. The file system stores nothing of it.
    let file = fs::File::create(&path).unwrap();
    file.set_len(3 << 30).unwrap();
    drop(file);
    let mut text = String::from("\n");
    let filler = "x".repeat(200);
    for minute in 0..60 {
        for number in 0..200 {
            writeln!(text, "2026-06-15T10:{minute:02}:00Z line {number} {filler}").unwrap();
        }
    }
    text.push_str("2026-06-15T11:30:00Z the newest\n");
    std::io::Write::write_all(
        &mut fs::File::options().append(true).open(&path).unwrap(),
        text.as_bytes(),
    )
    .unwrap();
    let started = Instant::now();
    let run = home.run(&["logs", "nas"]);
    assert_eq!(texts(&run), ["the newest"]);
    assert_eq!(coverage(&run)[2], true);
    let run = home.run(&["logs", "nas", "--since", "90m", "--limit", "3"]);
    assert_eq!(run.json["total"], 30 * 200 + 1);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_file_that_cannot_be_read_is_not_an_empty_log() {
    let home = Home::with_config(
        "[logs.sources.gone]\nfile = \"gone.log\"\n[logs.sources.folder]\nfile = \".\"\n[logs.sources.pipe]\nfile = \"pipe\"\n",
    );
    nix::unistd::mkfifo(
        &home.config_dir().join("pipe"),
        nix::sys::stat::Mode::S_IRWXU,
    )
    .unwrap();
    for name in ["gone", "folder", "pipe"] {
        let run = home.run(&["logs", name]);
        assert_eq!(
            (run.kind().as_str(), run.out.as_str()),
            ("not_configured", ""),
            "{name}"
        );
    }
}

// Lines

#[test]
fn a_hostile_line_cannot_change_the_terminal_or_leak_a_secret() {
    let many = "y".repeat(100_000);
    let log = format!(
        "2026-06-15T11:50:00Z ERROR \u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{7}\u{202e}evil\r\n\
         2026-06-15T11:51:00Z GET /x?apikey=hidden99&t=1 with {RADARR_KEY}\n\
         2026-06-15T11:52:00Z {many}\n"
    );
    let home = Home::with_config(&format!(
        "{}logs = {{ file = \"radarr.log\" }}\n",
        arr_config("radarr", "http://127.0.0.1:1")
    ));
    let mut bytes = log.into_bytes();
    bytes.extend_from_slice(b"2026-06-15T11:53:00Z broken \xff\xfe text\n");
    fs::write(home.config_dir().join("radarr.log"), bytes).unwrap();
    // Reading a file needs no secret, and still none may be shown.
    let run = home.run(&["logs", "radarr"]);
    let lines = texts(&run);
    assert_eq!(lines[0], "ERROR red evil");
    assert_eq!(lines[1], "GET /x?apikey=<redacted>&t=1 with <redacted>");
    assert!(lines[2].len() < 20_000);
    assert_eq!(run.json["items"][2]["cut"], true);
    assert_eq!(run.json["items"][0]["cut"], false);
    assert_eq!(lines[3], "broken \u{fffd}\u{fffd} text");
    let text = home.run(&["logs", "radarr", "-o", "text"]).out;
    assert!(text.contains("yyy [cut]\n") && !text.contains('\u{1b}'));
}

/// `logs` shows the whole line, because the path of a request says what failed. An announce link is the exception.
#[test]
fn a_line_keeps_its_links_but_not_the_passkey_of_an_announce_link() {
    let home = file_home(
        "2026-06-15T11:50:00Z Failed: http://jackett:9117/api/v2.0/indexers/one/results\n\
         2026-06-15T11:51:00Z magnet:?xt=urn:btih:abc&tr=http%3A%2F%2Ft.example%2FPASSKEY123456%2Fannounce\n\
         2026-06-15T11:52:00Z https://t.example/PASSKEY123456/announce: timeout\n",
        "2026-06-15T12:00:00Z",
    );
    assert_eq!(
        texts(&home.run(&["logs", "nas"])),
        [
            "Failed: http://jackett:9117/api/v2.0/indexers/one/results",
            "magnet:?xt=urn:btih:abc&tr=http%3A%2F%2Ft.example%2F<redacted>%2Fannounce",
            "https://t.example/<redacted>/announce: timeout",
        ]
    );
    // A pattern sees the text as it is shown, so it can't be used to guess the passkey.
    let run = home.run(&["logs", "nas", "--grep", "PASSKEY"]);
    assert_eq!(run.json["total"], 0);
}

#[test]
fn grep_and_limit_keep_the_newest_matching_lines() {
    let mut log = String::new();
    for minute in 0..50 {
        let word = if minute % 2 == 0 { "even" } else { "odd" };
        writeln!(log, "2026-06-15T11:{minute:02}:00Z line {minute} {word}").unwrap();
    }
    let home = file_home(&log, "2026-06-15T12:00:00Z");
    let run = home.run(&["logs", "nas", "--grep", "line .* even$", "--limit", "2"]);
    assert_eq!(texts(&run), ["line 46 even", "line 48 even"]);
    assert_eq!(
        (&run.json["total"], &run.json["truncated"]),
        (&json!(25), &json!(true))
    );
    let text = home
        .run(&[
            "logs", "nas", "--grep", "even", "--limit", "2", "-o", "text",
        ])
        .out;
    assert_eq!(
        text,
        "2026-06-15T11:46:00.000Z  -        line 46 even\n2026-06-15T11:48:00.000Z  -        line 48 even\n! The newest 2 of 25 lines. Add --limit for more\n"
    );
}

#[test]
fn a_bad_pattern_is_a_usage_error() {
    let home = file_home("", "2026-06-15T12:00:00Z");
    for pattern in ["(", "a{1000}{1000}{1000}", "(?=x)"] {
        let run = home.run(&["logs", "nas", "--grep", pattern]);
        assert_eq!(run.kind(), "usage", "{pattern}");
        assert!(run.error()["message"].as_str().unwrap().contains("--grep"));
    }
}

#[test]
fn a_pattern_cannot_guess_a_secret() {
    let home = Home::with_config(&format!(
        "{}logs = {{ file = \"radarr.log\" }}\n",
        arr_config("radarr", "http://127.0.0.1:1")
    ));
    fs::write(
        home.config_dir().join("radarr.log"),
        format!("2026-06-15T11:50:00Z key {RADARR_KEY}\n"),
    )
    .unwrap();
    let total =
        |pattern: &str| home.run(&["logs", "radarr", "--grep", pattern]).json["total"].clone();
    assert_eq!(total(&RADARR_KEY[..8]), 0);
    assert_eq!(total("key <redacted>"), 1);
}

#[test]
fn a_log_hides_the_secrets_of_other_services_too() {
    let home = Home::with_config(&format!(
        "{}[logs.sources.nas]\nfile = \"nas.log\"\n",
        arr_config("radarr", "http://127.0.0.1:1")
    ));
    let log = format!("2026-06-15T11:50:00Z ERROR key {RADARR_KEY}\n");
    fs::write(home.config_dir().join("nas.log"), log).unwrap();
    assert_eq!(texts(&home.run(&["logs", "nas"])), ["ERROR key <redacted>"]);
    let found = grouped(&home, "nas", "2026-06-15T00:00:00Z");
    assert_eq!(found.groups[0].2, "key <redacted>");
}

#[test]
fn the_config_can_ignore_lines() {
    let home = file_home(
        "2026-06-15T11:50:00Z ERROR known noise 7\n2026-06-15T11:51:00Z ERROR real\n2026-06-15T11:52:00Z fine\n",
        "2026-06-15T12:00:00Z",
    );
    let text = home.config_text();
    home.write_config(&format!("{text}[logs]\nignore = [\"noise \\\\d\"]\n"));
    assert_eq!(
        texts(&home.run(&["logs", "nas", "--errors"])),
        ["ERROR real"]
    );
    assert_eq!(home.run(&["logs", "nas"]).json["total"], 3);
}

// Programs

/// Fakes a program that logs its arguments. `full` is its answer without a since, `since` the one with it.
fn program_home(source: &str, name: &str, full: &str, since: &str) -> Home {
    let home = Home::with_config(&format!("[logs.sources.app]\n{source}\n"));
    home.add_program(
        name,
        &format!(
            "echo \"$*\" >> \"$HOME/argv\"\ncase \"$*\" in *--since*) {since} ;; *) {full} ;; esac"
        ),
    );
    home
}

fn seen_argv(home: &Home) -> Vec<String> {
    let text = fs::read_to_string(home.directory.path().join("home/argv")).unwrap();
    text.lines().map(str::to_owned).collect()
}

#[test]
fn docker_gives_both_of_its_streams_as_one_log() {
    let home = program_home(
        "docker = \"trans-mission\"",
        "docker",
        "echo '2026-06-01T00:00:00.5Z first'; yes '2026-06-02T00:00:00Z more'",
        "echo '2026-06-15T11:10:00.000000001Z out one'
         echo '2026-06-15T11:30:00Z out three'
         echo '2026-06-15T11:20:00Z [2026-06-15 13:20:00.123] ERR rpc.cc:1 err two' >&2
         echo '2026-06-15T11:20:00Z    at Some.Method()' >&2",
    );
    let started = Instant::now();
    let run = home.run(&["logs", "app"]);
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the search for the oldest line stops early"
    );
    assert_eq!(
        texts(&run),
        [
            "out one",
            "[2026-06-15 13:20:00.123] ERR rpc.cc:1 err two\n   at Some.Method()",
            "out three"
        ]
    );
    assert_eq!(run.json["items"][1]["level"], "error");
    assert_eq!(
        coverage(&run),
        [
            json!("source"),
            json!(true),
            json!(true),
            json!("2026-06-01T00:00:00.5Z")
        ]
    );
    assert_eq!(
        seen_argv(&home),
        [
            "logs --timestamps --since 2026-06-15T11:00:00Z trans-mission",
            "logs --timestamps trans-mission"
        ]
    );
    // The newest line of both streams together.
    let newest = home.run(&["logs", "app", "--limit", "1"]);
    assert_eq!(texts(&newest), ["out three"]);
}

#[test]
fn kubernetes_gets_its_arguments_and_its_notes_are_not_the_log() {
    let line = "echo '2026-06-15T11:30:00.123456789Z level=warn msg=slow'; echo 'Defaulted container \"app\"' >&2";
    for (more, prefix) in [
        ("", ""),
        (", context = \"home\"", "--context home "),
        (
            ", kubeconfig = \"/k/config\", context = \"home\"",
            "--kubeconfig /k/config --context home ",
        ),
    ] {
        let home = program_home(
            &format!(
                "kubernetes = {{ namespace = \"media\", target = \"deployment/plex\"{more} }}"
            ),
            "kubectl",
            line,
            line,
        );
        let run = home.run(&["logs", "app"]);
        assert_eq!(texts(&run), ["level=warn msg=slow"]);
        assert_eq!(coverage(&run)[2], false, "the pod is younger");
        assert_eq!(
            seen_argv(&home),
            [
                format!(
                    "{prefix}--namespace media logs deployment/plex --timestamps --since-time 2026-06-15T11:00:00Z"
                ),
                format!("{prefix}--namespace media logs deployment/plex --timestamps")
            ]
        );
    }
}

#[test]
fn journald_gives_times_with_a_zone() {
    let home = program_home(
        "journald = \"backup.service\"",
        "journalctl",
        "echo '-- Journal begins at Mon 2026-06-01 --'; echo '2026-06-15T10:00:00.000000+02:00 nas backup[7]: old'",
        "echo '2026-06-15T13:30:00.123456+0200 nas backup[7]: started'
         echo \"2026-06-15T13:31:00.000000+0200 nas systemd[1]: backup.service: Failed with result 'exit-code'.\"
         echo '-- Boot 0123 --'",
    );
    let run = home.run(&["logs", "app", "--errors"]);
    assert_eq!(
        texts(&run),
        ["nas systemd[1]: backup.service: Failed with result 'exit-code'."]
    );
    assert_eq!(times(&run), ["2026-06-15T11:31:00Z"]);
    assert_eq!(coverage(&run)[2], true);
    assert_eq!(
        seen_argv(&home),
        [
            "--unit backup.service --output short-iso-precise --no-pager --since @1781521200",
            "--unit backup.service --output short-iso-precise --no-pager"
        ]
    );
}

#[test]
fn a_journal_that_may_not_be_read_is_not_an_empty_one() {
    let refused = "echo 'Hint: You are currently not seeing messages from other users and the system.' >&2; echo '-- No entries --'";
    let home = program_home(
        "journald = \"backup.service\"",
        "journalctl",
        refused,
        refused,
    );
    let run = home.run(&["logs", "app"]);
    assert_eq!(run.kind(), "auth");
    assert!(run.hint().contains("systemd-journal"), "{}", run.hint());
}

#[test]
fn a_command_gives_its_output() {
    let home = Home::with_config(
        "[logs.sources.app]\ncommand = [\"show\", \"a b\", \"$HOME\"]\n[logs.sources.local]\ncommand = [\"local\"]\n[logs.sources.plain]\ncommand = [\"plain\"]\n",
    );
    home.add_program(
        "show",
        "echo note >&2; echo \"2026-06-15T11:30:00Z $# $1 $2\"; echo '2026-06-15T09:00:00Z old'",
    );
    home.add_program("local", "echo '2026-06-15 11:30:00 WARN local time'");
    home.add_program("plain", "echo 'ERROR no time'; echo fine");
    let run = home.run(&["logs", "app"]);
    // There is no shell, so nothing is expanded.
    assert_eq!(texts(&run), ["2 a b $HOME"]);
    assert_eq!(coverage(&run)[0], "source");
    let local = home.run(&["logs", "local"]);
    assert_eq!(texts(&local), ["2026-06-15 11:30:00 WARN local time"]);
    assert_eq!(coverage(&local)[1], false, "nothing tells its zone");
    let plain = home.run(&["logs", "plain", "--errors"]);
    assert_eq!(texts(&plain), ["ERROR no time"]);
    assert_eq!(plain.json["items"][0]["at"], Value::Null);
}

#[test]
fn a_program_that_fails_is_an_error_with_its_last_words() {
    let home = Home::with_config(
        "[logs.sources.app]\ndocker = \"x\"\n[logs.sources.slow]\ncommand = [\"slow\"]\ntimeout_seconds = 1\n[logs.sources.none]\ncommand = [\"no-such-program\"]\n",
    );
    home.add_program(
        "docker",
        "echo first >&2; echo 'Error: No such container: x' >&2; exit 1",
    );
    home.add_program("slow", "echo '2026-06-15T11:30:00Z x'; sleep 20");
    let failed = home.run(&["logs", "app"]);
    assert_eq!(
        (failed.kind().as_str(), failed.out.as_str()),
        ("bad_response", "")
    );
    let message = failed.error()["message"].to_string();
    assert!(
        message.contains("exit code 1: Error: No such container: x"),
        "{message}"
    );
    let started = Instant::now();
    assert_eq!(home.run(&["logs", "slow"]).kind(), "timeout");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(home.run(&["logs", "none"]).kind(), "not_configured");
}

#[test]
fn a_name_that_is_an_option_is_refused_and_nothing_runs() {
    for source in [
        "docker = \"--details\"",
        "journald = \"-n1\"",
        "kubernetes = { namespace = \"-A\", target = \"x\" }",
        "kubernetes = { namespace = \"a\", target = \"--all\" }",
        "kubernetes = { namespace = \"a\", target = \"x\", context = \"-x\" }",
    ] {
        let home = Home::with_config(&format!("[logs.sources.app]\n{source}\n"));
        for name in ["docker", "journalctl", "kubectl"] {
            home.add_program(name, "echo ran >> \"$HOME/argv\"");
        }
        assert_eq!(
            home.run(&["logs", "app"]).kind(),
            "not_configured",
            "{source}"
        );
        assert!(
            !home.directory.path().join("home/argv").exists(),
            "{source}"
        );
    }
}

// Grouped errors, for the command `errors`

struct Grouped {
    groups: Vec<(u64, String, String)>,
    reaches_since: Option<bool>,
    oldest_at: Option<String>,
    problem: Option<ErrorKind>,
}

fn grouped(home: &Home, name: &str, since: &str) -> Grouped {
    home.with_runtime(|runtime| {
        let config = runtime.config().unwrap();
        let target = Target::find(config, name).unwrap();
        let report = errors_since(runtime, &target, since.parse().unwrap());
        assert_eq!(report.name, name);
        Grouped {
            groups: report
                .groups
                .into_iter()
                .map(|group| (group.count, group.level.as_str().to_owned(), group.message))
                .collect(),
            reaches_since: report.coverage.and_then(|coverage| coverage.reaches_since),
            oldest_at: report
                .coverage
                .and_then(|coverage| coverage.oldest_at)
                .map(|time| time.to_string()),
            problem: report.problem.map(|problem| problem.kind),
        }
    })
}

fn record(time: &str, level: &str, message: &str) -> Value {
    json!({"time": time, "level": level, "logger": "Import", "message": message, "id": 1})
}

#[test]
fn errors_of_radarr_come_from_its_table_in_utc() {
    let fake = arr_with_table(vec![
        record("2026-06-01T00:00:00Z", "info", "start"),
        record("2026-06-14T00:00:00Z", "error", "too old"),
        record(
            "2026-06-15T10:00:00Z",
            "warn",
            "No files in /downloads/1:\nretry",
        ),
        record(
            "2026-06-15T11:00:00Z",
            "error",
            "No files in /downloads/22:\nretry",
        ),
        record("2026-06-15T11:30:00Z", "fatal", "Disk is full"),
        record(
            "2026-06-15T11:40:00Z",
            "warn",
            "RSS Sync didn't cover the period between a and b",
        ),
        record("2026-06-15T11:50:00Z", "info", "fine"),
    ]);
    let home = Home::with_config(&arr_config("radarr", &fake.url));
    let found = grouped(&home, "radarr", "2026-06-15T00:00:00Z");
    assert_eq!(
        found.groups,
        [
            (
                2,
                "error".to_owned(),
                "Import: No files in /downloads/22: retry".to_owned()
            ),
            (1, "fatal".to_owned(), "Import: Disk is full".to_owned()),
        ]
    );
    assert_eq!((found.reaches_since, found.problem), (Some(true), None));
    assert_eq!(
        fake.lines(),
        [
            "GET /api/v3/log?page=1&pageSize=500&sortKey=time&sortDirection=descending&level=warn",
            "GET /api/v3/log?page=1&pageSize=1&sortKey=time&sortDirection=ascending"
        ]
    );
    let earlier = grouped(&home, "radarr", "2026-05-01T00:00:00Z");
    assert_eq!(earlier.reaches_since, Some(false));
}

#[test]
fn a_long_table_is_read_until_since() {
    let time = |second: u32| {
        format!(
            "2026-06-15T{:02}:{:02}:{:02}Z",
            second / 3600,
            second / 60 % 60,
            second % 60
        )
    };
    let records: Vec<Value> = (0..1700)
        .map(|second| record(&time(second), "error", "again"))
        .collect();
    let fake = arr_with_table(records);
    let home = Home::with_config(&arr_config("sonarr", &fake.url));
    let found = grouped(&home, "sonarr", "2026-06-15T00:15:00Z");
    assert_eq!(found.groups[0].0, 800);
    assert_eq!(
        fake.lines().len(),
        3,
        "two pages and the oldest line: {:?}",
        fake.lines()
    );
}

#[test]
fn errors_of_other_sources_come_from_their_log() {
    let log = plex_log(&["Jun 15, 2026 11:00:00 - fine"])
        + "Jun 15, 2026 11:10:00.000 [1] ERROR - [Req#1a] Cannot read item 5\n"
        + "Jun 15, 2026 11:11:00.000 [2] ERROR - [Req#2b] Cannot read item 77\n"
        + "Jun 15, 2026 11:12:00.000 [2] WARN - NAT: PMP, no answer\n"
        + &own_request("Jun 15, 2026 12:00:00.000");
    let (home, _app) = plex_home(&log, "");
    let found = grouped(&home, "plex", "2026-06-15T11:05:00Z");
    assert_eq!(
        found.groups,
        [(
            2,
            "error".to_owned(),
            "[Req#2b] Cannot read item 77".to_owned()
        )]
    );
    assert_eq!(found.reaches_since, Some(true));
}

#[test]
fn a_source_that_cannot_be_read_is_a_problem_and_not_silence() {
    let home = Home::with_config(&format!(
        "{}[logs.sources.app]\ncommand = [\"no-such-program\"]\n",
        arr_config("radarr", "http://127.0.0.1:1")
    ));
    for (name, kind) in [
        ("radarr", ErrorKind::Unreachable),
        ("app", ErrorKind::NotConfigured),
    ] {
        let found = grouped(&home, name, "2026-06-15T00:00:00Z");
        assert_eq!(
            (found.groups.len(), found.problem),
            (0, Some(kind)),
            "{name}"
        );
    }
}

#[test]
fn only_what_has_a_log_is_a_target() {
    let home = Home::with_config(
        "[services.flaresolverr]\nurl = \"http://a\"\n[services.plex]\nurl = \"http://b\"\n[services.transmission]\nurl = \"http://c\"\nlogs = { docker = \"x\" }\n[services.radarr]\nurl = \"http://d\"\nenabled = false\n[logs.sources.backup]\nfile = \"x\"\n",
    );
    home.with_runtime(|runtime| {
        let targets = Target::all(runtime.config().unwrap());
        let names: Vec<&str> = targets.iter().map(|target| target.name).collect();
        assert_eq!(names, ["plex", "transmission", "backup"]);
    });
}

#[test]
fn a_secret_that_cannot_be_read_does_not_stop_a_log() {
    let home = Home::with_config(
        "[services.radarr]\nurl = \"http://127.0.0.1:1\"\napi_key = { command = [\"locked\"] }\n[logs.sources.nas]\nfile = \"nas.log\"\n",
    );
    home.add_program(
        "locked",
        "echo words-of-stdout; echo words-of-stderr >&2; exit 1",
    );
    let log = "2026-06-15T11:50:00Z fine\n";
    fs::write(home.config_dir().join("nas.log"), log).unwrap();
    let run = home.run(&["logs", "nas"]);
    assert_eq!(texts(&run), ["fine"]);
    assert!(run.err.contains("radarr.api_key"), "{}", run.err);
    assert!(!run.err.contains("words-of"), "{}", run.err);
    // A command that prints only what mediactl knows itself does not read the secrets of others.
    let list = home.run(&["secret", "list"]);
    assert_eq!((list.code, list.err.as_str()), (0, ""));
}

#[test]
fn the_log_of_jackett_fails_with_the_right_kind() {
    let app = jackett("latest");
    let wrong = jackett_config(&app.url).replace(ADMIN_PASSWORD, "another-password");
    let run = Home::with_config(&wrong).run(&["logs", "jackett"]);
    assert_eq!((run.kind().as_str(), run.out.as_str()), ("auth", ""));
    // Only after the login, because a page instead of a login is how Jackett refuses a password.
    for (kind, answer) in [("bad_response", Reply::html()), ("timeout", Reply::slow())] {
        let app = FakeApp::start(move |request| match request.path() {
            "/UI/Login" => Reply::redirect("/UI/Dashboard")
                .header("Set-Cookie", "Jackett=cookie-0123456789; path=/; httponly"),
            _ => answer.clone(),
        });
        let config = jackett_config(&app.url) + "timeout_seconds = 1\n";
        let run = Home::with_config(&config).run(&["logs", "jackett"]);
        assert_eq!((run.kind().as_str(), run.out.as_str()), (kind, ""));
        assert!(
            app.lines()
                .contains(&"GET /api/v2.0/server/logs".to_owned())
        );
    }
    let down = Home::with_config(&jackett_config("http://127.0.0.1:1")).run(&["logs", "jackett"]);
    assert_eq!(down.kind(), "unreachable");
}

// Findings of the review

#[test]
fn an_old_request_of_our_own_does_not_give_a_zone() {
    // Debug logging was on for one run and is off now, so the log has only the request of that run.
    let old = own_request("Jun 15, 2026 09:00:00.000").replace("THIS-ONE", "0123456789abcdef");
    let later = "Jun 15, 2026 09:00:01.000 [1] INFO - last\n";
    for log in [old.clone(), old + later] {
        let (home, _app) = plex_home(&log, "");
        let run = home.run(&["logs", "plex"]);
        assert_eq!(
            coverage(&run),
            [json!(null), json!(false), json!(null), json!(null)],
            "{log}"
        );
    }
}

/// Runs `logs plex` with a clock that lets the wait for a second log end normally.
fn plex_logs(config: &str) -> Run {
    let clock = Clock::at("2026-06-15T12:00:00Z").with_pauses(1);
    let input = Input {
        clock: Some(&clock),
        ..Input::default()
    };
    Home::with_config(config).run_with(&["logs", "plex", "--since", "2h"], input)
}

#[test]
fn a_plex_log_without_the_own_request_is_read_once_more() {
    // The bundles, the zone, and whether the second bundle is shown.
    let cases: [(LateBundles, Value, bool); 5] = [
        // The usual case: the second bundle misses the line about its own request too.
        (&[Some(&[]), Some(&[0])], json!("derived"), true),
        (&[Some(&[]), Some(&[0, 1])], json!("derived"), true),
        (&[Some(&[]), Some(&[1])], json!("derived"), true),
        (&[Some(&[]), Some(&[])], json!(null), true),
        (&[Some(&[]), None], json!(null), false),
    ];
    for (bundles, zone, is_second) in cases {
        let app = with_late_lines(bundles);
        let run = plex_logs(&patient_config(&app.url));
        assert_eq!(coverage(&run)[0], zone, "{bundles:?}");
        let shown = texts(&run).join("\n");
        assert!(shown.contains(EARLY_LINE), "{bundles:?}: {shown}");
        for line in LINES_BETWEEN {
            assert_eq!(shown.contains(line), is_second, "{bundles:?}: {shown}");
        }
        if zone == "derived" {
            assert_eq!(times(&run)[0], "2026-06-15T11:30:00Z", "{bundles:?}");
        }
        let marks: Vec<String> = app
            .seen()
            .iter()
            .map(|request| request.query("mediactl").unwrap())
            .collect();
        assert_eq!(marks.len(), 2, "{bundles:?}");
        assert_ne!(marks[0], marks[1]);
        let is_own = |text: &str| marks.iter().any(|mark| text.contains(mark));
        assert!(!is_own(&run.out), "{bundles:?}: {shown}");
        assert!(
            !shown.contains("about our own request"),
            "{bundles:?}: {shown}"
        );
    }
}

#[test]
fn a_plex_log_is_read_once_when_a_second_look_does_not_help() {
    // The line is there.
    let app = with_late_lines(&[Some(&[0])]);
    assert_eq!(
        coverage(&plex_logs(&patient_config(&app.url)))[0],
        "derived"
    );
    assert_eq!(app.lines().len(), 1);
    // The zone is known without the line.
    let app = with_late_lines(&[Some(&[])]);
    let config = patient_config(&app.url) + "timezone = \"Europe/Berlin\"\n";
    assert_eq!(coverage(&plex_logs(&config))[0], "config");
    assert_eq!(app.lines().len(), 1);
    // Without debug logging the line never comes.
    let app = with_log("Jun 15, 2026 14:00:00.000 [1] INFO - last\n", NOON);
    assert_eq!(
        coverage(&plex_logs(&patient_config(&app.url)))[0],
        json!(null)
    );
    assert_eq!(app.lines().len(), 1);
}

#[test]
fn the_second_look_at_a_plex_log_ends_within_the_time_limit() {
    let log = format!("Jun 15, 2026 13:30:00.000 {EARLY_LINE}\n");
    let calls = Mutex::new(0);
    let app = FakeApp::start(move |_| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        let answer = bundle(&[("Plex Media Server.log", &log)], NOON);
        let wait = if *calls == 1 { 2500 } else { 10_000 };
        Reply::Slow(Duration::from_millis(wait), Box::new(answer))
    });
    let config = plex_config(&app.url).replace("timeout_seconds = 1\n", "timeout_seconds = 3\n");
    let started = Instant::now();
    let run = plex_logs(&config);
    let elapsed = started.elapsed();
    assert!(texts(&run)[0].contains(EARLY_LINE));
    assert_eq!(app.lines().len(), 2, "a second failure is not tried again");
    // A second look with the whole limit would end after 5.5 seconds.
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

#[test]
fn a_derived_zone_is_one_hour_off_before_a_change_and_says_so() {
    let log = plex_log(&[
        "Mar 29, 2026 01:30:00 - winter",
        "Mar 29, 2026 11:00:00 - summer",
    ]) + &own_request("Mar 29, 2026 12:00:00.000");
    let app = with_log(&log, "Sun, 29 Mar 2026 10:00:00 GMT");
    let home = Home::with_config(&plex_config(&app.url));
    let argv = ["logs", "plex", "--since", "11h"];
    let run = run_at(&home, "2026-03-29T10:00:00Z", &argv);
    assert_eq!(coverage(&run)[0], "derived");
    // It was really written at 00:30Z.
    assert_eq!(times(&run)[0], "2026-03-28T23:30:00Z");
    let text = run_at(
        &home,
        "2026-03-29T10:00:00Z",
        &[&argv[..], &["-o", "text"]].concat(),
    )
    .out;
    assert!(
        text.contains("daylight saving") && text.contains("timezone"),
        "{text}"
    );
}

#[test]
fn one_line_with_a_zone_does_not_switch_since_off() {
    let log = "2026-06-01 10:00:00 ERROR old\n2026-06-15T11:59:00Z fine\n";
    let home = file_home(log, "2026-06-15T12:00:00Z");
    let run = home.run(&["logs", "nas"]);
    assert_eq!(run.json["total"], 2);
    assert_eq!(coverage(&run)[1..3], [json!(false), json!(null)]);
    let text = home.run(&["logs", "nas", "-o", "text"]).out;
    assert!(text.contains("! --since was not applied"), "{text}");

    // With a zone in the config nothing is unknown.
    let home = Home::with_config(&format!(
        "{}timezone = \"Europe/Amsterdam\"\nlogs = {{ file = \"radarr.log\" }}\n",
        arr_config("radarr", "http://127.0.0.1:1")
    ));
    fs::write(home.config_dir().join("radarr.log"), log).unwrap();
    let run = home.run(&["logs", "radarr"]);
    assert_eq!(texts(&run), ["fine"]);
    assert_eq!(coverage(&run)[1..3], [json!(true), json!(true)]);
}

#[test]
fn a_search_for_the_oldest_line_that_fails_leaves_it_open() {
    let home = program_home(
        "docker = \"app\"",
        "docker",
        "echo 'No such container' >&2; exit 1",
        "echo '2026-06-15T11:30:00Z x'",
    );
    let run = home.run(&["logs", "app"]);
    assert_eq!(texts(&run), ["x"]);
    assert_eq!(coverage(&run)[2], json!(null));
}

#[test]
fn the_oldest_line_of_docker_can_be_on_either_stream() {
    let home = program_home(
        "docker = \"app\"",
        "docker",
        "echo '2026-06-15T11:20:00Z newer' >&2; sleep 0.5; echo '2026-06-01T00:00:00Z oldest'",
        "echo '2026-06-15T11:30:00Z x'",
    );
    let run = home.run(&["logs", "app"]);
    assert_eq!(
        coverage(&run)[2..],
        [json!(true), json!("2026-06-01T00:00:00Z")]
    );
}

#[test]
fn an_indented_line_of_a_container_is_an_entry_unless_it_comes_at_once() {
    let home = program_home(
        "docker = \"app\"",
        "docker",
        "echo '2026-06-01T00:00:00Z first'",
        "echo '2026-06-15T11:10:00.000Z  * Running on port 5000'
         echo '2026-06-15T11:20:00.000Z   ERROR indented'
         echo '2026-06-15T11:20:00.001Z    at Some.Method()'
         echo '2026-06-15T11:30:00.000Z   fine'",
    );
    assert_eq!(
        texts(&home.run(&["logs", "app"])),
        [
            " * Running on port 5000",
            "  ERROR indented\n   at Some.Method()",
            "  fine"
        ]
    );
    let errors = home.run(&["logs", "app", "--errors"]);
    assert_eq!(errors.json["total"], 1);
}

#[test]
fn a_plex_that_refuses_the_mark_still_gives_its_log() {
    for status in [400, 404] {
        // It logs the call that it refuses, and that line has the mark.
        let log = Mutex::new("Jun 15, 2026 12:00:00.000 [1] INFO - last\n".to_owned());
        let app = FakeApp::start(move |request| {
            let mut log = log.lock().unwrap();
            if request.query("mediactl").is_some() {
                log.push_str(&with_mark(
                    &own_request("Jun 15, 2026 12:00:00.000"),
                    request,
                ));
                return Reply::text(status, "");
            }
            bundle(&[("Plex Media Server.log", &log)], NOON)
        });
        let run = Home::with_config(&plex_config(&app.url)).run(&["logs", "plex"]);
        assert_eq!(texts(&run), ["Jun 15, 2026 12:00:00.000 [1] INFO - last"]);
        assert_eq!(coverage(&run)[..2], [json!(null), json!(false)]);
        let lines = app.lines();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1], "GET /diagnostics/logs");
    }
    // Only for these two. Any other failure is the answer.
    let app = FakeApp::start(|_| Reply::text(401, ""));
    let run = Home::with_config(&plex_config(&app.url)).run(&["logs", "plex"]);
    assert_eq!((run.kind().as_str(), app.lines().len()), ("auth", 1));
}

#[test]
fn a_time_with_a_zone_inside_a_message_does_not_decide_for_the_log() {
    let log = "2026-06-15 10:00:00.0|Error|X|old\n2026-06-15 13:59:00.0|Error|X|new\n2026-06-15T11:00:00Z from a stranger\n";
    let fake = arr_with_files(vec![("radarr.txt", "2026-06-15T11:59:00Z", log.to_owned())]);
    let run = Home::with_config(&arr_config("radarr", &fake.url)).run(&["logs", "radarr"]);
    assert_eq!(texts(&run), ["from a stranger", "Error|X|new"]);
    assert_eq!(coverage(&run)[..2], [json!("derived"), json!(true)]);
}

#[test]
fn warnings_that_were_not_read_are_not_hidden() {
    // A table that never ends: one warning for each second before noon.
    let fake = FakeApp::start(|request| {
        let number = |name| request.query(name).unwrap().parse::<i64>().unwrap();
        let (page, size) = (number("page"), number("pageSize"));
        let noon: jiff::Timestamp = "2026-06-15T12:00:00Z".parse().unwrap();
        let records: Vec<Value> = ((page - 1) * size..page * size)
            .map(|second| {
                let time = noon - jiff::SignedDuration::from_secs(second);
                record(&time.to_string(), "warn", "again")
            })
            .collect();
        Reply::json(&json!({"records": records}))
    });
    let home = Home::with_config(&arr_config("radarr", &fake.url));
    let found = grouped(&home, "radarr", "2026-06-01T00:00:00Z");
    assert_eq!(found.groups[0].0, 50_000);
    assert_eq!(found.reaches_since, Some(false));
    assert_eq!(found.oldest_at.as_deref(), Some("2026-06-14T22:06:41Z"));
}
