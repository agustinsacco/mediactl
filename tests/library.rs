//! `movie` and `show`, apart from releases.

mod support;

use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use support::library::{Library, VERSIONS, home, recorded, recorded_json, writes};
use support::{FakeApp, Home, Reply};

const NEW_MOVIE: &str = "1627969";
const NEW_SHOW: &str = "71547";
const SEASONS_OF_NEW_SHOW: [u32; 4] = [0, 1, 2, 3];

fn unused_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// Runs `test` with a fresh app and its home, for the oldest and the latest version.
fn each_version(app: &'static str, test: impl Fn(&str, &FakeApp, &Home)) {
    for version in VERSIONS {
        let fake = Library::new(app, version).start();
        let home = home(&[(app, &fake.url)]);
        test(version, &fake, &home);
    }
}

fn titles(json: &Value) -> Vec<&str> {
    let items = json["items"].as_array().unwrap().iter();
    items.map(|item| item["title"].as_str().unwrap()).collect()
}

/// Every command that starts with a read, with IDs that exist.
const COMMANDS: &[(&str, &[&str])] = &[
    ("radarr", &["movie", "find", "x"]),
    ("radarr", &["movie", "add", NEW_MOVIE]),
    ("radarr", &["movie", "search", "1"]),
    ("radarr", &["movie", "list"]),
    ("radarr", &["movie", "releases", "1"]),
    ("sonarr", &["show", "find", "x"]),
    ("sonarr", &["show", "add", NEW_SHOW]),
    ("sonarr", &["show", "search", "1"]),
    ("sonarr", &["show", "list"]),
    ("sonarr", &["show", "releases", "1", "1"]),
    ("sonarr", &["show", "monitor", "1", "1"]),
];

#[test]
fn each_way_to_fail_has_its_kind_and_nothing_is_changed() {
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::slow(), "timeout"),
        (Reply::html(), "bad_response"),
        (Reply::json(&json!({})), "bad_response"),
        (Reply::text(503, ""), "unreachable"),
    ] {
        let fake = FakeApp::start(move |_| reply.clone());
        let home = home(&[("radarr", &fake.url), ("sonarr", &fake.url)]);
        for (_, argv) in COMMANDS {
            let run = home.run(argv);
            assert_eq!(
                (run.kind().as_str(), run.out.as_str()),
                (kind, ""),
                "{argv:?}"
            );
        }
        assert_eq!(writes(&fake), Vec::<String>::new());
    }
    let down = unused_address();
    let home = home(&[("radarr", &down), ("sonarr", &down)]);
    for (_, argv) in COMMANDS {
        assert_eq!(home.run(argv).kind(), "unreachable", "{argv:?}");
    }
}

#[test]
fn a_service_is_never_a_guess() {
    let fakes = [
        Library::new("radarr", "latest").start(),
        Library::new("radarr", "latest").start(),
        Library::new("sonarr", "latest").start(),
    ];
    let names = ["radarr", "radarr-4k", "sonarr"];
    let services: Vec<(&str, &str)> = names
        .into_iter()
        .zip(fakes.iter().map(|fake| fake.url.as_str()))
        .collect();
    let several = home(&services);
    let run = several.run(&["movie", "list"]);
    assert_eq!(run.kind(), "usage");
    assert!(run.hint().contains("radarr, radarr-4k"), "{}", run.hint());
    assert_eq!(
        several
            .run(&["movie", "list", "--service", "sonarr"])
            .kind(),
        "usage"
    );
    assert_eq!(fakes.iter().map(FakeApp::connections).sum::<usize>(), 0);

    several.write_config(&several.config_text().replace(
        "[services.radarr-4k]",
        "[services.radarr-4k]\ndefault = true",
    ));
    assert_eq!(several.run(&["movie", "list"]).code, 0);
    assert_eq!(
        (fakes[0].connections(), fakes[1].connections() > 0),
        (0, true)
    );
    assert_eq!(
        several.run(&["movie", "list", "--service", "radarr"]).code,
        0
    );
    assert!(fakes[0].connections() > 0);
}

