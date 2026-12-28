//! `releases` and `grab`: the refs, the files behind them, and what never leaves.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};
use support::library::{Library, VERSIONS, home, recorded, recorded_json, writes};
use support::{Clock, FakeApp, Home, Input, Reply, Run};

const START: &str = "2026-06-15T12:00:00Z";
const MOVIE: (&str, &[&str]) = ("radarr", &["movie", "releases", "1"]);
const EPISODE: (&str, &[&str]) = ("sonarr", &["show", "releases", "1", "1", "1"]);

fn cache(home: &Home) -> PathBuf {
    home.directory.path().join("home/.cache/mediactl/releases")
}

fn files(home: &Home) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(cache(home))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn at(home: &Home, clock: &Clock, argv: &[&str]) -> Run {
    let input = Input {
        clock: Some(clock),
        ..Input::default()
    };
    home.run_with(argv, input)
}

fn first_ref(run: &Run) -> String {
    run.json["items"][0]["ref"].as_str().unwrap().to_owned()
}

#[test]
fn releases_lists_accepted_ones_first_and_no_link() {
    for version in VERSIONS {
        for (app, argv) in [MOVIE, EPISODE] {
            let fake = Library::new(app, version).start();
            let home = home(&[(app, &fake.url)]);
            let run = home.run(argv);
            let items = run.json["items"].as_array().unwrap();
            assert_eq!((run.code, items.len()), (0, 8), "{app} {version}");
            let order: Vec<(bool, u64)> = items
                .iter()
                .map(|item| {
                    (
                        item["accepted"] != true,
                        u64::MAX - item["seeders"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert!(order.is_sorted(), "{order:?}");
            for item in items {
                assert_eq!(item["accepted"] == true, item["rejection"].is_null());
            }
            for link in ["http", "magnet", "apikey", "guid"] {
                assert!(!run.out.contains(link), "{link}: {}", run.out);
            }
            assert!(run.err.contains("Asking all indexers"), "{}", run.err);
            assert_eq!(run.json["expires_at"], "2026-06-15T12:30:00Z");
            assert_eq!(writes(&fake), Vec::<String>::new());
        }
    }
}

#[test]
fn show_releases_asks_for_a_season_or_an_episode() {
    let fake = Library::new("sonarr", "latest")
        .with(|state| {
            let release = |number: u32, extra: Value| {
                let mut release = state.releases[0].clone();
                release["guid"] = number.to_string().into();
                release.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                release
            };
            state.releases = vec![
                release(1, json!({"fullSeason": true, "mappedSeasonNumber": 0, "mappedEpisodeNumbers": [], "episodeNumbers": []})),
                release(2, json!({"mappedEpisodeNumbers": [1, 2]})),
                // Anime: the title counts through all seasons, the app maps it.
                release(3, json!({"seasonNumber": 0, "episodeNumbers": [], "absoluteEpisodeNumbers": [27], "mappedSeasonNumber": 2, "mappedEpisodeNumbers": [3]})),
                release(4, json!({"mappedSeasonNumber": null, "mappedEpisodeNumbers": null, "seasonNumber": 5, "episodeNumbers": [6], "seeders": null})),
            ];
        })
        .start();
    let home = home(&[("sonarr", &fake.url)]);
    let run = home.run(&["show", "releases", "1", "1"]);
    let found: Vec<Value> = run.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| json!([item["season"], item["episodes"], item["full_season"]]))
        .collect();
    assert_eq!(
        found,
        [
            json!([0, [], true]),
            json!([1, [1, 2], false]),
            json!([2, [3], false]),
            json!([5, [6], false])
        ]
    );
    let last = fake.seen().last().unwrap().target.clone();
    assert_eq!(last, "/api/v3/release?seriesId=1&seasonNumber=1");
    home.run(&["show", "releases", "1", "1", "2"]);
    assert_eq!(
        fake.seen().last().unwrap().target,
        "/api/v3/release?episodeId=2"
    );
    for argv in [&["9", "1"][..], &["1", "9"], &["1", "1", "9"]] {
        let run = home.run(&[&["show", "releases"][..], argv].concat());
        assert_eq!(run.kind(), "not_found", "{argv:?}");
    }
    assert_eq!(
        home.run(&["show", "releases", "1"]).kind(),
        "usage",
        "a season is needed"
    );
}

#[test]
fn a_slow_search_is_waited_for_and_an_empty_one_is_no_error() {
    let fake = Library::new("radarr", "latest").start_with(|request| {
        // Longer than the time limit of the service.
        let answer = Box::new(Reply::json(&json!([])));
        (request.path() == "/api/v3/release")
            .then(|| Reply::Slow(Duration::from_millis(1500), answer))
    });
    let home = home(&[("radarr", &fake.url)]);
    let run = home.run(MOVIE.1);
    assert_eq!((run.code, &run.json["total"]), (0, &json!(0)));
    assert!(
        home.run(&[MOVIE.1, &["-o", "text"]].concat())
            .out
            .contains("No releases found")
    );
}

#[test]
fn a_record_holds_what_grab_needs_and_is_private() {
    let fake = Library::new("radarr", "latest").start();
    let home = home(&[("radarr", &fake.url)]);
    let run = home.run(&["movie", "releases", "1", "--limit", "2"]);
    assert_eq!(
        (&run.json["total"], &run.json["truncated"]),
        (&json!(8), &json!(true))
    );
    assert_eq!(files(&home).len(), 2, "only what was shown is stored");
    let name = first_ref(&run);
    let path = cache(&home).join(format!("{name}.json"));
    let mode = |path: &PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&path), mode(&cache(&home))), (0o600, 0o700));
    let record: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    let releases = recorded_json("radarr", "latest", "releases.json");
    let mut releases = releases.as_array().unwrap().iter();
    let release = releases
        .find(|release| release["title"] == run.json["items"][0]["title"])
        .unwrap();
    assert_eq!(
        record,
        json!({
            "ref": name, "service": "radarr", "indexer_id": 1, "guid": release["guid"],
            "title": release["title"], "expires_at": "2026-06-15T12:30:00Z"
        })
    );
    assert_eq!(first_ref(&home.run(MOVIE.1)), name, "a ref is stable");
}

