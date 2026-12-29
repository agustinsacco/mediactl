//! The commands of the group `plex`, against the recorded answers of an old and a new version.

mod support;

use std::fmt::Write as _;

use serde_json::{Value, json};
use support::apps::PLEX_TOKEN;
use support::plex::{
    LateBundles, OWN_REQUEST, VERSIONS, config, fixture, patient_config, recorded, recorded_reply,
    with_late_lines, with_log, with_mark,
};
use support::{Clock, FakeApp, Home, Input, Reply};

/// A moment after the answers were recorded.
const RECORDED: &str = "2026-12-27T23:10:00Z";
const TITLE: &str = "Lab Test Film (2020)";

/// Every command of the group that changes nothing.
const READS: [&[&str]; 4] = [
    &["plex", "sessions"],
    &["plex", "history"],
    &["plex", "users", "--local"],
    &["plex", "access"],
];

fn run_at(home: &Home, time: &str, argv: &[&str]) -> support::Run {
    let clock = Clock::at(time);
    home.run_with(
        argv,
        Input {
            clock: Some(&clock),
            ..Input::default()
        },
    )
}

/// A Plex that answers this path in its own way, and everything else as recorded.
fn with(path: &'static str, answer: Value) -> FakeApp {
    FakeApp::start(move |request| {
        if request.path() == path {
            Reply::json(&answer)
        } else {
            recorded_reply("latest", request)
        }
    })
}

#[test]
fn sessions_show_the_recorded_stream() {
    for (version, bandwidth) in [
        ("oldest", (87_375, "87.3kB/s")),
        ("latest", (51_750, "51.7kB/s")),
    ] {
        let app = recorded(version);
        let home = Home::with_config(&config(&app.url));
        let run = home.run(&["plex", "sessions"]);
        assert_eq!(run.code, 0, "{}", run.err);
        assert_eq!(
            run.json,
            json!({
                "items": [{
                    "user": null, "title": TITLE, "type": "movie", "state": "playing",
                    "progress": 0.017, "device": "Lab Device", "product": "Lab Player",
                    "platform": "Chrome", "address": "172.30.99.1", "route": "lan",
                    "bandwidth_bytes_per_second": bandwidth.0,
                    "video_decision": "transcode", "audio_decision": "transcode"
                }],
                "total": 1, "truncated": false
            })
        );
        assert_eq!(app.lines(), ["GET /status/sessions"]);
        let text = home.run(&["plex", "sessions", "-o", "text"]).out;
        assert_eq!(
            text,
            format!(
                "?  Lab Test Film (2020)  2%  state=playing  device=Lab Device  route=lan  bandwidth={}  video=transcode  audio=transcode\n",
                bandwidth.1
            )
        );
    }
}

#[test]
fn sessions_know_routes_and_decisions() {
    let stream = |local: Value, relayed: bool, more: Value| {
        let mut stream = json!({
            "type": "episode", "title": "Pilot", "grandparentTitle": "Show", "parentIndex": 1, "index": 2,
            "User": {"title": "Ann"}, "Session": {"bandwidth": 8000},
            "Player": {"local": local, "relayed": relayed}
        });
        stream
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        stream
    };
    let app = with(
        "/status/sessions",
        json!({"MediaContainer": {"Metadata": [
            stream(json!(true), false, json!({})),
            stream(json!(false), false, json!({"TranscodeSession": {"videoDecision": "copy", "audioDecision": "transcode"}})),
            stream(json!(false), true, json!({"TranscodeSession": {"videoDecision": "later", "audioDecision": "directplay"}})),
            stream(json!(null), false, json!({"type": "track", "grandparentTitle": "Band"})),
            {"type": "clip"}
        ]}}),
    );
    let items = Home::with_config(&config(&app.url))
        .run(&["plex", "sessions"])
        .json["items"]
        .clone();
    let column = |key: &str| -> Vec<Value> {
        let items = items.as_array().unwrap();
        items.iter().map(|item| item[key].clone()).collect()
    };
    assert_eq!(
        json!(column("route")),
        json!(["lan", "wan", "relay", null, null])
    );
    assert_eq!(
        json!(column("video_decision")),
        json!(["direct_play", "copy", null, null, "direct_play"])
    );
    assert_eq!(
        json!(column("audio_decision")),
        json!([
            "direct_play",
            "transcode",
            "direct_play",
            "direct_play",
            "direct_play"
        ])
    );
    assert_eq!(items[0]["title"], "Show S01E02 Pilot");
    assert_eq!(items[0]["user"], "Ann");
    assert_eq!(items[0]["bandwidth_bytes_per_second"], 1_000_000);
}

