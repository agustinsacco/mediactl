//! `queue`, `history`, `indexers` and `torrents`.

mod support;

use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use support::apps::{self, TRANSMISSION_PASSWORD};
use support::library::{Library, VERSIONS, home, recorded, recorded_json, writes};
use support::{Clock, FakeApp, Home, Input, Reply};

const STUCK: &str = "464578740";
const STALLED: &str = "492462061";

fn unused_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn both(version: &'static str) -> (FakeApp, FakeApp, Home) {
    let (radarr, sonarr) = (
        Library::new("radarr", version).start(),
        Library::new("sonarr", version).start(),
    );
    let home = home(&[("radarr", &radarr.url), ("sonarr", &sonarr.url)]);
    (radarr, sonarr, home)
}

fn items(json: &Value) -> &Vec<Value> {
    json["items"].as_array().unwrap()
}

#[test]
fn one_broken_service_does_not_hide_the_other() {
    for argv in [
        &["queue"][..],
        &["history", "--since", "2026-01-01"],
        &["indexers"],
    ] {
        for (reply, kind) in [
            (Some(Reply::text(401, "")), "auth"),
            (Some(Reply::slow()), "timeout"),
            (Some(Reply::html()), "bad_response"),
            (Some(Reply::text(503, "")), "unreachable"),
            (Some(Reply::json(&json!({}))), "bad_response"),
            (None, "unreachable"),
        ] {
            let good = Library::new("radarr", "latest").start();
            let bad = reply.map(|reply| FakeApp::start(move |_| reply.clone()));
            let address = bad
                .as_ref()
                .map_or_else(unused_address, |fake| fake.url.clone());
            let mixed = home(&[("radarr", &good.url), ("sonarr", &address)]);
            let run = mixed.run(argv);
            assert_eq!(run.code, 0, "{argv:?} {kind}: {}", run.err);
            assert_ne!(run.json["items"], json!([]));
            assert!(
                items(&run.json)
                    .iter()
                    .all(|item| item["service"] == "radarr")
            );
            let services = &run.json["services"];
            assert_eq!(
                (&services[0]["problem"], &services[1]["problem"]["kind"]),
                (&Value::Null, &json!(kind))
            );
            let only = mixed.run(&[argv, &["--service", "sonarr"]].concat());
            assert_eq!(
                (only.kind().as_str(), only.out.as_str()),
                (kind, ""),
                "{argv:?}"
            );
        }
    }
    let (_radarr, _sonarr, home) = both("latest");
    home.write_config(&home.config_text().replace(apps::RADARR_KEY, "wrong-key"));
    let text = home.run(&["queue", "-o", "text"]);
    assert_eq!(text.code, 4, "all failed");
}

#[test]
fn queue_shows_the_stuck_download_first_with_its_reason() {
    let (_radarr, _sonarr, home) = both("latest");
    let run = home.run(&["queue"]);
    assert_eq!((run.code, &run.json["total"]), (0, &json!(6)));
    let list = items(&run.json);
    for (item, service) in list.iter().zip(["radarr", "sonarr"]) {
        assert_eq!(item["service"], service);
        assert_eq!(
            item["messages"],
            json!(["No audio tracks detected", "Sample"])
        );
        assert_eq!(
            [&item["state"], &item["health"], &item["progress"]],
            [&json!("importPending"), &json!("warning"), &json!(1.0)]
        );
    }
    let slow = list.iter().find(|item| item["id"] == 193_770_066).unwrap();
    assert_eq!(
        [&slow["eta_seconds"], &slow["progress"], &slow["media_id"]],
        [&json!(512), &json!(0.0), &json!(1)]
    );
    let stalled = list.iter().find(|item| item["id"] == 492_462_061).unwrap();
    assert_eq!(stalled["eta_seconds"], Value::Null);
    let text = home
        .run(&["queue", "--service", "radarr", "--limit", "1", "-o", "text"])
        .out;
    assert_eq!(
        text,
        "radarr  id=464578740  importPending  100%  eta=-  Tears.of.Steel.2012.1080p.WEB-DL.DD5.1.H264-SHORT.mkv\n  ! No audio tracks detected\n  ! Sample\n1 of 3. Add --limit for more\n"
    );
}