#[test]
fn grab_sends_exactly_the_release_of_the_ref() {
    for version in VERSIONS {
        for ((app, argv), command) in [(MOVIE, "movie"), (EPISODE, "show")] {
            let fake = Library::new(app, version).start();
            let home = home(&[(app, &fake.url)]);
            let found = home.run(argv);
            for (item, position) in found.json["items"].as_array().unwrap().iter().zip(1..) {
                let run = home.run(&[command, "grab", item["ref"].as_str().unwrap()]);
                assert_eq!(
                    (run.code, &run.json["changed"]),
                    (0, &json!(true)),
                    "{}",
                    run.err
                );
                assert_eq!(run.json["title"], item["title"]);
                assert_eq!(writes(&fake).len(), position);
                let body = fake.seen().last().unwrap().json();
                assert_eq!(body.as_object().unwrap().len(), 2);
                let releases = recorded_json(app, version, "releases.json");
                let sent = releases
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|release| release["guid"] == body["guid"])
                    .unwrap();
                assert_eq!(
                    (&sent["indexerId"], &sent["title"]),
                    (&body["indexerId"], &item["title"])
                );
                assert_eq!(sent["indexer"], item["indexer"]);
            }
        }
    }
}

#[test]
fn a_ref_ends_after_30_minutes_and_its_file_goes() {
    let fake = Library::new("radarr", "latest").start();
    let home = home(&[("radarr", &fake.url)]);
    let clock = Clock::at(START);
    let old = first_ref(&at(&home, &clock, MOVIE.1));
    clock.set("2026-06-15T12:29:59Z");
    assert_eq!(at(&home, &clock, &["movie", "grab", &old]).code, 0);
    clock.set("2026-06-15T12:30:00Z");
    let run = at(&home, &clock, &["movie", "grab", &old]);
    assert_eq!(run.kind(), "not_found");
    assert!(run.hint().contains("releases"), "{}", run.hint());
    assert_eq!(writes(&fake).len(), 1);

    // Something that is not a record of mediactl stays, a half-written one goes.
    fs::write(cache(&home).join("notes.txt"), "mine").unwrap();
    fs::write(cache(&home).join(".0123456789ab.json.1.0.tmp"), "half").unwrap();
    clock.set("2099-01-01T00:00:00Z");
    let new = at(&home, &clock, &["movie", "releases", "1", "--limit", "1"]);
    assert_eq!(
        files(&home),
        [format!("{}.json", first_ref(&new)), "notes.txt".to_owned()]
    );
}