#[test]
fn the_service_is_chosen_by_name_type_or_default() {
    let app = recorded("latest");
    let two = |default: &str| {
        Home::with_config(&format!(
            "{}[services.plex-attic]\nurl = \"{}\"\ntoken = \"{PLEX_TOKEN}\"\n{default}\n[services.radarr]\nurl = \"{}\"\n",
            config("http://127.0.0.1:1"),
            app.url,
            app.url
        ))
    };
    let with_default = two("default = true").run(&["plex", "sessions"]);
    assert_eq!(
        (with_default.code, &with_default.json["total"]),
        (0, &json!(1))
    );
    let home = two("");
    let wrong_type = home.run(&["plex", "sessions", "--service", "radarr"]);
    assert_eq!(wrong_type.kind(), "usage");
    let ambiguous = home.run(&["plex", "sessions"]);
    assert_eq!(ambiguous.kind(), "usage");
    assert!(
        ambiguous.hint().contains("plex, plex-attic"),
        "{}",
        ambiguous.hint()
    );
    let named = home.run(&["plex", "sessions", "--service", "plex-attic"]);
    assert_eq!(named.code, 0);
}

#[test]
fn every_read_fails_with_the_right_kind() {
    let broken: [(&str, FakeApp); 4] = [
        ("auth", FakeApp::start(|_| support::plex::unauthorized())),
        ("bad_response", FakeApp::start(|_| Reply::html())),
        ("timeout", FakeApp::start(|_| Reply::slow())),
        (
            "bad_response",
            FakeApp::start(|_| Reply::json(&json!({"other": 1}))),
        ),
    ];
    for argv in READS {
        for (kind, app) in &broken {
            let run = Home::with_config(&config(&app.url)).run(argv);
            assert_eq!(
                (run.kind().as_str(), run.out.as_str()),
                (*kind, ""),
                "{argv:?}"
            );
        }
        let down = Home::with_config(&config("http://127.0.0.1:1")).run(argv);
        assert_eq!(down.kind(), "unreachable", "{argv:?}");
        let none = Home::with_config("").run(argv);
        assert_eq!(none.kind(), "not_configured", "{argv:?}");
    }
}

#[test]
fn a_server_without_streams_and_plays_is_not_an_error() {
    let app = FakeApp::start(|request| {
        let name = match request.path() {
            "/status/sessions" => "sessions-empty.json",
            "/status/sessions/history/all" => "history-empty.json",
            "/library/sections" => "activities.json",
            _ => return recorded_reply("latest", request),
        };
        Reply::json(&fixture("plex", "latest", name))
    });
    let home = Home::with_config(&config(&app.url));
    for (argv, text) in [
        (&["plex", "sessions"][..], "Nothing is playing\n"),
        (&["plex", "history"], "No plays\n"),
        (&["plex", "scan"], "Plex has no libraries\n"),
    ] {
        let run = home.run(argv);
        assert_eq!((run.code, &run.json["items"]), (0, &json!([])), "{argv:?}");
        let argv = [argv, &["-o", "text"]].concat();
        assert_eq!(home.run(&argv).out, text);
    }
    let users = home.run(&["plex", "users", "--local"]);
    assert_eq!(users.json["accounts"][0]["plays"], 0);
    assert_eq!(users.json["accounts"][0]["last_play_at"], Value::Null);
}

#[test]
fn history_shows_the_recorded_plays() {
    // The recording of the oldest version has the one play twice.
    for version in ["oldest", "latest"] {
        let app = recorded(version);
        let home = Home::with_config(&config(&app.url));
        let run = run_at(&home, RECORDED, &["plex", "history", "--since", "1h"]);
        assert_eq!(
            (run.code, &run.json["total"]),
            (0, &json!(1)),
            "{}",
            run.err
        );
        let item = &run.json["items"][0];
        assert_eq!(item["user"], "Administrator");
        assert_eq!(
            (&item["title"], &item["rating_key"]),
            (&json!("Lab Test Film"), &json!("1"))
        );
        assert!(
            item["viewed_at"]
                .as_str()
                .unwrap()
                .starts_with("2026-12-27T23:07:")
        );
        // The server may ignore the filter, so mediactl applies it too.
        let later = run_at(
            &home,
            "2026-12-28T23:10:00Z",
            &["plex", "history", "--since", "1h"],
        );
        assert_eq!(later.json["total"], 0);
    }
}

