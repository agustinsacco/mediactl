//! `errors`: every section finds what is wrong, and one that can't be read is never silence.

mod support;

use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Barrier, Mutex};

use serde_json::{Value, json};
use support::apps::{self, JACKETT_KEY, PLEX_TOKEN, RADARR_KEY, TDARR_KEY, TRANSMISSION_PASSWORD};
use support::library::{Library, VERSIONS, recorded};
use support::logs::table_page;
use support::plex::{LateBundles, OWN_REQUEST, bundle, patient_config, with_late_lines, with_mark};
use support::spaced::{SPACED_SECRET, around_the_cut, assert_no_part};
use support::tdarr::{FILE, FakeTdarr};
use support::{Clock, FakeApp, Home, Input, Reply, Run, Seen};

/// Just after the recordings.
const NOW: &str = "2026-12-28T00:00:00Z";
const HASH: &str = "588550A10B8F81E27E905AB9E1DE4755332B243F";

fn run(home: &Home, argv: &[&str]) -> Run {
    let clock = Clock::at(NOW);
    let input = Input {
        clock: Some(&clock),
        ..Input::default()
    };
    home.run_with(argv, input)
}

fn arr_config(name: &str, url: &str) -> String {
    format!("[services.{name}]\nurl = \"{url}\"\napi_key = \"{RADARR_KEY}\"\ntimeout_seconds = 1\n")
}

/// What a Radarr or Sonarr says when all is well.
fn quiet(request: &Seen) -> Reply {
    match request.path() {
        "/api/v3/health" | "/api/v3/history/since" => Reply::json(&json!([])),
        "/api/v3/queue" => Reply::json(&json!({"totalRecords": 0, "records": []})),
        "/api/v3/log" => table_page(&[], request),
        _ => Reply::text(404, ""),
    }
}

/// The recorded library with the recorded health and log.
fn recorded_arr(app: &'static str, version: &'static str) -> FakeApp {
    let log = support::plex::fixture(app, version, "log.json")["records"]
        .as_array()
        .unwrap()
        .clone();
    Library::new(app, version).start_with(move |request| match request.path() {
        "/api/v3/health" => Some(recorded(app, version, "health.json")),
        "/api/v3/log" => Some(table_page(&log, request)),
        _ => None,
    })
}

/// `[kind, service, count, message]` of each item.
fn found(run: &Run) -> Vec<(String, String, u64, String)> {
    let items = run.json["items"].as_array().unwrap().iter();
    items
        .map(|item| {
            let text = |name: &str| item[name].as_str().unwrap().to_owned();
            (
                text("kind"),
                text("service"),
                item["count"].as_u64().unwrap(),
                text("message"),
            )
        })
        .collect()
}

fn kinds(run: &Run) -> Vec<String> {
    let mut kinds: Vec<String> = found(run).into_iter().map(|item| item.0).collect();
    kinds.dedup();
    kinds
}

fn section<'r>(run: &'r Run, kind: &str, service: &str) -> &'r Value {
    let sections = run.json["sections"].as_array().unwrap();
    sections
        .iter()
        .find(|section| section["section"] == kind && section["service"] == service)
        .unwrap_or_else(|| panic!("no section {kind} of {service}"))
}

#[test]
fn the_recorded_apps_show_their_health_queue_failures_and_log() {
    for version in VERSIONS {
        let (radarr, sonarr) = (
            recorded_arr("radarr", version),
            recorded_arr("sonarr", version),
        );
        let home = Home::with_config(&format!(
            "{}{}",
            arr_config("radarr", &radarr.url),
            arr_config("sonarr", &sonarr.url)
        ));
        let run = run(&home, &["errors"]);
        assert_eq!((run.code, &run.json["ok"]), (20, &json!(false)));
        assert_eq!(run.err, "", "a report that found something is no error");
        // The recorded failures were all given up with a request, like the one of `queue retry`.
        assert_eq!(kinds(&run), ["health", "queue", "log"]);
        for (kind, service, _, message) in found(&run) {
            let expected = match kind.as_str() {
                "health" => ["No indexers", "You are using docker", "New update"].as_slice(),
                "queue" => &["Sample"],
                _ => &["Request Failed", "Unable to retrieve"],
            };
            assert!(
                expected.iter().any(|part| message.contains(part)),
                "{version} {service} {kind}: {message}"
            );
        }
        for item in run.json["items"].as_array().unwrap() {
            let is_now = ["health", "queue"].contains(&item["kind"].as_str().unwrap());
            assert_eq!(item["last_at"].is_null(), is_now, "{item}");
        }
        assert_eq!(section(&run, "log", "sonarr")["since_applied"], true);
        assert_eq!(
            section(&run, "health", "radarr")["since_applied"],
            json!(null)
        );
        assert_eq!(support::library::writes(&radarr), Vec::<String>::new());
    }
}