#[test]
fn only_a_ref_that_fits_its_record_is_used() {
    let fake = Library::new("radarr", "latest").start();
    let home = home(&[("radarr", &fake.url)]);
    let name = first_ref(&home.run(MOVIE.1));
    let before = fake.connections();
    for wrong in [
        "1",
        "../../../../x",
        "0123456789AB",
        "0123456789abc",
        &format!("{name}.json"),
        &format!("./{name}"),
    ] {
        assert_eq!(
            home.run(&["movie", "grab", wrong]).kind(),
            "usage",
            "{wrong}"
        );
    }
    assert_eq!(
        home.run(&["movie", "grab", "0123456789ab"]).kind(),
        "not_found"
    );
    let path = cache(&home).join(format!("{name}.json"));
    let good = fs::read_to_string(&path).unwrap();
    for (from, to) in [
        ("H264-SLOW\"", "H264-DEAD\""),
        ("\"indexer_id\":1", "\"indexer_id\":2"),
        ("\"ref\":\"", "\"ref\":\"0"),
        ("\"expires_at\":\"", "\"expires_at\":\"soon "),
        ("{", "{\"more\":1,"),
        ("{", ""),
    ] {
        // Both the GUID and the title end like this.
        let changed = if from.starts_with("H264") {
            good.replace(from, to)
        } else {
            good.replacen(from, to, 1)
        };
        assert_ne!(changed, good);
        fs::write(&path, changed).unwrap();
        assert_eq!(
            home.run(&["movie", "grab", &name]).kind(),
            "not_found",
            "{from}"
        );
    }
    fs::write(&path, &good).unwrap();
    support::home::set_mode(&path, 0o644);
    assert_eq!(
        home.run(&["movie", "grab", &name]).kind(),
        "insecure_config"
    );
    assert_eq!(fake.connections(), before, "nothing was sent");
}

#[test]
fn a_ref_knows_its_service() {
    let fakes = ["radarr", "radarr", "sonarr"].map(|app| Library::new(app, "latest").start());
    let home = home(&[
        ("radarr", &fakes[0].url),
        ("radarr-4k", &fakes[1].url),
        ("sonarr", &fakes[2].url),
    ]);
    let found = |name: &str| first_ref(&home.run(&["movie", "releases", "1", "--service", name]));
    let (normal, large) = (found("radarr"), found("radarr-4k"));
    assert_ne!(normal, large);
    assert_eq!(
        home.run(&["movie", "grab", &large, "--service", "radarr"])
            .kind(),
        "usage"
    );
    assert_eq!(
        home.run(&["show", "grab", &large]).kind(),
        "usage",
        "a movie is not for Sonarr"
    );
    assert_eq!(
        home.run(&["movie", "grab", &large]).json["service"],
        "radarr-4k"
    );
    let sent = fakes.each_ref().map(|fake| writes(fake).len());
    assert_eq!(sent, [0, 1, 0]);
}

/// Runs a grab that the app answers with `reply`.
fn grab_with(reply: Reply) -> (FakeApp, Run) {
    let fake = Library::new("radarr", "latest")
        .start_with(move |request| (request.method == "POST").then(|| reply.clone()));
    let home = home(&[("radarr", &fake.url)]);
    let name = first_ref(&home.run(MOVIE.1));
    let run = home.run(&["movie", "grab", &name]);
    (fake, run)
}