/// A server that has this many plays, one for each second before noon of 15 June.
fn long_history(count: usize) -> FakeApp {
    let noon = 1_781_524_800_i64;
    FakeApp::start(move |request| match request.path() {
        "/accounts" => Reply::json(&json!({"MediaContainer": {"Account": [
            {"id": 1, "name": "Ann"}, {"id": 2, "name": ""}, {"id": 3, "name": "Joanna"}
        ]}})),
        "/status/sessions/history/all" => {
            let number = |name| request.query(name).unwrap().parse::<usize>().unwrap();
            let start = number("X-Plex-Container-Start");
            let end = (start + number("X-Plex-Container-Size")).min(count);
            let plays: Vec<Value> = (start..end)
                .map(|at| {
                    json!({"title": format!("Film {at}"), "type": "movie", "accountID": at % 4,
                        "viewedAt": noon - i64::try_from(at).unwrap()})
                })
                .collect();
            Reply::json(&json!({"MediaContainer": {"size": plays.len(), "Metadata": plays}}))
        }
        _ => recorded_reply("latest", request),
    })
}

#[test]
fn a_history_that_gives_the_same_page_again_is_not_read_for_ever() {
    let all = long_history(1000);
    let app = FakeApp::start(move |request| match request.path() {
        "/status/sessions/history/all" => {
            // This server does not know where a page starts.
            let plays: Vec<Value> = (0..1000)
                .map(|at| json!({"title": format!("Film {at}"), "type": "movie", "viewedAt": 1_781_524_800 - at}))
                .collect();
            Reply::json(&json!({"MediaContainer": {"Metadata": plays}}))
        }
        _ => recorded_reply("latest", request),
    });
    let argv = ["plex", "history", "--limit", "1"];
    let run = Home::with_config(&config(&app.url)).run(&argv);
    assert_eq!(
        (run.kind().as_str(), run.out.as_str()),
        ("bad_response", "")
    );
    assert!(run.err.contains("does not end"), "{}", run.err);
    let pages = |app: &FakeApp| {
        let lines = app.lines();
        lines
            .iter()
            .filter(|line| line.contains("/history/all"))
            .count()
    };
    assert_eq!(pages(&app), 2);
    // Exactly one full page is no such server: the next one is empty.
    let run = Home::with_config(&config(&all.url)).run(&argv);
    assert_eq!((run.code, &run.json["total"]), (0, &json!(1000)));
    assert_eq!(pages(&all), 2);
}

#[test]
fn a_long_history_is_read_page_by_page() {
    let app = long_history(2500);
    let home = Home::with_config(&config(&app.url));
    let run = home.run(&["plex", "history", "--since", "2d", "--limit", "2"]);
    assert_eq!(
        (&run.json["total"], &run.json["truncated"]),
        (&json!(2500), &json!(true))
    );
    assert_eq!(run.json["items"][1]["title"], "Film 1");
    let lines = app.lines();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(
        lines[3],
        "GET /status/sessions/history/all?sort=viewedAt%3Adesc&X-Plex-Container-Start=2000&X-Plex-Container-Size=1000&viewedAt%3E=1781352000"
    );
    let text = home
        .run(&["plex", "history", "--limit", "2", "-o", "text"])
        .out;
    assert!(
        text.ends_with("! The newest 2 of 2500 plays. Add --limit for more\n"),
        "{text}"
    );

    let users = home.run(&["plex", "users", "--local"]).json;
    assert_eq!(users["accounts"][0]["plays"], 625);
    assert_eq!(users["accounts"][0]["last_play_at"], "2026-06-15T11:59:59Z");
}

#[test]
fn history_of_one_user() {
    let app = long_history(8);
    let home = Home::with_config(&config(&app.url));
    let users = |name: &str| -> Vec<Value> {
        let run = home.run(&["plex", "history", "--user", name]);
        let items = run.json["items"].as_array().unwrap().clone();
        items.iter().map(|item| item["user"].clone()).collect()
    };
    assert_eq!(users("ANN"), ["Ann", "Joanna", "Ann", "Joanna"]);
    assert_eq!(users("joanna"), ["Joanna", "Joanna"]);
    assert_eq!(users("nobody").len(), 0);
    // An account without a name and one that is gone have no user.
    let all = home.run(&["plex", "history"]).json;
    assert_eq!(all["items"][0]["user"], Value::Null);
    assert_eq!(all["items"][0]["account_id"], 0);
    assert_eq!(all["items"][2]["user"], Value::Null);
}

const SHARES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MediaContainer friendlyName="myPlex" machineIdentifier="aaaa">
  <SharedServer id="1" username="Ann" email="ann@example.com" userID="1" accessToken="guest-token-012345" acceptedAt="1700000000" invitedAt="1690000000"/>
  <SharedServer id="2" username="" email="bob@example.com" userID="0" acceptedAt="0" invitedAt="1690000000"/>
</MediaContainer>"#;

fn plex_tv(answer: Reply) -> FakeApp {
    FakeApp::start_tls("server", move |_| answer.clone())
}