#[test]
fn find_shows_the_external_id_and_the_library_state() {
    each_version("radarr", |version, fake, home| {
        let run = home.run(&["movie", "find", "big buck bunny"]);
        let items = &run.json["items"];
        assert_eq!(
            [
                &items[0]["tmdb_id"],
                &items[0]["id"],
                &items[0]["in_library"],
                &items[0]["has_file"]
            ],
            [&json!(10378), &json!(1), &json!(true), &json!(false)],
            "{version}"
        );
        assert_eq!(
            [
                &items[1]["id"],
                &items[1]["in_library"],
                &items[1]["has_file"],
                &items[1]["year"]
            ],
            [&Value::Null, &json!(false), &Value::Null, &Value::Null]
        );
        let first = home
            .run(&["movie", "find", "big buck bunny", "--limit", "1"])
            .json;
        assert_eq!(
            (&first["total"], &first["truncated"]),
            (&json!(2), &json!(true))
        );
        let none = home.run(&["movie", "find", "zz & top?/../#é"]);
        assert_eq!((none.code, &none.json["total"]), (0, &json!(0)));
        assert_eq!(
            fake.seen().last().unwrap().query("term").unwrap(),
            "zz & top?/../#é"
        );
        assert_eq!(home.run(&["movie", "find", " "]).kind(), "usage");
    });
    each_version("sonarr", |version, _, home| {
        let run = home.run(&["show", "find", "pioneer one"]);
        let items = &run.json["items"];
        assert_eq!(
            [&items[0]["tvdb_id"], &items[0]["id"]],
            [&json!(170_551), &json!(1)],
            "{version}"
        );
        assert_eq!(items[1]["seasons"], json!(SEASONS_OF_NEW_SHOW));
        assert_eq!(
            [&items[1]["id"], &items[1]["monitored"]],
            [&Value::Null, &Value::Null]
        );
        assert_eq!(home.run(&["show", "find", "zzq"]).json["total"], 0);
        let text = home.run(&["show", "find", "pioneer one", "-o", "text"]).out;
        assert!(
            text.contains("tvdb=170551  in library, id=1  ended  Pioneer One (2010)\n"),
            "{text}"
        );
    });
}

#[test]
fn list_filters_by_title_and_counts_before_the_limit() {
    each_version("radarr", |version, _, home| {
        let all = home.run(&["movie", "list"]).json;
        assert_eq!(titles(&all), ["Big Buck Bunny", "Sintel"], "{version}");
        assert_eq!(all["items"][0]["profile"], "HD - 720p/1080p");
        assert_eq!(all["items"][0]["has_file"], false);
        assert_eq!(
            titles(&home.run(&["movie", "list", "SINT"]).json),
            ["Sintel"]
        );
        assert_eq!(home.run(&["movie", "list", "nothing"]).json["total"], 0);
        let cut = home.run(&["movie", "list", "--limit", "1"]).json;
        assert_eq!(
            (&cut["total"], &cut["truncated"]),
            (&json!(2), &json!(true))
        );
        let text = home
            .run(&["movie", "list", "--limit", "1", "-o", "text"])
            .out;
        assert_eq!(
            text,
            "id=1  no file  HD - 720p/1080p  Big Buck Bunny (2008)\n1 of 2. Add --limit for more\n"
        );
    });
    each_version("sonarr", |version, _, home| {
        let all = home.run(&["show", "list"]).json;
        let item = &all["items"][0];
        assert_eq!(
            [&item["episodes"], &item["episodes_with_file"]],
            [&json!(6), &json!(0)],
            "{version}"
        );
        assert_eq!(
            item["seasons"],
            json!([{"season": 1, "monitored": true, "episodes": 6, "episodes_with_file": 0}])
        );
    });
}