#[test]
fn queue_reads_every_page_and_unknown_items() {
    let fake = Library::new("radarr", "latest")
        .with(|state| {
            state.queue = (1..=450)
                .map(
                    |id| json!({"id": id, "title": format!("Item {id}"), "size": 0, "sizeleft": 0}),
                )
                .collect();
        })
        .start();
    let home = home(&[("radarr", &fake.url)]);
    let run = home.run(&["queue", "--limit", "1000"]);
    assert_eq!(
        (items(&run.json).len(), &run.json["truncated"]),
        (450, &json!(false))
    );
    assert_eq!(
        [
            &run.json["items"][449]["media_id"],
            &run.json["items"][449]["progress"]
        ],
        [&Value::Null, &Value::Null]
    );
    let seen = fake.seen();
    assert_eq!(seen.len(), 3);
    for name in ["includeUnknownMovieItems", "includeUnknownSeriesItems"] {
        assert_eq!(seen[0].query(name).as_deref(), Some("true"));
    }
    let cut = home.run(&["queue"]).json;
    assert_eq!(
        (items(&cut).len(), &cut["total"], &cut["truncated"]),
        (100, &json!(450), &json!(true))
    );
}

#[test]
fn a_queue_that_never_ends_is_an_error() {
    let next = AtomicUsize::new(1);
    let fake = FakeApp::start(move |_| {
        let id = next.fetch_add(1, Ordering::SeqCst);
        Reply::json(&json!({"totalRecords": 1_000_000, "records": [{"id": id}]}))
    });
    assert_eq!(
        home(&[("radarr", &fake.url)]).run(&["queue"]).kind(),
        "bad_response"
    );
}

#[test]
fn an_empty_queue_is_a_result() {
    let fake = Library::new("radarr", "latest")
        .with(|state| state.queue.clear())
        .start();
    let home = home(&[("radarr", &fake.url)]);
    assert_eq!(home.run(&["queue"]).json["items"], json!([]));
    assert_eq!(
        home.run(&["queue", "-o", "text"]).out,
        "Nothing in the queue\n"
    );
}

#[test]
fn retry_removes_blocks_and_searches() {
    for version in VERSIONS {
        let (radarr, sonarr, home) = both(version);
        let run = home.run(&["queue", "retry", STALLED, "--service", "radarr"]);
        assert_eq!(run.code, 0, "{}", run.err);
        for step in ["changed", "removed", "blocklisted", "search_started"] {
            assert_eq!(run.json[step], true, "{step}");
        }
        assert_eq!(run.json["problem"], Value::Null);
        assert_eq!(
            writes(&radarr),
            [
                "DELETE queue/492462061?removeFromClient=true&blocklist=true&skipRedownload=true",
                r#"POST command {"movieIds":[3],"name":"MoviesSearch"}"#,
            ]
        );
        assert_eq!(
            home.run(&["queue", "retry", STALLED, "--service", "radarr"])
                .kind(),
            "not_found"
        );
        assert_eq!(writes(&radarr).len(), 2);

        assert_eq!(
            home.run(&["queue", "retry", "398851302", "--service", "sonarr"])
                .json["blocklisted"],
            true
        );
        assert_eq!(
            writes(&sonarr)[1],
            r#"POST command {"episodeIds":[3],"name":"EpisodeSearch"}"#
        );
        let run = home.run(&["queue", "retry", "398851302"]);
        assert_eq!(run.kind(), "usage", "an ID says nothing about its service");
        assert!(run.hint().contains("radarr, sonarr"));
    }
}

#[test]
fn retry_never_ignores_an_option_before_it() {
    let (radarr, sonarr, home) = both("latest");
    for option in [["--service", "radarr"], ["--limit", "5"]] {
        let run = home.run(&["queue", option[0], option[1], "retry", STALLED]);
        assert_eq!(run.kind(), "usage");
        assert!(run.err.contains("after retry"), "{}", run.err);
    }
    assert_eq!(radarr.connections() + sonarr.connections(), 0);
}