fn users_with(home: &Home, plex_tv: &FakeApp, argv: &[&str]) -> support::Run {
    let argv = [&["plex", "users"], argv].concat();
    home.run_with(
        &argv,
        Input {
            plex_tv: Some(plex_tv.url.clone()),
            ..Input::default()
        },
    )
}

/// Everything that must not reach plex.tv is in this config.
fn config_with_headers(url: &str, more: &str) -> String {
    let ca = format!("{}/tests/support/tls/ca.pem", env!("CARGO_MANIFEST_DIR"));
    format!(
        "ca_file = \"{ca}\"\n{}headers = {{ X-Proxy-Key = \"proxy-secret-0123\" }}\n{more}\n",
        config(url)
    )
}

#[test]
fn users_ask_plex_tv_with_nothing_but_the_token() {
    let app = recorded("latest");
    let tv = plex_tv(Reply::text(200, SHARES));
    let home = Home::with_config(&config_with_headers(&app.url, ""));
    let run = users_with(&home, &tv, &[]);
    assert_eq!(run.code, 0, "{}", run.err);
    assert_eq!(
        run.json,
        json!({
            "shares": [
                {"user": "Ann", "user_id": 1, "status": "accepted", "invited_at": "2023-07-22T04:26:40Z",
                 "accepted_at": "2023-11-14T22:13:20Z", "plays": 1, "last_play_at": "2026-12-27T23:07:31Z"},
                {"user": "bob@example.com", "user_id": null, "status": "pending", "invited_at": "2023-07-22T04:26:40Z",
                 "accepted_at": null, "plays": 0, "last_play_at": null}
            ],
            "accounts": [{"id": 1, "name": "Administrator", "plays": 1, "last_play_at": "2026-12-27T23:07:31Z"}],
            "problem": null
        })
    );
    assert!(!run.out.contains("guest-token"));

    let seen = tv.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].line(),
        format!("GET /api/servers/{}/shared_servers", "a".repeat(40))
    );
    let names: Vec<&str> = seen[0]
        .headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    for name in &names {
        let known = [
            "host",
            "user-agent",
            "accept",
            "accept-encoding",
            "x-plex-token",
        ];
        assert!(known.contains(name), "{name} was sent to plex.tv");
    }
    assert_eq!(seen[0].header("x-plex-token"), Some(PLEX_TOKEN));
    // The service itself does get its headers.
    assert!(
        app.seen()
            .iter()
            .all(|request| request.header("x-proxy-key").is_some())
    );
}

#[test]
fn users_without_plex_tv() {
    let app = recorded("latest");
    let tv = plex_tv(Reply::text(200, SHARES));
    for (more, argv) in [("", &["--local"][..]), ("plex_tv = false", &[])] {
        let home = Home::with_config(&config_with_headers(&app.url, more));
        let run = users_with(&home, &tv, argv);
        assert_eq!((run.code, &run.json["shares"]), (0, &Value::Null));
        assert_eq!(run.json["problem"], Value::Null);
        assert_eq!(run.json["accounts"][0]["name"], "Administrator");
    }
    assert_eq!(tv.connections(), 0);
}

#[test]
fn users_keep_the_accounts_when_plex_tv_fails() {
    let app = recorded("latest");
    let elsewhere = FakeApp::start(|_| Reply::text(200, SHARES));
    for (answer, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::html(), "bad_response"),
        (Reply::json(&json!({})), "bad_response"),
        (Reply::redirect(&elsewhere.url), "bad_response"),
        (Reply::slow(), "timeout"),
    ] {
        let tv = plex_tv(answer);
        let home = Home::with_config(&config_with_headers(&app.url, ""));
        let run = users_with(&home, &tv, &[]);
        assert_eq!((run.code, &run.json["shares"]), (0, &Value::Null), "{kind}");
        assert_eq!(run.json["problem"]["kind"], kind);
        assert_eq!(run.json["accounts"][0]["name"], "Administrator");
        let text = users_with(&home, &tv, &["-o", "text"]).out;
        assert!(
            text.contains("  ! ") && text.contains("Administrator"),
            "{text}"
        );
    }
    assert_eq!(elsewhere.connections(), 0, "a redirect is never followed");
}

#[test]
fn access_reads_the_recorded_log() {
    for version in VERSIONS {
        let app = recorded(version);
        let home = Home::with_config(&config(&app.url));
        let run = run_at(&home, RECORDED, &["plex", "access"]);
        assert_eq!(run.code, 0, "{}", run.err);
        // The log has hundreds of requests from Plex to itself. Only the lab client counts.
        assert_eq!(run.json["total"], 1, "{}", run.out);
        let item = &run.json["items"][0];
        assert_eq!(item["user"], Value::Null);
        assert_eq!(item["addresses"][0]["address"], "172.30.99.1");
        assert_eq!(item["address_count"], 1);
        assert_eq!(item["routes"]["lan"], item["requests"]);
        assert_eq!(run.json["time_zone_source"], "derived");
        assert_eq!(run.json["reaches_since"], false);
        assert_eq!(
            (&run.json["denied"], &run.json["denied_total"]),
            (&json!([]), &json!(0))
        );
        assert!(
            item["last_at"]
                .as_str()
                .unwrap()
                .starts_with("2026-12-27T23:07:"),
            "{item}"
        );
    }
}