#[test]
fn a_hostile_title_stays_data() {
    let title = format!("A\n\u{1b}[2J\u{202e}\"'; $(rm) 🎬 {}", "x".repeat(300));
    let fake = Library::new("radarr", "latest")
        .with(|state| state.items[0]["title"] = title.clone().into())
        .start();
    let home = home(&[("radarr", &fake.url)]);
    assert_eq!(
        home.run(&["movie", "list", "🎬"]).json["items"][0]["title"],
        *title
    );
    let text = home.run(&["movie", "list", "🎬", "-o", "text"]).out;
    assert_eq!(text.lines().count(), 1);
    assert!(
        !text.contains(['\u{1b}', '\u{202e}']) && text.contains("$(rm) 🎬"),
        "{text:?}"
    );
}

#[test]
fn add_sends_the_lookup_with_the_choices() {
    each_version("radarr", |version, fake, home| {
        let run = home.run(&[
            "movie",
            "add",
            NEW_MOVIE,
            "--profile",
            "sd",
            "--root",
            "/data/movies/",
        ]);
        assert_eq!(
            (run.code, &run.json["changed"], &run.json["search_started"]),
            (0, &json!(true), &json!(true)),
            "{version}"
        );
        assert_eq!(
            [&run.json["id"], &run.json["profile"]],
            [&json!(44), &json!("SD")]
        );
        let seen = fake.seen();
        let sent: Vec<_> = seen
            .iter()
            .filter(|request| request.method == "POST")
            .collect();
        assert_eq!(sent.len(), 1, "the app searches by itself after an add");
        let body = sent[0].json();
        let mut expected = recorded_json("radarr", version, "movie-lookup.json")[1].clone();
        for (name, value) in [
            ("qualityProfileId", json!(2)),
            ("rootFolderPath", json!("/data/movies")),
            ("monitored", json!(true)),
            ("minimumAvailability", json!("released")),
            ("addOptions", json!({"searchForMovie": true})),
        ] {
            expected[name] = value;
        }
        assert_eq!(body, expected);
        let again = home.run(&["movie", "add", NEW_MOVIE, "--no-search"]).json;
        assert_eq!(
            [&again["changed"], &again["search_started"]],
            [&json!(false), &json!(false)]
        );
        assert_eq!(writes(fake).len(), 1);
    });
    each_version("sonarr", |version, fake, home| {
        let run = home.run(&[
            "show",
            "add",
            NEW_SHOW,
            "--profile",
            "2",
            "--monitor",
            "first-season",
            "--anime",
            "--no-search",
        ]);
        assert_eq!(
            (run.code, &run.json["changed"], &run.json["search_started"]),
            (0, &json!(true), &json!(false)),
            "{version}"
        );
        let seen = fake.seen();
        let body = seen
            .iter()
            .find(|request| request.method == "POST")
            .unwrap()
            .json();
        assert_eq!(
            body["addOptions"],
            json!({"monitor": "firstSeason", "searchForMissingEpisodes": false, "searchForCutoffUnmetEpisodes": false})
        );
        assert_eq!(
            [
                &body["tvdbId"],
                &body["seriesType"],
                &body["qualityProfileId"],
                &body["rootFolderPath"],
                &body["seasonFolder"],
                &body["monitored"]
            ],
            [
                &json!(71_547),
                &json!("anime"),
                &json!(2),
                &json!("/data/shows"),
                &json!(true),
                &json!(true)
            ]
        );
        assert_eq!(
            body["seasons"].as_array().unwrap().len(),
            SEASONS_OF_NEW_SHOW.len()
        );
    });
}

#[test]
fn every_monitor_choice_is_a_word_of_the_app() {
    for (choice, word, search) in [
        ("all", "all", true),
        ("future", "future", true),
        ("missing", "missing", true),
        ("last-season", "lastSeason", true),
        ("pilot", "pilot", true),
        ("none", "none", false),
    ] {
        let fake = Library::new("sonarr", "latest").start();
        let home = home(&[("sonarr", &fake.url)]);
        let run = home.run(&[
            "show",
            "add",
            NEW_SHOW,
            "--profile",
            "SD",
            "--monitor",
            choice,
        ]);
        assert_eq!(run.json["search_started"], search, "{choice}");
        let body = fake
            .seen()
            .iter()
            .find(|request| request.method == "POST")
            .unwrap()
            .json();
        assert_eq!(body["addOptions"]["monitor"], word);
        assert_eq!(body["addOptions"]["searchForMissingEpisodes"], search);
        assert_eq!(body["seriesType"], "standard");
    }
}