#[test]
fn nothing_wrong_is_ok() {
    let radarr = FakeApp::start(quiet);
    let home = Home::with_config(&format!(
        "{}[checks.fine]\ncommand = [\"fine\"]\n",
        arr_config("radarr", &radarr.url)
    ));
    home.add_program("fine", "echo warning: nothing");
    let result = run(&home, &["errors"]);
    assert_eq!(
        (result.code, &result.json["ok"], &result.json["total"]),
        (0, &json!(true), &json!(0)),
        "{}",
        result.out
    );
    let text = run(&home, &["errors", "-o", "text"]).out;
    assert!(text.starts_with("Nothing went wrong\n"), "{text}");
}

#[test]
fn a_section_that_cannot_be_read_is_a_problem_and_the_others_are_there() {
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::slow(), "timeout"),
        (Reply::html(), "bad_response"),
        (Reply::text(503, ""), "unreachable"),
        (Reply::json(&json!({})), "bad_response"),
    ] {
        for (path, section_name) in [
            ("/api/v3/health", "health"),
            ("/api/v3/queue", "queue"),
            ("/api/v3/history/since", "download"),
            ("/api/v3/log", "log"),
        ] {
            let reply = reply.clone();
            let radarr = FakeApp::start(move |request| {
                if request.path() == path {
                    reply.clone()
                } else {
                    quiet(request)
                }
            });
            let home = Home::with_config(&arr_config("radarr", &radarr.url));
            let result = run(&home, &["errors"]);
            assert_eq!(
                (result.code, &result.json["ok"], &result.json["total"]),
                (20, &json!(false), &json!(0)),
                "{path} {kind}"
            );
            for section in result.json["sections"].as_array().unwrap() {
                let expected = (section["section"] == section_name).then_some(kind);
                assert_eq!(section["problem"]["kind"].as_str(), expected, "{section}");
            }
        }
    }
}

#[test]
fn a_service_that_is_down_is_said_once_and_hides_nothing() {
    let sonarr = recorded_arr("sonarr", "latest");
    let home = Home::with_config(&format!(
        "{}{}",
        arr_config("radarr", "http://127.0.0.1:1"),
        arr_config("sonarr", &sonarr.url)
    ));
    let result = run(&home, &["errors"]);
    assert_eq!(kinds(&result), ["health", "queue", "log"]);
    assert!(found(&result).iter().all(|item| item.1 == "sonarr"));
    let text = run(&home, &["errors", "-o", "text"]).out;
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("radarr  "))
        .collect();
    assert_eq!(lines, ["radarr  NOT READ: health, queue, download, log"]);
    let only = run(&home, &["errors", "--service", "radarr", "-o", "text"]).out;
    assert!(
        only.starts_with("Nothing went wrong in what could be read\n"),
        "{only}"
    );
}

/// A Transmission with these torrents: hash, name, error.
fn transmission(torrents: Value) -> FakeApp {
    FakeApp::start(move |request| {
        let session = "session-0000000000000001";
        if request.header("x-transmission-session-id") != Some(session) {
            return Reply::text(409, "").header("X-Transmission-Session-Id", session);
        }
        let torrents: Vec<Value> = torrents
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(id, torrent)| {
                let words = torrent[2].as_str().unwrap();
                json!({
                    "id": id, "hashString": torrent[0], "name": torrent[1], "status": 4,
                    "error": u8::from(!words.is_empty()) * 2, "errorString": words
                })
            })
            .collect();
        Reply::json(&json!({"result": "success", "arguments": {"torrents": torrents}}))
    })
}

#[test]
fn a_torrent_error_that_the_queue_repeats_is_one_item() {
    let radarr = FakeApp::start(|request| match request.path() {
        "/api/v3/queue" => Reply::json(&json!({"totalRecords": 1, "records": [
            {"id": 5, "movieId": 1, "title": "Film.2020", "downloadId": HASH, "trackedDownloadStatus": "warning",
             "errorMessage": "Transmission is reporting an error: Unregistered torrent"}
        ]})),
        _ => quiet(request),
    });
    let fake = transmission(json!([
        [HASH.to_lowercase(), "Film.2020", "Unregistered torrent"],
        ["aa", "Fine", ""],
        ["bb", "One", "Tracker is down"],
        ["cc", "Two", "Tracker is down"]
    ]));
    let home = Home::with_config(&format!(
        "{}[services.transmission]\nurl = \"{}/transmission/rpc\"\n",
        arr_config("radarr", &radarr.url),
        fake.url
    ));
    let found = found(&run(&home, &["errors"]));
    let short: Vec<(&str, u64, &str)> = found
        .iter()
        .map(|item| (item.0.as_str(), item.2, item.3.as_str()))
        .collect();
    assert_eq!(
        short,
        [
            (
                "queue",
                1,
                "Film.2020: Transmission is reporting an error: Unregistered torrent"
            ),
            ("torrent", 2, "Tracker is down: One"),
        ]
    );
}