#[test]
fn a_grab_without_an_answer_is_not_sent_again() {
    for reply in [Reply::dropped(), Reply::slow(), Reply::text(504, "")] {
        let (fake, run) = grab_with(reply);
        assert_eq!((run.code, run.kind().as_str()), (15, "unknown_outcome"));
        assert!(
            run.hint().contains("mediactl queue --service radarr"),
            "{}",
            run.hint()
        );
        assert_eq!(writes(&fake).len(), 1);
    }
}

#[test]
fn a_refused_grab_keeps_the_words_of_the_app_but_no_link() {
    for version in VERSIONS {
        let refusal = match version {
            "oldest" => "invalid or corrupt torrent file",
            _ => "unrecognized info",
        };
        for (name, kind, words) in [
            (
                "grab-not-in-cache.json",
                "not_found",
                "does not know this release any more",
            ),
            (
                "grab-client-down.json",
                "rejected",
                "Resource temporarily unavailable",
            ),
            (
                "grab-link-is-html.json",
                "rejected",
                "Invalid torrent file specified",
            ),
            ("grab-client-refuses.json", "rejected", refusal),
        ] {
            let (fake, run) = grab_with(recorded("radarr", version, name));
            assert_eq!(run.kind(), kind, "{name}");
            assert!(run.err.contains(words), "{}", run.err);
            assert!(!run.err.contains("NzbDrone"), "no stack trace: {}", run.err);
            assert_eq!(writes(&fake).len(), 1);
        }
    }
    for reply in [Reply::html().status(500), Reply::text(500, "")] {
        let (_, run) = grab_with(reply);
        assert_eq!(run.kind(), "bad_response", "nobody knows what happened");
    }
    let (_, run) = grab_with(
        Reply::json(&json!({"message": "Failed [http://t.example/dl/pass-in-the-path/1.torrent]"}))
            .status(500),
    );
    assert!(
        run.err.contains("http://t.example/...") && !run.err.contains("pass-in-the-path"),
        "{}",
        run.err
    );
    let (_, run) = grab_with(Reply::html());
    assert_eq!(
        run.kind(),
        "bad_response",
        "the page of a login proxy is no success"
    );
}

#[test]
fn a_link_in_a_title_or_a_reason_is_cut() {
    let fake = Library::new("radarr", "latest")
        .with(|state| {
            state.releases.truncate(1);
            state.releases[0]["title"] = "Movie http://t.example/pass-in-title/x".into();
            state.releases[0]["rejections"] =
                json!(["See\nhttp://t.example/pass-in-reason", "Second"]);
        })
        .start();
    let home = home(&[("radarr", &fake.url)]);
    let run = home.run(MOVIE.1);
    assert_eq!(run.json["items"][0]["title"], "Movie http://t.example/...");
    assert_eq!(
        run.json["items"][0]["rejection"],
        "See http://t.example/..."
    );
    let text = home.run(&[MOVIE.1, &["-o", "text"]].concat()).out;
    assert_eq!(text.lines().count(), 1);
    let grabbed = home.run(&["movie", "grab", &first_ref(&run)]).out;
    assert!(!format!("{}{text}{grabbed}", run.out).contains("pass-in"));
}

#[test]
fn a_negative_count_does_not_hide_the_releases() {
    for (app, argv) in [MOVIE, EPISODE] {
        let fake = Library::new(app, "latest")
            .with(|state| {
                state.releases.truncate(2);
                // An indexer that reports fewer peers than seeders.
                for name in ["leechers", "seeders", "size"] {
                    state.releases[0][name] = (-3).into();
                }
            })
            .start();
        let run = home(&[(app, &fake.url)]).run(argv);
        assert_eq!(
            (run.code, &run.json["total"]),
            (0, &json!(2)),
            "{}",
            run.err
        );
        let items = run.json["items"].as_array().unwrap();
        let unknown = items.iter().filter(|item| {
            ["leechers", "seeders", "size_bytes"]
                .iter()
                .all(|name| item[*name].is_null())
        });
        assert_eq!(unknown.count(), 1);
    }
}