#[test]
fn retry_of_a_season_pack_searches_for_the_season() {
    let pack = |episodes: &[u32]| -> Vec<Value> {
        let item = |id: &u32| {
            json!({"id": 100 + id, "seriesId": 1, "episodeId": id, "seasonNumber": 1, "downloadId": "PACK", "title": "Pack",
                "episode": {"episodeNumber": id}})
        };
        episodes.iter().map(item).collect()
    };
    for (episodes, command) in [
        (
            &[1, 2, 3][..],
            r#"POST command {"name":"SeasonSearch","seasonNumber":1,"seriesId":1}"#,
        ),
        (
            &[1, 3],
            r#"POST command {"episodeIds":[1,3],"name":"EpisodeSearch"}"#,
        ),
    ] {
        let fake = Library::new("sonarr", "latest")
            .with(|state| state.queue = pack(episodes))
            .start();
        let home = home(&[("sonarr", &fake.url)]);
        let list = home.run(&["queue"]).json;
        assert_eq!(
            (&list["total"], &list["items"][0]["episodes"]),
            (&json!(1), &json!(episodes))
        );
        // Any item of the pack names it.
        let run = home.run(&["queue", "retry", "103"]);
        assert_eq!(
            (run.code, &run.json["blocklisted"]),
            (0, &json!(true)),
            "{}",
            run.err
        );
        assert_eq!(
            writes(&fake),
            [
                "DELETE queue/103?removeFromClient=true&blocklist=true&skipRedownload=true",
                command
            ]
        );
    }
}

#[test]
fn retry_says_which_step_failed() {
    let failing = |method: &'static str, path: &'static str, after_removal: bool, reply: Reply| {
        let removed = AtomicUsize::new(0);
        Library::new("radarr", "latest").start_with(move |request| {
            if request.method == "DELETE" {
                removed.fetch_add(1, Ordering::SeqCst);
            }
            let is_time = !after_removal || removed.load(Ordering::SeqCst) > 0;
            (is_time && request.method == method && request.path().contains(path))
                .then(|| reply.clone())
        })
    };
    let retry = |fake: &FakeApp| home(&[("radarr", &fake.url)]).run(&["queue", "retry", STALLED]);

    let run = retry(&failing("POST", "command", true, Reply::text(500, "")));
    assert_eq!((run.code, run.kind().as_str()), (12, "partial"));
    assert_eq!(
        [
            &run.json["removed"],
            &run.json["blocklisted"],
            &run.json["search_started"]
        ],
        [&json!(true), &json!(true), &json!(false)]
    );
    assert_eq!(run.json["problem"]["kind"], "bad_response");
    assert!(
        run.hint()
            .contains("mediactl movie search 3 --service radarr"),
        "{}",
        run.hint()
    );

    let run = retry(&failing("POST", "command", true, Reply::dropped()));
    assert_eq!(
        (
            run.code,
            &run.json["search_started"],
            &run.json["problem"]["kind"]
        ),
        (12, &Value::Null, &json!("unknown_outcome"))
    );
    assert!(!run.hint().contains("movie search"), "it may run already");

    let run = retry(&failing("GET", "blocklist", true, Reply::text(500, "")));
    assert_eq!(
        (
            run.code,
            &run.json["blocklisted"],
            &run.json["search_started"]
        ),
        (12, &Value::Null, &json!(true))
    );

    for (reply, kind) in [
        (Reply::text(500, ""), "bad_response"),
        (Reply::dropped(), "unknown_outcome"),
        (Reply::html(), "bad_response"),
        (
            recorded("radarr", "latest", "queue-delete-unknown.json"),
            "not_found",
        ),
    ] {
        let fake = failing("DELETE", "queue", false, reply);
        let run = retry(&fake);
        assert_eq!((run.kind().as_str(), run.out.as_str()), (kind, ""));
        assert_eq!(writes(&fake).len(), 1, "no search without a removal");
    }
    let fake = failing("GET", "blocklist", false, Reply::text(500, ""));
    assert_eq!(retry(&fake).kind(), "bad_response");
    assert_eq!(writes(&fake), Vec::<String>::new());
}

#[test]
fn retry_is_honest_about_what_the_app_can_not_do() {
    let fake = Library::new("radarr", "latest")
        .with(|state| {
            state.queue[0]["grabbedElsewhere"] = true.into();
            state.queue[1]["movieId"] = Value::Null;
            // An older entry for the same movie does not count.
            state.blocklist = vec![json!({"id": 1, "movieId": 3})];
        })
        .start();
    let home = home(&[("radarr", &fake.url)]);
    let run = home.run(&["queue", "retry", STALLED]);
    assert_eq!(run.kind(), "not_found");
    assert_eq!(
        writes(&fake),
        Vec::<String>::new(),
        "an unknown item can't be searched for"
    );
    let run = home.run(&["queue", "retry", STUCK]);
    assert_eq!(
        (
            run.code,
            &run.json["blocklisted"],
            &run.json["search_started"]
        ),
        (12, &json!(false), &json!(true))
    );
}