#[test]
fn a_failed_season_pack_counts_once() {
    let event = |id: u32, download: &str| {
        json!({
            "id": id, "seriesId": 1, "episodeId": id, "sourceTitle": "Show.S01", "downloadId": download,
            "date": format!("2026-12-27T23:00:0{id}Z"), "eventType": "downloadFailed", "data": {"message": "No files"}
        })
    };
    let events = json!([event(1, "A"), event(2, "A"), event(3, "A"), event(4, "B")]);
    let sonarr = FakeApp::start(move |request| match request.path() {
        "/api/v3/history/since" => Reply::json(&events),
        _ => quiet(request),
    });
    let home = Home::with_config(&arr_config("sonarr", &sonarr.url));
    let result = run(&home, &["errors"]);
    let expected = (
        "download".to_owned(),
        "sonarr".to_owned(),
        2,
        "Show.S01: No files".to_owned(),
    );
    assert_eq!(found(&result), [expected]);
    assert_eq!(result.json["items"][0]["last_at"], "2026-12-27T23:00:04Z");
    let later = run(&home, &["errors", "--since", "2026-12-27T23:30:00Z"]);
    assert_eq!((later.code, &later.json["total"]), (0, &json!(0)));
}

#[test]
fn a_download_that_was_given_up_on_purpose_is_no_failure() {
    let event = |id: u32, message: &str| {
        json!({
            "id": id, "movieId": id, "sourceTitle": format!("Film.{id}"), "downloadId": format!("{id}"),
            "date": format!("2026-12-27T23:00:0{id}Z"), "eventType": "downloadFailed", "data": {"message": message}
        })
    };
    let events = json!([
        event(1, "Manually marked as failed"),
        event(2, "Failed download detected"),
        event(3, "Encrypted download detected"),
        event(4, "The client says: Manually marked as failed"),
        event(5, "")
    ]);
    let radarr = FakeApp::start(move |request| match request.path() {
        "/api/v3/history/since" => Reply::json(&events),
        _ => quiet(request),
    });
    let home = Home::with_config(&arr_config("radarr", &radarr.url));
    let messages: Vec<String> = found(&run(&home, &["errors"]))
        .into_iter()
        .map(|item| item.3)
        .collect();
    assert_eq!(
        messages,
        [
            "Film.5",
            "Film.4: The client says: Manually marked as failed",
            "Film.3: Encrypted download detected",
            "Film.2: Failed download detected",
        ]
    );
    let history = run(&home, &["history", "--type", "failed"]);
    assert_eq!(history.json["total"], 5, "the history keeps it");
}

/// Two days before `NOW`, in Unix seconds.
const TWO_DAYS_AGO: i64 = 1_798_243_200;

#[test]
fn each_stalled_torrent_is_an_item_and_a_waiting_one_is_none() {
    let torrent = |id: u32, name: &str, status: u32, error: &str| {
        json!({
            "id": id, "hashString": format!("{id}"), "name": name, "status": status, "peersConnected": 0,
            "metadataPercentComplete": 1, "startDate": TWO_DAYS_AGO, "activityDate": 0, "secondsDownloading": 0,
            "error": u8::from(!error.is_empty()) * 2, "errorString": error
        })
    };
    let mut magnet = torrent(2, "magnet", 4, "");
    magnet["metadataPercentComplete"] = 0.into();
    let torrents = json!([
        torrent(1, "Film.1", 4, ""),
        magnet,
        torrent(3, "Film.3", 3, ""),
        torrent(4, "Film.4", 4, "Tracker is down"),
        torrent(5, "Film.5", 0, "")
    ]);
    let fake = apps::transmission_with(torrents);
    let config = |line: &str| {
        Home::with_config(&format!(
            "[services.transmission]\nurl = \"{}/transmission/rpc\"\n{line}",
            fake.url
        ))
    };
    let messages = |home: &Home| -> Vec<String> {
        let result = run(home, &["errors"]);
        let items = found(&result).into_iter();
        items.map(|item| item.3).collect()
    };
    assert_eq!(
        messages(&config("")),
        [
            "stalled, no data for 2d, and no peers: Film.1",
            "stalled, no metadata yet after 2d, and no peers: magnet",
            "Tracker is down: Film.4",
        ]
    );
    assert_eq!(
        messages(&config("stalled_after_seconds = 259200\n")),
        ["Tracker is down: Film.4"]
    );
}

fn tdarr_config(tdarr: &FakeTdarr) -> String {
    // Its log is not recorded in this fake.
    format!(
        "[services.tdarr]\nurl = \"{}\"\napi_key = \"{TDARR_KEY}\"\nlogs = {{ command = [\"true\"] }}\n",
        tdarr.app.url
    )
}