const BUSY_LOG: &str = "\
Jun 15, 2026 12:00:00.000 [1] DEBUG - Request: [198.51.100.7:1 (WAN)] GET /old (2 live) #1 TLS Signed-in Token (Too Old)
Jun 15, 2026 13:30:00.000 [1] DEBUG - X-Forwarded-For: 203.0.113.5, 192.0.2.1
Jun 15, 2026 13:30:00.001 [1] DEBUG - Request: [192.0.2.1:9 (WAN)] GET /:/timeline?ratingKey=1&state=playing&time=0 (2 live) #a TLS Signed-in Token (Ann)
Jun 15, 2026 13:30:50.000 [2] DEBUG - Request: [[2001:db8::7]:9 (WAN)] GET /:/timeline?ratingKey=1&state=playing&time=50000 (2 live) #b TLS Signed-in Token (Ann)
Jun 15, 2026 13:31:30.000 [2] DEBUG - Request: [[2001:db8::7]:9 (WAN)] GET /:/timeline?ratingKey=1&state=stopped&time=90000 (2 live) #c TLS Signed-in Token (Ann)
Jun 15, 2026 13:32:00.000 [2] DEBUG - Request: [192.0.2.30:9 (Subnet)] GET /:/timeline?ratingKey=404&state=playing&time=0 (2 live) #d Token (Bob)
Jun 15, 2026 13:32:30.000 [2] DEBUG - Request: [192.0.2.30:9 (Subnet)] GET /:/timeline?ratingKey=404&state=playing&time=30000 (2 live) #e Token (Bob)
Jun 15, 2026 13:33:00.000 [3] DEBUG - Completed: [198.51.100.9:9] 401 GET /library (2 live) #f 0ms 100 bytes
Jun 15, 2026 13:33:01.000 [3] INFO - [PlexRelay] Allocated port 21456 for remote forward
Jun 15, 2026 13:59:59.000 [4] DEBUG - Request: [127.0.0.1:9 (Loopback)] GET /diagnostics/logs?mediactl=THIS-ONE (2 live) #10 Token (Ann)
";

#[test]
fn access_shows_who_played_what_from_where() {
    let app = with_log(BUSY_LOG, "Mon, 15 Jun 2026 12:00:00 GMT");
    let home = Home::with_config(&config(&app.url));
    let run = home.run(&["plex", "access", "--since", "1h"]);
    assert_eq!(run.code, 0, "{}", run.err);
    assert_eq!(
        run.json,
        json!({
            "items": [
                {
                    "user": "Ann", "requests": 3,
                    "first_at": "2026-06-15T11:30:00.001Z", "last_at": "2026-06-15T11:31:30Z",
                    "routes": {"lan": 0, "wan": 3, "loopback": 0, "other": 0},
                    "addresses": [
                        {"address": "2001:db8::7", "requests": 2},
                        {"address": "192.0.2.1", "requests": 1}
                    ],
                    "address_count": 2,
                    "forwarded_addresses": [{"address": "203.0.113.5", "requests": 1}],
                    "forwarded_address_count": 1,
                    "played": [{"title": TITLE, "rating_key": "1", "minutes": 1.5}],
                    "played_count": 1
                },
                {
                    "user": "Bob", "requests": 2,
                    "first_at": "2026-06-15T11:32:00Z", "last_at": "2026-06-15T11:32:30Z",
                    "routes": {"lan": 2, "wan": 0, "loopback": 0, "other": 0},
                    "addresses": [{"address": "192.0.2.30", "requests": 2}],
                    "address_count": 1,
                    "forwarded_addresses": [], "forwarded_address_count": 0,
                    "played": [{"title": null, "rating_key": "404", "minutes": 0.5}],
                    "played_count": 1
                }
            ],
            "total": 2, "truncated": false,
            "relay_connections": 1,
            "denied": [{"address": "198.51.100.9", "status": 401, "requests": 1}],
            "denied_total": 1,
            "time_zone_source": "derived", "since_applied": true, "reaches_since": true,
            "oldest_at": "2026-06-15T10:00:00Z",
            "problem": null
        })
    );
    let text = home
        .run(&[
            "plex", "access", "--since", "1h", "--user", "ann", "-o", "text",
        ])
        .out;
    assert_eq!(
        text,
        "Ann  requests=3  first=2026-06-15T11:30:00.001Z  last=2026-06-15T11:31:30Z
    routes: wan=3
    addresses: 2001:db8::7 (2), 192.0.2.1 (1)
    forwarded for: 203.0.113.5 (1)
    played Lab Test Film (2020)  1.5 min
relay_connections=1
denied=1: 198.51.100.9 401 (1)
! The time zone is derived. Times from before a change of daylight saving time are one hour off. Set timezone on the service or the log source
"
    );
}