#[test]
fn a_choice_that_is_not_made_is_asked_for_and_nothing_is_sent() {
    for (app, command, id) in [("radarr", "movie", NEW_MOVIE), ("sonarr", "show", NEW_SHOW)] {
        each_version(app, |_, fake, home| {
            let run = home.run(&[command, "add", id]);
            assert_eq!((run.code, run.kind().as_str()), (11, "input_required"));
            assert!(
                run.hint().contains("Any (ID 1), SD (ID 2)"),
                "{}",
                run.hint()
            );
            for wrong in [
                &["--profile", "nope"][..],
                &["--profile", "9999"],
                &["--profile", "SD", "--root", "/data/not-a-root"],
            ] {
                let run = home.run(&[&[command, "add", id][..], wrong].concat());
                assert_eq!(run.kind(), "usage", "{wrong:?}");
            }
            assert_eq!(writes(fake), Vec::<String>::new());
        });
    }
    let fake = Library::new("radarr", "latest")
        .with(|state| {
            state
                .root_folders
                .push(json!({"path": "/b", "accessible": true}));
        })
        .start();
    let home = home(&[("radarr", &fake.url)]);
    let run = home.run(&["movie", "add", NEW_MOVIE, "--profile", "SD"]);
    assert_eq!(run.kind(), "input_required");
    assert!(
        run.hint().contains("--root with one of: /data/movies, /b"),
        "{}",
        run.hint()
    );
    assert_eq!(writes(&fake), Vec::<String>::new());

    home.write_config(&format!(
        "{}defaults = {{ profile = \"SD\", root_folder = \"/b\" }}\n",
        home.config_text()
    ));
    assert_eq!(
        home.run(&["movie", "add", NEW_MOVIE]).json["path"],
        "/b/new"
    );
}

#[test]
fn an_unknown_external_id_is_not_found() {
    each_version("radarr", |_, fake, home| {
        assert_eq!(
            home.run(&["movie", "add", "5", "--profile", "SD"]).kind(),
            "not_found"
        );
        assert_eq!(writes(fake).len(), 0);
    });
    each_version("sonarr", |_, fake, home| {
        assert_eq!(
            home.run(&["show", "add", "5", "--profile", "SD"]).kind(),
            "not_found"
        );
        assert_eq!(writes(fake).len(), 0);
    });
    assert_eq!(
        home(&[("radarr", "http://127.0.0.1:1")])
            .run(&["movie", "add", "tt12"])
            .kind(),
        "usage"
    );
}