#[test]
fn failed_encodes_have_their_cause_and_cancelled_ones_are_no_failure() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let home = Home::with_config(&tdarr_config(&tdarr));
        let result = run(&home, &["errors", "--since", "7d"]);
        let encodes: Vec<String> = found(&result)
            .into_iter()
            .filter(|item| item.0 == "encode")
            .map(|item| item.3)
            .collect();
        assert!(
            encodes.contains(
                &"encoder not available on this node: /media/tdarr/broken.mkv".to_owned()
            ),
            "{version}: {encodes:?}"
        );
        assert_eq!(section(&result, "encode", "tdarr")["problem"], json!(null));
    }
    let tdarr = FakeTdarr::new("latest");
    {
        let mut state = tdarr.state();
        state.jobs.retain(|job| job["file"] == FILE);
        state.files.retain(|file| file["_id"] == FILE);
    }
    let report = json!({"text": "Item was cancelled by user."});
    tdarr.state().broken = vec![("read-job-file", Reply::json(&report))];
    let home = Home::with_config(&tdarr_config(&tdarr));
    let jobs = run(&home, &["encode", "errors", "--since", "7d"]);
    assert_ne!(jobs.json["total"], 0, "encode errors still lists them");
    let result = run(&home, &["errors", "--since", "7d"]);
    assert!(
        found(&result).iter().all(|item| item.0 != "encode"),
        "{}",
        result.out
    );
}

#[test]
fn more_failed_encodes_than_are_read_are_counted() {
    let tdarr = FakeTdarr::new("latest");
    {
        let mut state = tdarr.state();
        state.files.clear();
        state.jobs.retain(|job| job["status"] == "Transcode error");
        let job = state.jobs[0].clone();
        state.jobs = (0..100)
            .map(|number| {
                let mut job = job.clone();
                job["_id"] = format!("job{number}").into();
                job["file"] = format!("/m/{number}.mkv").into();
                job
            })
            .collect();
    }
    let home = Home::with_config(&tdarr_config(&tdarr));
    let result = run(&home, &["errors", "--since", "7d"]);
    let encodes: Vec<_> = found(&result)
        .into_iter()
        .filter(|item| item.0 == "encode")
        .collect();
    assert_eq!(encodes.iter().map(|item| item.2).sum::<u64>(), 100);
    let last = encodes.iter().find(|item| item.3.contains("older failed"));
    assert_eq!(last.unwrap().2, 60);
}

#[test]
fn warnings_of_the_guard_are_there() {
    let tdarr = FakeTdarr::new("latest");
    let plex = FakeApp::start(|_| Reply::text(401, ""));
    let home = Home::with_config(&format!(
        "{}[services.plex]\nurl = \"{}\"\ntoken = \"{PLEX_TOKEN}\"\n[guard]\nnode = \"lab-node\"\n",
        tdarr_config(&tdarr),
        plex.url
    ));
    assert_eq!(run(&home, &["encode", "guard"]).code, 4);
    let result = run(&home, &["errors", "--service", "tdarr"]);
    let guard: Vec<_> = found(&result)
        .into_iter()
        .filter(|item| item.0 == "guard")
        .collect();
    assert_eq!(guard.len(), 1);
    assert_eq!((guard[0].1.as_str(), guard[0].2), ("tdarr", 1));
    assert!(guard[0].3.contains("plex rejected"), "{}", guard[0].3);
    // A state that lost its content is a problem and not "no warnings".
    let state = home
        .directory
        .path()
        .join("home/.local/state/mediactl/guard.json");
    std::fs::write(state, "{").unwrap();
    let result = run(&home, &["errors", "--service", "tdarr"]);
    assert_eq!(
        section(&result, "guard", "tdarr")["problem"]["kind"],
        "conflict"
    );
}

#[test]
fn checks_and_log_sources_are_there_without_any_service() {
    let home = Home::with_config(
        "[checks.disk]\ncommand = [\"disk\"]\n[checks.gone]\ncommand = [\"no-such-program\"]\n[logs.sources.backup]\nfile = \"backup.log\"\n",
    );
    home.add_program("disk", "echo first; echo '/srv is full'; exit 3");
    let log = "2026-12-27T23:10:00Z ERROR copy 1 failed\n2026-12-27T23:20:00Z ERROR copy 2 failed\n2026-12-27T23:30:00Z done\n";
    std::fs::write(home.config_dir().join("backup.log"), log).unwrap();
    let result = run(&home, &["errors"]);
    let found = found(&result);
    assert_eq!(
        (found[0].1.as_str(), found[0].3.as_str()),
        ("disk", "exit code 3: /srv is full")
    );
    assert_eq!(found[1].1, "gone");
    assert_eq!(
        (found[2].0.as_str(), found[2].1.as_str(), found[2].2),
        ("log", "backup", 2)
    );
    assert_eq!(found.len(), 3);
    assert_eq!(section(&result, "log", "backup")["reaches_since"], false);
    let text = run(&home, &["errors", "-o", "text"]).out;
    assert!(
        text.contains("backup  log\n  ! The log does not go back to --since."),
        "{text}"
    );

    assert_eq!(run(&Home::new(), &["errors"]).kind(), "not_configured");
    assert_eq!(
        run(&Home::with_config(""), &["errors"]).kind(),
        "not_configured"
    );
}