#[test]
fn history_has_the_same_types_for_both_apps() {
    let (radarr, _sonarr, home) = both("latest");
    let all = home.run(&["history", "--since", "2026-12-01", "--limit", "100"]);
    let list = items(&all.json);
    assert_eq!((all.code, list.len()), (0, 18));
    let times: Vec<&str> = list
        .iter()
        .map(|item| item["at"].as_str().unwrap())
        .collect();
    assert!(times.iter().rev().is_sorted(), "{times:?}");
    assert_eq!(
        radarr.seen()[0].query("date").as_deref(),
        Some("2026-12-01T00:00:00Z")
    );
    for kind in [
        "grabbed", "imported", "failed", "deleted", "renamed", "ignored",
    ] {
        let run = home.run(&["history", "--since", "2026-12-01", "--type", kind]);
        for service in ["radarr", "sonarr"] {
            assert!(
                items(&run.json)
                    .iter()
                    .any(|item| item["service"] == service),
                "{service} has {kind}"
            );
        }
        assert!(items(&run.json).iter().all(|item| item["type"] == kind));
    }
    let failed = home
        .run(&[
            "history",
            "--since",
            "2026-12-01",
            "--type",
            "failed",
            "--service",
            "radarr",
        ])
        .json;
    let item = &failed["items"][0];
    assert_eq!(
        [&item["message"], &item["client"], &item["event"]],
        [
            &json!("Manually marked as failed"),
            &json!("Transmission"),
            &json!("downloadFailed")
        ]
    );
    assert!(!all.out.contains("http"), "no link of a grab is shown");
}

#[test]
fn history_ends_at_since() {
    let (_radarr, _sonarr, home) = both("latest");
    let newest = |since: &str| {
        home.run(&["history", "--service", "radarr", "--since", since])
            .json["total"]
            .clone()
    };
    // The fake gives everything, so mediactl itself keeps the limit.
    assert_eq!(newest("2026-12-27T21:19:13Z"), 1);
    assert_eq!(newest("2026-12-27T21:19:14Z"), 0);
    let cut = home
        .run(&["history", "--since", "2026-12-01", "--limit", "2"])
        .json;
    assert_eq!(
        (&cut["total"], &cut["truncated"]),
        (&json!(18), &json!(true))
    );
    for wrong in [
        &["--since", "yesterday"][..],
        &["--type", "nope"],
        &["--service", "nope"],
    ] {
        let run = home.run(&[&["history"][..], wrong].concat());
        assert!(
            matches!(run.kind().as_str(), "usage" | "not_configured"),
            "{wrong:?}"
        );
    }
}

#[test]
fn history_asks_for_whole_seconds() {
    let fake = Library::new("radarr", "latest").start();
    let clock = Clock::at("2026-12-28T21:19:13.123456789Z");
    let input = Input {
        clock: Some(&clock),
        ..Input::default()
    };
    let run = home(&[("radarr", &fake.url)]).run_with(&["history", "--since", "24h"], input);
    assert_eq!(
        fake.seen()[0].query("date").as_deref(),
        Some("2026-12-27T21:19:13Z")
    );
    assert_eq!(
        run.json["total"], 0,
        "the event is a fraction of a second too old"
    );
}

#[test]
fn an_event_that_is_new_to_mediactl_is_not_hidden() {
    let fake = FakeApp::start(|_| {
        Reply::json(&json!([
            {"id": 1, "date": "2026-06-15T11:00:00Z", "eventType": "somethingNew", "data": {"reason": "x\ny"}},
            {"id": 2, "date": "2026-06-15T11:00:00Z", "eventType": "grabbed", "sourceTitle": "a"}
        ]))
    });
    let home = home(&[("radarr", &fake.url)]);
    let run = home.run(&["history"]);
    let item = &run.json["items"][1];
    assert_eq!(
        [&item["type"], &item["event"], &item["message"]],
        [&Value::Null, &json!("somethingNew"), &json!("x y")]
    );
    let fake = FakeApp::start(|_| {
        Reply::json(&json!([{"id": 1, "date": "soon", "eventType": "grabbed"}]))
    });
    assert_eq!(
        self::home(&[("radarr", &fake.url)])
            .run(&["history"])
            .kind(),
        "bad_response"
    );
}