#[test]
fn reading_the_log_is_no_use_of_the_server() {
    // Somebody who uses only this command, behind a proxy, and the request of an earlier run.
    let earlier = OWN_REQUEST.replace("THIS-ONE", "0123456789abcdef");
    let log = format!(
        "Jun 15, 2026 11:00:00.000 [1] DEBUG - Request: [192.0.2.1:9 (WAN)] GET {earlier} (2 live) #a Token (Ann)
Jun 15, 2026 12:00:00.000 [2] DEBUG - X-Forwarded-For: 203.0.113.5
Jun 15, 2026 12:00:00.000 [2] DEBUG - Request: [192.0.2.1:9 (WAN)] GET {OWN_REQUEST} (2 live) #b Token (Bob)
Jun 15, 2026 12:00:00.001 [2] DEBUG - [Req#b] Auth: authenticated user 7 as Bob
Jun 15, 2026 12:00:00.001 [3] DEBUG - [Req#b] X-Forwarded-For: 203.0.113.5
Jun 15, 2026 12:00:00.001 [3] DEBUG - [Req#b] Auth: authenticated user 7 as Bob
Jun 15, 2026 12:00:00.002 [2] DEBUG - [Req#b] Diagnostics: Building logfile zip
"
    );
    let app = with_log(&log, "Mon, 15 Jun 2026 12:00:00 GMT");
    let run = Home::with_config(&config(&app.url)).run(&["plex", "access"]);
    assert_eq!(run.json["time_zone_source"], "derived", "{}", run.err);
    assert_eq!(run.json["total"], 1, "{}", run.out);
    assert_eq!(run.json["items"][0]["user"], "Ann");
    // The same number belonged to another request before.
    let log = format!(
        "Jun 15, 2026 11:30:00.000 [1] ERROR - [Req#b] real\n{log}Jun 15, 2026 12:00:00.002 [3] ERROR - [Req#b1] real too\n"
    );
    let app = with_log(&log, "Mon, 15 Jun 2026 12:00:00 GMT");
    let run = Home::with_config(&config(&app.url)).run(&["logs", "plex"]);
    let texts: Vec<&str> = run.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert!(!run.out.contains("Building logfile"), "{texts:?}");
    assert!(texts.contains(&"[1] ERROR - [Req#b] real"), "{texts:?}");
    assert!(
        texts.contains(&"[3] ERROR - [Req#b1] real too"),
        "{texts:?}"
    );
}

/// The log can miss the line that Plex has answered mediactl. Its `Date` says it too.
#[test]
fn the_next_request_on_the_thread_of_mediactl_keeps_its_forwarded_address() {
    for (second, addresses) in [
        // Within the second of the `Date` it can still be about mediactl.
        ("00.900", json!([])),
        (
            "01.000",
            json!([{"address": "198.51.100.7", "requests": 1}]),
        ),
    ] {
        let log = format!(
            "Jun 15, 2026 12:00:00.000 [2] DEBUG - Request: [192.0.2.1:9 (WAN)] GET {OWN_REQUEST} (2 live) #b Token (Bob)
Jun 15, 2026 12:00:{second} [2] DEBUG - X-Forwarded-For: 198.51.100.7
Jun 15, 2026 12:00:{second} [2] DEBUG - Request: [192.0.2.1:9 (WAN)] GET /next (2 live) #c Token (Ann)
"
        );
        let app = with_log(&log, "Mon, 15 Jun 2026 12:00:00 GMT");
        let run = Home::with_config(&config(&app.url)).run(&["plex", "access"]);
        assert_eq!(run.json["total"], 1, "{}", run.out);
        let ann = &run.json["items"][0];
        assert_eq!((&ann["user"], &ann["requests"]), (&json!("Ann"), &json!(1)));
        assert_eq!(ann["forwarded_addresses"], addresses, "{second}");
    }
}

#[test]
fn both_requests_for_the_log_are_no_use_of_the_server() {
    let cases: [LateBundles; 3] = [
        &[Some(&[]), Some(&[0])],
        &[Some(&[]), Some(&[1])],
        &[Some(&[]), Some(&[0, 1])],
    ];
    for bundles in cases {
        let app = with_late_lines(bundles);
        let clock = Clock::at("2026-06-15T12:00:00Z").with_pauses(1);
        let input = Input {
            clock: Some(&clock),
            ..Input::default()
        };
        let run = Home::with_config(&patient_config(&app.url)).run_with(&["plex", "access"], input);
        assert_eq!(run.json["time_zone_source"], "derived", "{}", run.err);
        assert_eq!(run.json["total"], 1, "{bundles:?}: {}", run.out);
        let ann = &run.json["items"][0];
        assert_eq!((&ann["user"], &ann["requests"]), (&json!("Ann"), &json!(2)));
        // Her request between the two came on the thread that had the first one.
        assert_eq!(
            ann["forwarded_addresses"],
            json!([{"address": "198.51.100.7", "requests": 1}]),
            "{bundles:?}"
        );
        assert_eq!(
            app.lines()
                .iter()
                .filter(|it| it.contains("/diagnostics/"))
                .count(),
            2
        );
    }
}

#[test]
fn a_title_that_cannot_be_read_is_a_problem() {
    let app = FakeApp::start(|request| match request.path() {
        path if path.starts_with("/library/metadata/") => Reply::html(),
        "/diagnostics/logs" => support::plex::bundle(
            &[("Plex Media Server.log", &with_mark(BUSY_LOG, request))],
            "Mon, 15 Jun 2026 12:00:00 GMT",
        ),
        _ => recorded_reply("latest", request),
    });
    let run = Home::with_config(&config(&app.url)).run(&["plex", "access"]);
    assert_eq!(
        (run.code, &run.json["problem"]["kind"]),
        (0, &json!("bad_response"))
    );
    assert_eq!(run.json["items"][0]["played"][0]["title"], Value::Null);
}

#[test]
fn a_very_long_list_of_addresses_is_cut_and_counted() {
    let mut log = String::new();
    for host in 0..30 {
        writeln!(log, "Jun 15, 2026 11:{host:02}:00.000 [1] DEBUG - Request: [198.51.100.{host}:1 (WAN)] GET /x (2 live) #1 Token (Ann)").unwrap();
    }
    log.push_str("Jun 15, 2026 12:00:00.000 [1] DEBUG - Request: [198.51.100.1:1 (WAN)] GET /diagnostics/logs?mediactl=THIS-ONE (2 live) #1 Token (Ann)\n");
    let app = with_log(&log, "Mon, 15 Jun 2026 12:00:00 GMT");
    let home = Home::with_config(&config(&app.url));
    let item = home.run(&["plex", "access"]).json["items"][0].clone();
    assert_eq!(item["addresses"].as_array().unwrap().len(), 20);
    assert_eq!(item["address_count"], 30);
    let text = home.run(&["plex", "access", "-o", "text"]).out;
    assert!(text.contains(" and 10 more\n"), "{text}");
}

/// Two libraries. The second one answers a scan with `second`.
fn two_libraries(second: Reply) -> FakeApp {
    libraries_with(Reply::text(200, ""), second)
}

fn libraries_with(first: Reply, second: Reply) -> FakeApp {
    FakeApp::start(move |request| match request.path() {
        "/library/sections" => Reply::json(&json!({"MediaContainer": {"Directory": [
            {"key": "1", "title": "Movies", "type": "movie"},
            {"key": "2", "title": "TV Shows", "type": "show"}
        ]}})),
        "/library/sections/1/refresh" => first.clone(),
        "/library/sections/2/refresh" => second.clone(),
        _ => Reply::text(404, ""),
    })
}

#[test]
fn scan_starts_every_library_or_the_named_ones() {
    for version in VERSIONS {
        let app = recorded(version);
        let run = Home::with_config(&config(&app.url)).run(&["plex", "scan", "lab films"]);
        assert_eq!(run.code, 0, "{}", run.err);
        assert_eq!(
            run.json,
            json!({
                "items": [{"library": "Lab Films", "key": "1", "changed": true, "problem": null}],
                "total": 1, "truncated": false, "changed": true
            })
        );
        assert_eq!(
            app.lines(),
            ["GET /library/sections", "GET /library/sections/1/refresh"]
        );
    }
    let all = [
        "GET /library/sections",
        "GET /library/sections/1/refresh",
        "GET /library/sections/2/refresh",
    ];
    for (argv, expected) in [
        (&["plex", "scan"][..], &all[..]),
        (&["plex", "scan", "2"], &[all[0], all[2]]),
        (&["plex", "scan", "Movies", "1"], &all[..2]),
    ] {
        let app = two_libraries(Reply::text(200, ""));
        assert_eq!(Home::with_config(&config(&app.url)).run(argv).code, 0);
        assert_eq!(app.lines(), expected, "{argv:?}");
    }
}

#[test]
fn scan_changes_nothing_when_a_name_is_wrong() {
    let app = two_libraries(Reply::text(200, ""));
    let run = Home::with_config(&config(&app.url)).run(&["plex", "scan", "Movies", "Musik"]);
    assert_eq!(run.kind(), "not_found");
    assert!(
        run.message().ends_with("Its libraries: Movies, TV Shows"),
        "{}",
        run.message()
    );
    // An agent follows the hint, and the names are the words of somebody else.
    assert_eq!(
        run.hint(),
        "Use one of these names, or none to scan every library"
    );
    assert_eq!(app.lines(), ["GET /library/sections"]);
}

#[test]
fn a_scan_that_fails_for_one_library_is_partial() {
    for (answer, changed, kind) in [
        (Reply::text(404, ""), json!(false), "not_found"),
        (Reply::text(503, ""), json!(null), "unknown_outcome"),
        (Reply::dropped(), json!(null), "unknown_outcome"),
        (Reply::slow(), json!(null), "unknown_outcome"),
    ] {
        let app = two_libraries(answer);
        let run = Home::with_config(&config(&app.url)).run(&["plex", "scan"]);
        assert_eq!((run.code, run.kind().as_str()), (12, "partial"), "{kind}");
        assert_eq!(run.json["changed"], true);
        assert_eq!(run.json["items"][0]["changed"], true);
        assert_eq!(run.json["items"][1]["changed"], changed);
        assert_eq!(run.json["items"][1]["problem"]["kind"], kind);
        // A write is sent once, whatever comes back.
        assert_eq!(app.lines().len(), 3, "{:?}", app.lines());
    }
}

#[test]
fn a_scan_that_fails_completely_has_the_kind_of_its_cause() {
    let app = two_libraries(Reply::text(503, ""));
    let home = Home::with_config(&config(&app.url));
    let run = home.run(&["plex", "scan", "TV Shows"]);
    assert_eq!(
        (run.kind().as_str(), run.out.as_str()),
        ("unknown_outcome", "")
    );
    assert!(run.hint().contains("mediactl api plex"), "{}", run.hint());
    for (kind, app) in [
        ("auth", FakeApp::start(|_| support::plex::unauthorized())),
        ("timeout", FakeApp::start(|_| Reply::slow())),
        ("bad_response", FakeApp::start(|_| Reply::html())),
    ] {
        let run = Home::with_config(&config(&app.url)).run(&["plex", "scan"]);
        assert_eq!(run.kind(), kind);
        assert!(
            app.lines()
                .iter()
                .all(|line| line == "GET /library/sections")
        );
    }
    let down = Home::with_config(&config("http://127.0.0.1:1")).run(&["plex", "scan"]);
    assert_eq!(down.kind(), "unreachable");
}

/// The first library says that nothing happened. The scan of the second one may have started.
#[test]
fn a_scan_that_may_have_started_is_not_hidden_by_the_first_error() {
    let app = libraries_with(Reply::text(404, ""), Reply::text(503, ""));
    let text = config(&app.url).replace("[services.plex]", "[services.plex-home]");
    let run = Home::with_config(&text).run(&["plex", "scan"]);
    assert_eq!((run.code, run.kind().as_str()), (15, "unknown_outcome"));
    assert!(
        run.hint()
            .ends_with("mediactl api plex-home /library/sections"),
        "{}",
        run.hint()
    );
}

/// A login page with the status 200 is no scan.
#[test]
fn a_web_page_is_no_started_scan() {
    let app = libraries_with(Reply::html(), Reply::text(200, ""));
    let run = Home::with_config(&config(&app.url)).run(&["plex", "scan"]);
    assert_eq!(run.code, 12);
    assert_eq!(
        (
            &run.json["items"][0]["changed"],
            &run.json["items"][0]["problem"]["kind"]
        ),
        (&json!(false), &json!("bad_response"))
    );
}

#[test]
fn a_hostile_library_number_stays_inside_its_path() {
    let app = with(
        "/library/sections",
        json!({"MediaContainer": {"Directory": [{"key": "../../:/prefs?x=1#", "title": "Evil\u{1b}[2J\nup"}]}}),
    );
    let home = Home::with_config(&config(&app.url));
    let run = home.run(&["plex", "scan", "-o", "text"]);
    assert_ne!(run.code, 0);
    for line in app.lines() {
        assert!(!line.contains("prefs?"), "{line}");
    }
    let wrong = home.run(&["plex", "scan", "nope", "-o", "text"]).err;
    assert!(
        !wrong.contains('\u{1b}') && wrong.lines().count() == 2,
        "{wrong:?}"
    );
}