#[test]
fn a_named_service_leaves_out_the_checks_and_the_sources() {
    let radarr = FakeApp::start(quiet);
    let home = Home::with_config(&format!(
        "{}[checks.disk]\ncommand = [\"disk\"]\n[logs.sources.backup]\ncommand = [\"disk\"]\n",
        arr_config("radarr", &radarr.url)
    ));
    home.add_program("disk", "touch \"$0.ran\"; exit 1");
    let result = run(&home, &["errors", "--service", "radarr"]);
    assert_eq!(result.code, 0, "{}", result.out);
    assert!(!home.directory.path().join("bin/disk.ran").exists());
    assert_eq!(
        run(&home, &["errors", "--service", "nope"]).kind(),
        "not_configured"
    );
}

#[test]
fn what_plex_says_about_both_requests_for_its_log_is_no_error() {
    let bundles: [LateBundles; 2] = [&[Some(&[]), Some(&[0])], &[Some(&[]), Some(&[0, 1])]];
    for bundles in bundles {
        let app = with_late_lines(bundles);
        let clock = Clock::at("2026-06-15T12:00:00Z").with_pauses(1);
        let input = Input {
            clock: Some(&clock),
            ..Input::default()
        };
        let run = Home::with_config(&patient_config(&app.url)).run_with(&["errors"], input);
        assert_eq!(found(&run), [], "{bundles:?}");
        assert_eq!(
            section(&run, "log", "plex")["time_zone_source"],
            "derived",
            "{bundles:?}"
        );
    }
}

/// The log of Plex has the key of Radarr, and the check prints the token of Plex.
#[test]
fn no_section_shows_the_secret_of_another_service() {
    let plex = FakeApp::start(|request| match request.path() {
        "/diagnostics/logs" => {
            let log = format!(
                "Dec 27, 2026 23:59:00.000 [1] ERROR - calling with {RADARR_KEY} failed\nDec 28, 2026 00:00:00.000 [1] DEBUG - Request: [127.0.0.1:1 (Loopback)] GET {OWN_REQUEST} (1 live) #1\n"
            );
            bundle(
                &[("Plex Media Server.log", &with_mark(&log, request))],
                "Mon, 28 Dec 2026 00:00:00 GMT",
            )
        }
        "/identity" => Reply::json(
            &json!({"MediaContainer": {"machineIdentifier": "abc", "version": "1.41.0.8992"}}),
        ),
        _ => Reply::json(&json!({"MediaContainer": {"size": 0}})),
    });
    let radarr = FakeApp::start(|request| match request.path() {
        "/api/v3/health" => Reply::json(
            &json!([{"type": "error", "message": format!("Jackett refused {JACKETT_KEY}")}]),
        ),
        _ => quiet(request),
    });
    let home = Home::with_config(&format!(
        "{}[services.plex]\nurl = \"{}\"\ntoken = \"{PLEX_TOKEN}\"\n[services.jackett]\nenabled = false\nurl = \"http://127.0.0.1:1\"\napi_key = \"{JACKETT_KEY}\"\n[checks.nas]\ncommand = [\"nas\"]\n",
        arr_config("radarr", &radarr.url),
        plex.url
    ));
    home.add_program("nas", &format!("echo 'bad token {PLEX_TOKEN}'; exit 1"));
    // The harness also checks that no known secret is in any output.
    let messages: Vec<String> = found(&run(&home, &["errors"]))
        .into_iter()
        .map(|item| item.3)
        .collect();
    assert_eq!(
        messages,
        [
            "Jackett refused <redacted>",
            "exit code 1: bad token <redacted>",
            "calling with <redacted> failed"
        ]
    );
}