#[test]
fn a_movie_that_is_there_is_only_searched_when_it_has_no_file() {
    each_version("radarr", |_, fake, home| {
        let run = home.run(&["movie", "add", "10378"]);
        assert_eq!(
            [
                &run.json["changed"],
                &run.json["search_started"],
                &run.json["id"]
            ],
            [&json!(false), &json!(true), &json!(1)]
        );
        assert_eq!(
            writes(fake),
            [r#"POST command {"movieIds":[1],"name":"MoviesSearch"}"#]
        );
        assert_eq!(
            home.run(&["movie", "add", "10378", "--no-search"]).json["search_started"],
            false
        );
        assert_eq!(writes(fake).len(), 1);
    });
    let fake = Library::new("radarr", "latest")
        .with(|state| state.items[0]["hasFile"] = true.into())
        .start();
    let run = home(&[("radarr", &fake.url)]).run(&["movie", "add", "10378"]);
    assert_eq!(
        [&run.json["has_file"], &run.json["search_started"]],
        [&json!(true), &json!(false)]
    );
    assert_eq!(writes(&fake), Vec::<String>::new());
    each_version("sonarr", |_, fake, home| {
        assert_eq!(home.run(&["show", "add", "170551"]).json["changed"], false);
        assert_eq!(writes(fake), Vec::<String>::new());
    });
}

/// The other agent adds the item between the look and the add of this one.
#[test]
fn two_agents_that_add_at_the_same_time_both_succeed() {
    for (app, command, item, id, field) in [
        ("radarr", "movie", "movie", NEW_MOVIE, "tmdbId"),
        ("sonarr", "show", "series", NEW_SHOW, "tvdbId"),
    ] {
        for is_conflict in [false, true] {
            let looks = AtomicUsize::new(0);
            let path = format!("/api/v3/{item}");
            let fake = Library::new(app, "latest")
                .with(|state| {
                    let mut other = state.items[0].clone();
                    other["id"] = 9.into();
                    other[field] = id.parse::<u32>().unwrap().into();
                    state.items.push(other);
                })
                .start_with(move |request| {
                    if request.path() != path {
                        return None;
                    }
                    match request.method.as_str() {
                        "GET" if looks.fetch_add(1, Ordering::SeqCst) == 0 => {
                            Some(Reply::json(&json!([])))
                        }
                        "POST" if is_conflict => {
                            Some(Reply::json(&json!({"message": "constraint failed"})).status(409))
                        }
                        _ => None,
                    }
                });
            let run = home(&[(app, &fake.url)]).run(&[
                command,
                "add",
                id,
                "--profile",
                "SD",
                "--no-search",
            ]);
            assert_eq!(
                (run.code, &run.json["changed"], &run.json["id"]),
                (0, &json!(false), &json!(9)),
                "{app}: {}",
                run.err
            );
            assert_eq!(writes(&fake).len(), 1);
        }
    }
}

#[test]
fn a_refusal_for_another_reason_keeps_the_words_of_the_app() {
    let fake = Library::new("radarr", "latest").start_with(|request| {
        (request.method == "POST").then(|| recorded("radarr", "latest", "add-bad-root.json"))
    });
    let run = home(&[("radarr", &fake.url)]).run(&["movie", "add", NEW_MOVIE, "--profile", "SD"]);
    assert_eq!(run.kind(), "rejected");
    assert!(
        run.error()["message"]
            .as_str()
            .unwrap()
            .contains("not-a-root"),
        "{}",
        run.err
    );
}

#[test]
fn a_change_without_an_answer_is_not_sent_again() {
    for (app, argv, path) in [
        (
            "radarr",
            &["movie", "add", NEW_MOVIE, "--profile", "SD"][..],
            "/api/v3/movie",
        ),
        ("radarr", &["movie", "search", "1"], "/api/v3/command"),
        (
            "sonarr",
            &["show", "add", NEW_SHOW, "--profile", "SD"],
            "/api/v3/series",
        ),
        ("sonarr", &["show", "search", "1"], "/api/v3/command"),
    ] {
        for reply in [Reply::dropped(), Reply::slow(), Reply::text(502, "")] {
            let fake = Library::new(app, "latest").start_with(move |request| {
                (request.method == "POST" && request.path() == path).then(|| reply.clone())
            });
            let run = home(&[(app, &fake.url)]).run(argv);
            assert_eq!(
                (run.code, run.kind().as_str()),
                (15, "unknown_outcome"),
                "{argv:?}"
            );
            assert!(
                run.hint().contains(&format!("--service {app}")),
                "{}",
                run.hint()
            );
            assert_eq!(writes(&fake).len(), 1);
        }
    }
}

#[test]
fn search_sends_the_right_command() {
    each_version("radarr", |version, fake, home| {
        let run = home.run(&["movie", "search", "2"]);
        assert_eq!(
            [&run.json["title"], &run.json["command_id"]],
            [
                &json!("Sintel"),
                &recorded_json("radarr", version, "command-search.json")["id"]
            ]
        );
        assert_eq!(
            writes(fake),
            [r#"POST command {"movieIds":[2],"name":"MoviesSearch"}"#]
        );
        assert_eq!(home.run(&["movie", "search", "999"]).kind(), "not_found");
        assert_eq!(writes(fake).len(), 1, "the app would accept an unknown ID");
    });
    each_version("sonarr", |_, fake, home| {
        for argv in [&["1"][..], &["1", "1"], &["1", "1", "3"]] {
            assert_eq!(
                home.run(&[&["show", "search"][..], argv].concat()).json["monitored"],
                true
            );
        }
        let expected = [
            r#"POST command {"name":"SeriesSearch","seriesId":1}"#,
            r#"POST command {"name":"SeasonSearch","seasonNumber":1,"seriesId":1}"#,
            r#"POST command {"episodeIds":[3],"name":"EpisodeSearch"}"#,
        ];
        assert_eq!(writes(fake), expected);
        for argv in [
            &["999"][..],
            &["1", "7"],
            &["1", "1", "99"],
            &["1", "7", "1"],
        ] {
            let run = home.run(&[&["show", "search"][..], argv].concat());
            assert_eq!(run.kind(), "not_found", "{argv:?}");
        }
        assert_eq!(writes(fake).len(), 3);
    });
}

fn with_specials() -> Library {
    Library::new("sonarr", "latest").with(|state| {
        state.items[0]["monitored"] = false.into();
        let seasons = state.items[0]["seasons"].as_array_mut().unwrap();
        seasons.push(json!({"seasonNumber": 0, "monitored": false}));
        let special = |id: u32, number: u32, monitored: bool| {
            json!({"id": id, "seriesId": 1, "seasonNumber": 0, "episodeNumber": number, "monitored": monitored})
        };
        state.episodes.extend([special(50, 1, false), special(51, 2, true), special(52, 3, false)]);
    })
}

#[test]
fn a_search_for_something_unmonitored_says_so() {
    let fake = with_specials().start();
    let home = home(&[("sonarr", &fake.url)]);
    assert_eq!(
        home.run(&["show", "search", "1", "0"]).json["monitored"],
        false
    );
    let text = home.run(&["show", "search", "1", "0", "-o", "text"]).out;
    assert!(text.contains("! It is not monitored"), "{text}");
}

#[test]
fn monitor_changes_one_season_once() {
    let fake = with_specials().start();
    let home = home(&[("sonarr", &fake.url)]);
    let run = home.run(&["show", "monitor", "1", "0"]);
    assert_eq!(
        [
            &run.json["changed"],
            &run.json["episodes"],
            &run.json["problem"]
        ],
        [&json!(true), &json!(3), &Value::Null]
    );
    let puts: Vec<_> = fake
        .seen()
        .into_iter()
        .filter(|request| request.method == "PUT")
        .collect();
    assert_eq!(puts.len(), 2);
    assert_eq!(puts[0].path(), "/api/v3/series/1");
    let mut expected = recorded_json("sonarr", "latest", "series-list.json")[0].clone();
    expected["seasons"]
        .as_array_mut()
        .unwrap()
        .push(json!({"seasonNumber": 0, "monitored": true}));
    assert_eq!(
        puts[0].json(),
        expected,
        "everything else goes back as it came"
    );
    assert_eq!(
        puts[1].line(),
        r#"PUT /api/v3/episode/monitor {"episodeIds":[50,52],"monitored":true}"#
    );

    assert_eq!(
        home.run(&["show", "monitor", "1", "0"]).json["changed"],
        false
    );
    assert_eq!(home.run(&["show", "monitor", "1", "9"]).kind(), "not_found");
    assert_eq!(writes(&fake).len(), 2);
}

#[test]
fn a_season_without_its_episodes_is_partial() {
    let refuse = |path: &'static str| {
        with_specials().start_with(move |request| {
            (request.method == "PUT" && request.path().ends_with(path)).then(Reply::html)
        })
    };
    let fake = refuse("episode/monitor");
    let run = home(&[("sonarr", &fake.url)]).run(&["show", "monitor", "1", "0"]);
    assert_eq!((run.code, &run.json["changed"]), (12, &json!(true)));
    assert_eq!(run.json["problem"]["kind"], "bad_response");
    let fake = refuse("series/1");
    let run = home(&[("sonarr", &fake.url)]).run(&["show", "monitor", "1", "0"]);
    assert_eq!(
        (run.kind().as_str(), run.out.as_str()),
        ("bad_response", "")
    );
    assert_eq!(writes(&fake).len(), 1, "the episodes are not touched");
}