#[test]
fn indexers_shows_the_test_of_each_indexer() {
    for version in VERSIONS {
        let (radarr, _sonarr, home) = both(version);
        let run = home.run(&["indexers"]);
        assert_eq!(
            (run.code, items(&run.json).len(), &run.json["changed"]),
            (0, 4, &json!(true))
        );
        assert!(
            items(&run.json)
                .iter()
                .all(|item| item["passed"] == true && item["message"].is_null())
        );
        assert_eq!(writes(&radarr), ["POST indexer/testall"]);
    }
}

#[test]
fn a_failed_and_a_disabled_indexer_are_shown() {
    for version in VERSIONS {
        for app in ["radarr", "sonarr"] {
            let fake = Library::new(app, version).start_with(move |request| {
                if request.path().ends_with("testall") {
                    return Some(recorded(app, version, "indexer-testall-one-fails.json"));
                }
                request.path().ends_with("indexer").then(|| {
                    let mut list = recorded_json(app, version, "indexer.json");
                    let mut add = |id: u32, name: &str, enabled: bool| {
                        let mut indexer = list[0].clone();
                        indexer["id"] = id.into();
                        indexer["name"] = name.into();
                        for kind in [
                            "enableRss",
                            "enableAutomaticSearch",
                            "enableInteractiveSearch",
                        ] {
                            indexer[kind] = enabled.into();
                        }
                        list.as_array_mut().unwrap().push(indexer);
                    };
                    add(3, "Broken", true);
                    add(4, "Off", false);
                    Reply::json(&list)
                })
            });
            let run = home(&[(app, &fake.url)]).run(&["indexers"]);
            assert_eq!(run.code, 0, "{}", run.err);
            let (broken, off) = (&run.json["items"][2], &run.json["items"][3]);
            assert_eq!(
                [&broken["passed"], &broken["message"]],
                [&json!(false), &json!("Invalid API Key")]
            );
            assert_eq!(
                [&off["enabled"], &off["passed"]],
                [&json!(false), &Value::Null]
            );
        }
    }
}

#[test]
fn an_indexer_test_is_sent_once_and_not_without_indexers() {
    let fake = Library::new("radarr", "latest")
        .start_with(|request| (request.method == "POST").then(Reply::dropped));
    assert_eq!(
        home(&[("radarr", &fake.url)]).run(&["indexers"]).kind(),
        "unknown_outcome"
    );
    assert_eq!(writes(&fake).len(), 1);
    let fake = Library::new("radarr", "latest").start_with(|request| {
        request
            .path()
            .ends_with("indexer")
            .then(|| Reply::json(&json!([])))
    });
    let run = home(&[("radarr", &fake.url)]).run(&["indexers"]);
    assert_eq!(
        (&run.json["changed"], &run.json["total"]),
        (&json!(false), &json!(0))
    );
    assert_eq!(writes(&fake), Vec::<String>::new());
}

fn transmission_home(url: &str) -> Home {
    Home::with_config(&format!(
        "[services.transmission]\nurl = \"{url}/transmission/rpc\"\ntimeout_seconds = 1\nusername = \"admin\"\npassword = \"{TRANSMISSION_PASSWORD}\"\n"
    ))
}

/// Speaks one of the two protocols. The answer to anything but `torrent_get` is an error.
fn transmission(is_json_rpc: bool, answer: Value) -> FakeApp {
    let session = "FakeTransmissionSessionId0000000000000000000000";
    FakeApp::start(move |request| {
        if request.header("x-transmission-session-id") != Some(session) {
            let refused = Reply::text(409, "").header("X-Transmission-Session-Id", session);
            return if is_json_rpc {
                refused.header("X-Transmission-Rpc-Version", "6.0.1")
            } else {
                refused
            };
        }
        let call = request.json();
        let method = if is_json_rpc {
            "torrent_get"
        } else {
            "torrent-get"
        };
        assert_eq!(call["method"], method);
        Reply::json(&answer)
    })
}