/// A tracker puts the passkey of the user in the path of its links, and no pattern can tell which part it is.
#[test]
fn a_link_has_only_its_host_in_health_and_log_messages_and_in_the_warnings_of_status() {
    const LINKS: &str = "magnet:?xt=urn:btih:abc&tr=http://t.example/PASSKEY123456/announce or https://t.example/rss/PASSKEY123456?x=1";
    let deep_path = "x/".repeat(200);
    let log = [json!({
        "time": "2026-12-27T23:00:00Z", "level": "error", "logger": "RssSync",
        "message": format!("Failed: {LINKS} and http://t.example/{deep_path} because it is down")
    })];
    let radarr = FakeApp::start(move |request| match request.path() {
        "/api/v3/system/status" => Reply::json(&json!({"version": "5.0", "appName": "Radarr"})),
        "/api/v3/health" => {
            Reply::json(&json!([{"type": "error", "message": format!("Indexer is down: {LINKS}")}]))
        }
        "/api/v3/queue/status" => Reply::json(&json!({"errors": false, "warnings": false})),
        "/api/v3/rootfolder" => Reply::json(&json!([])),
        "/api/v3/log" => table_page(&log, request),
        _ => quiet(request),
    });
    let home = Home::with_config(&format!(
        "{}[logs.sources.app]\ncommand = [\"loud\"]\n[checks.tracker]\ncommand = [\"loud\", \"fail\"]\n",
        arr_config("radarr", &radarr.url)
    ));
    home.add_program(
        "loud",
        &format!("echo '2026-12-27T23:00:00Z ERROR {LINKS}'; [ -z \"$1\" ]"),
    );
    let shown = "(link) or https://t.example/...";
    let result = run(&home, &["errors"]);
    let messages = found(&result);
    for (kind, start) in [
        ("health", "Indexer is down: "),
        ("log", "RssSync: Failed: "),
        ("log", ""),
        ("check", "exit code 1: 2026-12-27T23:00:00Z ERROR "),
    ] {
        let expected = format!("{start}{shown}");
        assert!(
            messages
                .iter()
                .any(|item| item.0 == kind && item.3.contains(&expected)),
            "{kind}: {messages:?}"
        );
    }
    // What follows a long link is not lost.
    assert!(
        result
            .out
            .contains("http://t.example/... because it is down"),
        "{}",
        result.out
    );
    let status = run(&home, &["status"]);
    assert_eq!(
        status.service("radarr")["warnings"],
        json!([format!("error: Indexer is down: {shown}")])
    );
    for run in [&result, &status] {
        assert!(!run.out.contains("PASSKEY"), "{}", run.out);
    }
}

#[test]
fn a_time_at_the_end_of_all_times_is_read_by_every_command() {
    let radarr = recorded_arr("radarr", "latest");
    let plex = support::plex::recorded("latest");
    let tdarr = FakeTdarr::new("latest");
    let home = Home::with_config(&format!(
        "{}{}{}",
        arr_config("radarr", &radarr.url),
        support::plex::config(&plex.url),
        tdarr_config(&tdarr)
    ));
    // The first and the last time that can be written.
    for since in ["-009999-01-02T01:59:59Z", "9999-12-30T22:00:00Z"] {
        for command in [
            &["errors"][..],
            &["history"],
            &["encode", "errors"],
            &["plex", "history"],
            &["plex", "access"],
        ] {
            let since = format!("--since={since}");
            let result = run(&home, &[command, &[since.as_str()][..]].concat());
            assert!(matches!(result.code, 0 | 20), "{command:?} {}", result.err);
        }
    }
}

/// The secrets of a log line are hidden first, and then it is cut. So a line without a space keeps its start, and a
/// secret at the cut is gone and not only half of it.
#[test]
fn a_long_log_line_without_a_space_is_shown_without_any_part_of_a_secret() {
    const MOST: usize = 300;
    // One letter for each line, because lines with the same start are one group.
    let lines: Vec<(char, String)> = ('g'..='z')
        .zip((MOST - 38..).step_by(2))
        .map(|(letter, before)| {
            let start = letter.to_string().repeat(before);
            (letter, format!("{start}{RADARR_KEY}{}", "/x".repeat(200)))
        })
        .collect();
    let records: Vec<Value> = lines
        .iter()
        .map(|(_, line)| {
            json!({"time": "2026-12-27T23:00:00Z", "level": "error", "logger": "Import", "message": line, "id": 1})
        })
        .collect();
    let radarr = FakeApp::start(move |request| match request.path() {
        "/api/v3/log" => table_page(&records, request),
        _ => quiet(request),
    });
    let config = arr_config("radarr", &radarr.url) + "[logs.sources.nas]\nfile = \"nas.log\"\n";
    let home = Home::with_config(&config);
    let log: Vec<String> = lines
        .iter()
        .map(|(_, line)| format!("2026-12-27T23:00:00Z ERROR: {line}"))
        .collect();
    std::fs::write(home.config_dir().join("nas.log"), log.join("\n")).unwrap();

    let result = run(&home, &["errors", "--limit", "100"]);
    let shown = found(&result);
    for part in RADARR_KEY.as_bytes().windows(4) {
        let part = std::str::from_utf8(part).unwrap();
        assert!(
            !shown.iter().any(|item| item.3.contains(part)),
            "{part}: {}",
            result.out
        );
    }
    assert_eq!(shown.len(), 2 * lines.len(), "{}", result.out);
    for (letter, _) in &lines {
        for (service, start) in [("radarr", "Import: "), ("nas", "")] {
            let start = format!("{start}{}", letter.to_string().repeat(200));
            let is_it = |item: &&(String, String, u64, String)| {
                item.1 == service && item.3.starts_with(&start)
            };
            let message = &shown.iter().find(is_it).expect(&start).3;
            assert_eq!(message.chars().count(), MOST, "{message}");
        }
    }
}

fn spaced_config(name: &str, url: &str) -> String {
    arr_config(name, url).replace(RADARR_KEY, SPACED_SECRET)
}

#[test]
fn a_secret_with_spaces_is_not_shown_in_part_by_any_section() {
    let texts = around_the_cut(300);
    let count = texts.len();
    let link = format!("http://example.com/{SPACED_SECRET}/x");
    let health: Vec<Value> = texts
        .iter()
        .map(|text| json!({"type": "error", "message": text}))
        .collect();
    let queue: Vec<Value> = texts
        .iter()
        .enumerate()
        .map(|(id, text)| {
            json!({"id": id + 1, "movieId": id + 1, "title": link, "downloadId": format!("{id}"),
                "trackedDownloadStatus": "warning", "errorMessage": text})
        })
        .collect();
    let events: Vec<Value> = texts
        .iter()
        .enumerate()
        .map(|(id, text)| {
            json!({"id": id + 1, "movieId": 1, "sourceTitle": format!("{id} {link}"), "downloadId": format!("{id}"),
                "date": "2026-12-27T23:00:00Z", "eventType": "downloadFailed", "data": {"message": text}})
        })
        .collect();
    let torrents: Vec<Value> = texts
        .iter()
        .enumerate()
        .map(|(id, text)| json!([format!("{id:040}"), link, text]))
        .collect();
    let radarr = FakeApp::start(move |request| match request.path() {
        "/api/v3/health" => Reply::json(&json!(health)),
        "/api/v3/queue" => Reply::json(&json!({"totalRecords": count, "records": queue})),
        "/api/v3/history/since" => Reply::json(&json!(events)),
        _ => quiet(request),
    });
    let fake = transmission(json!(torrents));
    let home = Home::with_config(&format!(
        "{}[services.transmission]\nurl = \"{}/transmission/rpc\"\nheaders = {{ X-Proxy = \"{SPACED_SECRET}\" }}\n",
        spaced_config("radarr", &radarr.url),
        fake.url
    ));
    let result = run(&home, &["errors", "--limit", "1000"]);
    for kind in ["health", "queue", "torrent", "download"] {
        let shown: Vec<_> = found(&result)
            .into_iter()
            .filter(|item| item.0 == kind)
            .collect();
        // Two texts can be the same after the cut.
        let sum: u64 = shown.iter().map(|item| item.2).sum();
        assert_eq!(sum, count as u64, "{kind}: {}", result.out);
        for item in shown {
            assert_no_part(&item.3);
        }
    }
    for argv in [&["queue"][..], &["history", "--since", "2d"], &["torrents"]] {
        let result = run(&home, &[argv, &["--limit", "1000"]].concat());
        assert_eq!(result.json["total"], count, "{}", result.err);
        assert_no_part(&result.out);
    }
}

#[test]
fn a_refusal_shows_no_part_of_a_secret_with_spaces() {
    for text in around_the_cut(300) {
        let radarr = FakeApp::start(move |_| Reply::text(500, &text));
        let home = Home::with_config(&spaced_config("radarr", &radarr.url));
        let result = run(&home, &["history"]);
        assert_eq!(result.kind(), "bad_response");
        assert!(result.err.contains("z z z"), "{}", result.err);
        assert_no_part(&result.err);
    }
}

#[test]
fn the_sections_are_read_side_by_side() {
    // Nobody gets an answer before each of the four sections has asked.
    let all = Barrier::new(4);
    let first = Mutex::new(Vec::<String>::new());
    let waited = AtomicUsize::new(0);
    let radarr = FakeApp::start(move |request| {
        let is_first = {
            let mut seen = first.lock().unwrap();
            let is_first = !seen.iter().any(|path| path == request.path());
            seen.push(request.path().to_owned());
            is_first
        };
        if is_first {
            all.wait();
            waited.fetch_add(1, Ordering::SeqCst);
        }
        quiet(request)
    });
    let config = arr_config("radarr", &radarr.url).replace("timeout_seconds = 1\n", "");
    let result = run(&Home::with_config(&config), &["errors"]);
    assert_eq!(result.code, 0, "{}", result.out);
}

#[test]
fn a_wrong_login_reaches_the_old_transmission_once() {
    let app = apps::transmission(false, 9);
    let home = Home::with_config(&format!(
        "[services.transmission]\nurl = \"{}/transmission/rpc\"\nusername = \"admin\"\npassword = \"not-{TRANSMISSION_PASSWORD}\"\n",
        app.url
    ));
    let result = run(&home, &["errors"]);
    assert_eq!(
        section(&result, "torrent", "transmission")["problem"]["kind"],
        "auth"
    );
    assert_eq!(app.seen().len(), 1);
}