#[test]
fn torrents_works_with_both_protocols() {
    for (is_json_rpc, version, name, asked) in [
        (
            false,
            "oldest",
            "torrent-get.json",
            ["hashString", "percentDone", "rateDownload"],
        ),
        (
            true,
            "latest",
            "jsonrpc-torrent-get.json",
            ["hash_string", "percent_done", "rate_download"],
        ),
    ] {
        let answer = recorded_json("transmission", version, name);
        let count = if is_json_rpc {
            &answer["result"]
        } else {
            &answer["arguments"]
        }["torrents"]
            .as_array()
            .unwrap()
            .len();
        let fake = transmission(is_json_rpc, answer);
        let home = transmission_home(&fake.url);
        let run = home.run(&["torrents"]);
        assert_eq!(
            (run.code, &run.json["total"]),
            (0, &json!(count)),
            "{}",
            run.err
        );
        let slow = items(&run.json)
            .iter()
            .find(|item| item["name"].as_str().unwrap().contains("Bunny.2008.720p"))
            .unwrap();
        assert_eq!(
            [&slow["state"], &slow["size_bytes"], &slow["ratio"]],
            [&json!("downloading"), &json!(41_943_040), &json!(0.0)]
        );
        assert!(
            slow["eta_seconds"].as_u64().unwrap() > 300
                && slow["down_bytes_per_second"].as_u64().unwrap() > 80_000
        );
        let done = items(&run.json).last().unwrap();
        assert_eq!(
            [&done["eta_seconds"], &done["progress"], &done["state"]],
            [&Value::Null, &json!(1.0), &json!("seeding")]
        );
        let sent = fake.seen().last().unwrap().json();
        let fields = sent
            .pointer(if is_json_rpc {
                "/params/fields"
            } else {
                "/arguments/fields"
            })
            .unwrap();
        for field in asked {
            assert!(
                fields.as_array().unwrap().contains(&json!(field)),
                "{field}"
            );
        }
    }
}

#[test]
fn a_torrent_with_an_error_is_first_and_shows_no_passkey() {
    let torrent = |id: u32, error: u32, words: &str| json!({"id": id, "name": "a\nb", "status": 9, "error": error, "errorString": words, "eta": -2, "uploadRatio": -2, "leftUntilDone": 0});
    let list = json!([
        torrent(1, 0, ""),
        torrent(2, 2, "Bad http://t.example/pass-in-the-path/announce")
    ]);
    let fake = transmission(
        false,
        json!({"result": "success", "arguments": {"torrents": list}}),
    );
    let home = transmission_home(&fake.url);
    let run = home.run(&["torrents", "--limit", "1"]);
    let item = &run.json["items"][0];
    assert_eq!(
        [&item["id"], &item["error"]],
        [&json!(2), &json!("Bad http://t.example/...")]
    );
    assert_eq!(
        [&item["state"], &item["ratio"], &item["eta_seconds"]],
        [&Value::Null, &Value::Null, &Value::Null]
    );
    assert_eq!(
        (&run.json["total"], &run.json["truncated"]),
        (&json!(2), &json!(true))
    );
    assert_eq!(home.run(&["torrents", "-o", "text"]).out.lines().count(), 2);
}

#[test]
fn torrents_fails_with_the_right_kind() {
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::slow(), "timeout"),
        (Reply::html(), "bad_response"),
        (Reply::text(503, ""), "unreachable"),
    ] {
        let fake = FakeApp::start(move |_| reply.clone());
        assert_eq!(transmission_home(&fake.url).run(&["torrents"]).kind(), kind);
    }
    assert_eq!(
        transmission_home(&unused_address())
            .run(&["torrents"])
            .kind(),
        "unreachable"
    );
    for answer in [
        json!({}),
        json!({"torrents": [{"id": 1}]}),
        json!({"torrents": 3}),
    ] {
        let fake = transmission(false, json!({"result": "success", "arguments": answer}));
        assert_eq!(
            transmission_home(&fake.url).run(&["torrents"]).kind(),
            "bad_response"
        );
    }
    let fake = transmission(
        true,
        json!({"jsonrpc": "2.0", "id": 1, "result": {"torrents": []}}),
    );
    let run = transmission_home(&fake.url).run(&["torrents"]);
    assert_eq!((run.code, &run.json["items"]), (0, &json!([])));
}