/// One indexer that fails is in three logs, with two lines for each failure in Radarr and Sonarr.
#[test]
fn one_failing_indexer_is_one_item_with_every_count_and_service() {
    let link = |id: &str| {
        format!("http://jackett:9117/api/v2.0/indexers/{id}/results/torznab/api?t=search")
    };
    let record = |logger: &str, message: String| json!({"time": "2026-12-27T23:30:00Z", "level": "warn", "logger": logger, "message": message, "id": 1});
    let records = vec![
        record(
            "HttpClient",
            format!(
                "HTTP Error - Res: HTTP/1.1 [GET] {}: 400.BadRequest",
                link("one")
            ),
        ),
        record(
            "Torznab",
            format!(
                "My One HTTP request failed: [400:BadRequest] [GET] at [{}]",
                link("one")
            ),
        ),
        record(
            "Torznab",
            format!(
                "My Two HTTP request failed: [400:BadRequest] [GET] at [{}]",
                link("two")
            ),
        ),
        record("Import", format!("Can't import {}", link("one"))),
    ];
    let start = || {
        let records = records.clone();
        FakeApp::start(move |request| match request.path() {
            "/api/v3/log" => table_page(&records, request),
            _ => quiet(request),
        })
    };
    let (radarr, sonarr) = (start(), start());
    let home = Home::with_config(&format!(
        "{}{}[services.jackett]\nurl = \"http://127.0.0.1:1\"\napi_key = \"{JACKETT_KEY}\"\ntimezone = \"UTC\"\nlogs = {{ file = \"jackett.log\" }}\n",
        arr_config("radarr", &radarr.url),
        arr_config("sonarr", &sonarr.url)
    ));
    let log = "2026-12-27 23:00:00.1 Error Jackett.Common.IndexerException: Exception (one): The tracker is down\n\
               2026-12-27 23:10:00.1 Warn [one] Invalid Release: 'https://example.org/a'. No size provided.\n\
               2026-12-27 23:20:00.1 Warn [one] Invalid Release: 'https://example.org/a'. No categories provided.\n";
    std::fs::write(home.config_dir().join("jackett.log"), log).unwrap();

    let result = run(&home, &["errors"]);
    let items = result.json["items"].as_array().unwrap();
    let of = |indexer: Value| -> Vec<&Value> {
        items
            .iter()
            .filter(|item| item["indexer"] == indexer)
            .collect()
    };
    assert_eq!(
        of(json!("one")),
        [&json!({
            "kind": "log",
            "service": "jackett",
            "message": "Error Jackett.Common.IndexerException: Exception (one): The tracker is down",
            "count": 6,
            "last_at": "2026-12-27T23:30:00Z",
            "indexer": "one",
            "services": ["jackett", "radarr", "sonarr"],
            "messages": 6
        })]
    );
    assert_eq!(of(json!("two"))[0]["services"], json!(["radarr", "sonarr"]));
    // A link in the words of another part of the app proves nothing.
    assert_eq!(of(Value::Null).len(), 2);
    assert_eq!(result.json["kinds"], json!({"log": 4}));
    assert_eq!(items[0]["indexer"], "one", "the most frequent first");
    let text = run(&home, &["errors", "-o", "text"]).out;
    assert!(text.contains("jackett,radarr,sonarr  6x"), "{text}");
}

#[test]
fn the_default_is_short_and_says_what_it_leaves_out() {
    let home = Home::with_config(
        "[logs.sources.nas]\nfile = \"nas.log\"\n[checks.disk]\ncommand = [\"disk\"]\n",
    );
    home.add_program("disk", "exit 1");
    let mut log = String::new();
    for (index, letter) in ('g'..='z').chain('G'..='Z').enumerate() {
        for _ in 0..=index {
            writeln!(log, "2026-12-27T23:00:00Z ERROR: {letter} failed").unwrap();
        }
    }
    std::fs::write(home.config_dir().join("nas.log"), log).unwrap();
    let result = run(&home, &["errors"]);
    let items = found(&result);
    assert_eq!(items.len(), 20);
    assert_eq!(
        (items[0].0.as_str(), items[1].2, items[19].2),
        ("check", 40, 22)
    );
    assert_eq!(
        (
            &result.json["total"],
            &result.json["truncated"],
            &result.json["kinds"]
        ),
        (&json!(41), &json!(true), &json!({"check": 1, "log": 40}))
    );
    let text = run(&home, &["errors", "-o", "text"]).out;
    assert!(
        text.contains("20 of 41. Add --limit for more\nIn all: 1 check, 40 log"),
        "{text}"
    );
    assert_eq!(found(&run(&home, &["errors", "--limit", "41"])).len(), 41);
}

#[test]
fn the_limit_keeps_what_is_wrong_now() {
    let radarr = recorded_arr("radarr", "latest");
    let home = Home::with_config(&arr_config("radarr", &radarr.url));
    let all = run(&home, &["errors"]).json["total"].as_u64().unwrap();
    let some = run(&home, &["errors", "--limit", "1"]);
    assert_eq!(kinds(&some), ["health"]);
    assert_eq!(
        (&some.json["total"], &some.json["truncated"]),
        (&json!(all), &json!(true))
    );
    assert_eq!(run(&home, &["errors", "--since", "soon"]).kind(), "usage");
}
