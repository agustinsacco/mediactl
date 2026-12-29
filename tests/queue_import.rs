//! `queue import`, and the wait of `queue retry`: nothing is imported by a guess, and only what the app shows is told.

mod support;

use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Value, json};
use support::library::{Library, home, queue_id, writes};
use support::{Clock, FakeApp, Home, Input, Reply, Run};

const PACK: &str = "/downloads/Pack";

/// A file as Radarr gives it. `movie` is its ID, and 0 stands for an unknown movie.
fn film(id: u32, movie: u32, other: &Value) -> Value {
    let target = (movie > 0).then(|| {
        json!({"id": movie, "tmdbId": movie, "title": format!("Film {movie}"), "year": 2020, "monitored": true, "hasFile": false})
    });
    let mut file = json!({
        "id": id, "path": format!("{PACK}/{id}.mkv"), "relativePath": format!("{id}.mkv"), "folderName": "Pack",
        "name": format!("{id}"), "size": 1_500_000_000, "movie": target, "releaseGroup": "GRP", "indexerFlags": 1,
        "quality": {"quality": {"id": 7, "name": "Bluray-1080p"}, "revision": {"version": 1}},
        "languages": [{"id": 1, "name": "English"}], "rejections": []
    });
    for (name, value) in other.as_object().unwrap() {
        file[name] = value.clone();
    }
    file
}

/// The app while it has one finished download, with the ID 5.
struct App {
    name: &'static str,
    item: Value,
    files: Value,
    /// The status of the import after it was started.
    status: &'static str,
    /// What the history has after the import, on top of an old import of the first file.
    imported: Vec<Value>,
}

impl App {
    fn radarr(files: &[Value]) -> Self {
        Self {
            name: "radarr",
            item: json!({"id": 5, "movieId": 1, "title": "Pack", "protocol": "torrent", "downloadId": "ABC",
                "status": "completed", "trackedDownloadState": "importBlocked", "trackedDownloadStatus": "warning",
                "size": 100, "sizeleft": 0}),
            files: json!(files),
            status: "completed",
            imported: Vec::new(),
        }
    }

    fn start(self) -> (FakeApp, Home) {
        let was_started = AtomicBool::new(false);
        let event = |id: usize, path: &str| {
            json!({"id": id, "movieId": 1, "seriesId": 1, "date": "2026-06-15T12:00:00Z",
                "eventType": "downloadFolderImported", "data": {"droppedPath": path}})
        };
        let old = event(1, &format!("{PACK}/1.mkv"));
        let new: Vec<Value> = self
            .imported
            .iter()
            .enumerate()
            .map(|(place, path)| event(place + 2, path.as_str().unwrap()))
            .collect();
        let name = self.name;
        let fake = Library::new(name, "latest")
            .with(|state| state.queue = vec![self.item.clone()])
            .start_with(move |request| {
                let path = request.path().trim_start_matches("/api/v3/");
                if request.method == "POST" {
                    was_started.store(true, Ordering::SeqCst);
                    return None;
                }
                match path {
                    "manualimport" => {
                        assert_eq!(request.query("downloadId").as_deref(), Some("ABC"));
                        assert_eq!(
                            request.query("filterExistingFiles").as_deref(),
                            Some("false")
                        );
                        Some(Reply::json(&self.files))
                    }
                    _ if path.starts_with("command/") => {
                        Some(Reply::json(&json!({"id": 1, "status": self.status})))
                    }
                    "history/movie" | "history/series" | "history" => {
                        let mut events = vec![old.clone()];
                        if was_started.load(Ordering::SeqCst) {
                            events.extend(new.clone());
                        }
                        Some(Reply::json(&if path == "history" {
                            json!({ "records": events })
                        } else {
                            json!(events)
                        }))
                    }
                    _ => None,
                }
            });
        let home = home(&[(name, &fake.url)]);
        (fake, home)
    }
}

fn refusals(run: &Run) -> Vec<Vec<String>> {
    let files = run.json["files"].as_array().unwrap().iter();
    files
        .map(|file| {
            let refusals = file["refusals"].as_array().unwrap().iter();
            refusals
                .map(|text| text.as_str().unwrap().to_owned())
                .collect()
        })
        .collect()
}

#[test]
fn without_yes_there_is_a_preview_and_nothing_is_sent() {
    let sample = json!({"rejections": [{"reason": "Sample", "type": "permanent"}]});
    let files = [film(1, 1, &json!({})), film(2, 2, &sample)];
    let (fake, home) = App::radarr(&files).start();
    let run = home.run(&["queue", "import", "5"]);
    assert_eq!((run.code, run.kind().as_str()), (11, "input_required"));
    assert_eq!(
        (&run.json["changed"], &run.json["command_id"]),
        (&json!(false), &Value::Null)
    );
    assert_eq!(
        run.json["files"][0],
        json!({"id": 1, "name": "1.mkv", "size_bytes": 1_500_000_000, "media_id": 1, "media_title": "Film 1",
            "season": null, "episodes": [], "quality": "Bluray-1080p", "languages": ["English"], "rejections": [],
            "replaces_file": false, "selected": true, "refusals": [], "imported": null})
    );
    assert_eq!(run.json["files"][1]["rejections"], json!(["Sample"]));
    let text = home.run(&["queue", "import", "5", "--file", "1", "-o", "text"]);
    assert!(
        text.out.starts_with(
            "file=1  1.mkv\n  -> Film 1 (id=1)\n  quality=Bluray-1080p  languages=English  size=1.5GB  selected=true\n"
        ),
        "{}",
        text.out
    );
    assert!(text.err.contains("then add --yes"), "{}", text.err);
    assert_eq!(writes(&fake), Vec::<String>::new());
}

#[test]
fn a_movie_is_imported_with_the_exact_request() {
    for (protocol, mode) in [("torrent", "copy"), ("usenet", "auto"), ("unknown", "copy")] {
        let mut app = App::radarr(&[film(1, 7, &json!({}))]);
        app.item["protocol"] = protocol.into();
        let (fake, home) = app.start();
        let run = home.run(&["queue", "import", "5", "--yes"]);
        assert_eq!(run.code, 0, "{}", run.err);
        let sent = fake.seen().last().unwrap().json();
        assert_eq!(
            sent,
            json!({"name": "ManualImport", "importMode": mode, "files": [{
                "path": "/downloads/Pack/1.mkv", "folderName": "Pack", "movieId": 7, "downloadId": "ABC",
                "quality": {"quality": {"id": 7, "name": "Bluray-1080p"}, "revision": {"version": 1}},
                "languages": [{"id": 1, "name": "English"}], "releaseGroup": "GRP", "indexerFlags": 1
            }]})
        );
        // It was only started.
        assert_eq!(
            [&run.json["changed"], &run.json["files"][0]["imported"]],
            [&Value::Null, &Value::Null]
        );
        assert!(run.json["command_id"].is_u64());
        assert_eq!(writes(&fake).len(), 1);
    }
}

fn episodes(id: u32, numbers: &[u32], has_file: bool) -> Value {
    let list: Vec<Value> = numbers
        .iter()
        .map(|number| json!({"id": number + 100, "seasonNumber": 2, "episodeNumber": number, "hasFile": has_file}))
        .collect();
    let mut file = film(id, 0, &json!({"releaseType": "singleEpisode"}));
    file["series"] = json!({"id": 3, "title": "Show"});
    file["seasonNumber"] = 2.into();
    file["episodes"] = list.into();
    file
}

fn sonarr(files: &[Value]) -> App {
    let mut app = App::radarr(files);
    app.name = "sonarr";
    app.item["seriesId"] = 3.into();
    app.item["episodeId"] = 101.into();
    app
}

#[test]
fn episodes_are_imported_with_the_exact_request() {
    let (fake, home) = sonarr(&[episodes(1, &[1, 2], false), episodes(2, &[3], false)]).start();
    let run = home.run(&["queue", "import", "5", "--yes"]);
    assert_eq!(run.code, 0, "{}", run.err);
    let sent = fake.seen().last().unwrap().json();
    assert_eq!(
        sent["files"][0],
        json!({
            "path": "/downloads/Pack/1.mkv", "folderName": "Pack", "seriesId": 3, "episodeIds": [101, 102],
            "downloadId": "ABC", "quality": {"quality": {"id": 7, "name": "Bluray-1080p"}, "revision": {"version": 1}},
            "languages": [{"id": 1, "name": "English"}], "releaseGroup": "GRP", "indexerFlags": 1,
            "releaseType": "singleEpisode"
        })
    );
    assert_eq!(sent["files"][1]["episodeIds"], json!([103]));
    assert_eq!(
        [
            &run.json["files"][0]["season"],
            &run.json["files"][0]["episodes"]
        ],
        [&json!(2), &json!([1, 2])]
    );
    let text = home.run(&["queue", "import", "5", "-o", "text"]).out;
    assert!(text.contains("  -> Show (id=3) S02E01E02\n"), "{text}");
}

#[test]
fn a_doubtful_import_is_refused_until_the_right_file_is_named() {
    let with_file = json!({"movie": {"id": 1, "tmdbId": 1, "title": "Film 1", "monitored": true, "hasFile": true}});
    let not_told = json!({"movie": {"id": 1, "tmdbId": 1, "title": "Film 1", "monitored": true}});
    let rejected = json!({"rejections": [{"reason": "Sample"}]});
    let none = json!({});
    for (files, reasons) in [
        // The pack of two movies: both files go to the first one.
        (
            [film(1, 1, &none), film(2, 1, &none)],
            ["file 2 has the same target", "file 1 has the same target"],
        ),
        (
            [film(1, 1, &with_file), film(2, 2, &none)],
            ["it would replace a file", ""],
        ),
        (
            [film(1, 1, &not_told), film(2, 2, &none)],
            ["it is not known whether it replaces a file", ""],
        ),
        (
            [film(1, 1, &none), film(2, 0, &none)],
            ["", "the app does not know what it is"],
        ),
        (
            [film(1, 1, &rejected), film(2, 2, &none)],
            ["the app rejects it", ""],
        ),
    ] {
        let (fake, home) = App::radarr(&files).start();
        for (argv, code) in [
            (&["queue", "import", "5"][..], 11),
            (&["queue", "import", "5", "--yes"], 9),
        ] {
            let run = home.run(argv);
            let expected = reasons.map(|reason| {
                let reason = (!reason.is_empty()).then(|| reason.to_owned());
                reason.into_iter().collect::<Vec<String>>()
            });
            assert_eq!((run.code, refusals(&run)), (code, expected.to_vec()));
            assert!(run.hint().contains("--file <id>"), "{}", run.hint());
        }
        assert_eq!(writes(&fake), Vec::<String>::new());

        let run = home.run(&["queue", "import", "5", "--file", "1", "--yes"]);
        assert_eq!(run.code, 0, "{}", run.err);
        let sent = fake.seen().last().unwrap().json();
        assert_eq!(sent["files"].as_array().unwrap().len(), 1);
        assert_eq!(sent["files"][0]["path"], "/downloads/Pack/1.mkv");
        assert_eq!(run.json["files"][1]["selected"], false);
    }
}

#[test]
fn naming_files_forces_no_wrong_target() {
    let none = json!({});
    let files = [film(1, 1, &none), film(2, 1, &none), film(3, 0, &none)];
    let (fake, home) = App::radarr(&files).start();
    for (named, code) in [
        (&["--file", "1", "--file", "2"][..], 9),
        (&["--file", "3"], 9),
        (&["--file", "4"], 7),
    ] {
        let run = home.run(&[&["queue", "import", "5", "--yes"], named].concat());
        assert_eq!(run.code, code, "{named:?}");
    }
    let both = [episodes(1, &[1, 2], false), episodes(2, &[2], false)];
    let (other, home) = sonarr(&both).start();
    let run = home.run(&["queue", "import", "5", "--yes"]);
    assert_eq!(run.code, 9, "both files have episode 2");
    assert_eq!(writes(&fake).len() + writes(&other).len(), 0);
}

#[test]
fn only_a_finished_download_can_be_imported() {
    for (change, kind) in [
        (json!({"status": "downloading", "sizeleft": 1}), "conflict"),
        (json!({"trackedDownloadState": "importing"}), "conflict"),
        (json!({"downloadId": null}), "conflict"),
        (json!({"id": 6}), "not_found"),
    ] {
        let mut app = App::radarr(&[film(1, 1, &json!({}))]);
        for (name, value) in change.as_object().unwrap() {
            app.item[name] = value.clone();
        }
        let (fake, home) = app.start();
        let run = home.run(&["queue", "import", "5", "--yes"]);
        assert_eq!(run.kind(), kind, "{change}");
        assert_eq!(writes(&fake), Vec::<String>::new());
    }
    let (_fake, home) = App::radarr(&[]).start();
    assert_eq!(
        home.run(&["queue", "import", "5", "--yes"]).kind(),
        "not_found",
        "the app sees no file"
    );
}

#[test]
fn an_import_is_told_only_when_the_history_has_it() {
    let path = |id: u32| json!(format!("{PACK}/{id}.mkv"));
    for (status, seen, code, imported, changed) in [
        (
            "completed",
            vec![path(1), path(2)],
            0,
            [json!(true), json!(true)],
            json!(true),
        ),
        (
            "completed",
            vec![path(1)],
            12,
            [json!(true), json!(false)],
            json!(true),
        ),
        (
            "completed",
            vec![],
            8,
            [json!(false), json!(false)],
            json!(false),
        ),
        (
            "failed",
            vec![],
            8,
            [json!(false), json!(false)],
            json!(false),
        ),
        (
            "started",
            vec![],
            15,
            [Value::Null, Value::Null],
            Value::Null,
        ),
        (
            "started",
            vec![path(2)],
            12,
            [Value::Null, json!(true)],
            json!(true),
        ),
    ] {
        for is_pack in [true, false] {
            let mut app = if is_pack {
                App::radarr(&[film(1, 1, &json!({})), film(2, 2, &json!({}))])
            } else {
                sonarr(&[episodes(1, &[1], false), episodes(2, &[2], false)])
            };
            app.status = status;
            app.imported.clone_from(&seen);
            let (fake, home) = app.start();
            let clock = Clock::at("2026-06-15T12:00:00Z").with_pauses(1000);
            let input = Input {
                clock: Some(&clock),
                ..Input::default()
            };
            let run = home.run_with(&["queue", "import", "5", "--yes", "--wait"], input);
            assert_eq!(run.code, code, "{status}: {}", run.err);
            assert_eq!(
                [
                    &run.json["files"][0]["imported"],
                    &run.json["files"][1]["imported"]
                ],
                [&imported[0], &imported[1]],
                "{status}"
            );
            assert_eq!(run.json["changed"], changed);
            assert_eq!(writes(&fake).len(), 1);
            if status == "started" {
                assert_eq!(clock.now().to_string(), "2026-06-15T12:05:00Z");
                assert!(run.hint().contains("mediactl history --service"));
            }
        }
    }
}

#[test]
fn an_import_without_an_answer_is_not_known() {
    let queue = App::radarr(&[]).item;
    let files = json!([film(1, 1, &json!({}))]);
    let fake = Library::new("radarr", "latest")
        .with(|state| state.queue = vec![queue])
        .start_with(move |request| match request.method.as_str() {
            "POST" => Some(Reply::dropped()),
            _ => request
                .path()
                .ends_with("manualimport")
                .then(|| Reply::json(&files)),
        });
    let run = home(&[("radarr", &fake.url)]).run(&["queue", "import", "5", "--yes"]);
    assert_eq!(run.kind(), "unknown_outcome");
    assert_eq!(writes(&fake).len(), 1, "a write is never sent again");
}

/// `queue retry --wait` of the stalled movie, whose search ends like this.
fn retry(status: &'static str, events: Value) -> (Run, FakeApp, Clock) {
    let stalled = queue_id("radarr", "latest", "STALLED");
    let was_started = AtomicBool::new(false);
    let fake = Library::new("radarr", "latest").start_with(move |request| {
        let path = request.path().trim_start_matches("/api/v3/");
        if request.method == "POST" {
            was_started.store(true, Ordering::SeqCst);
        }
        if path.starts_with("command/") {
            return Some(Reply::json(
                &json!({"status": status, "exception": "Boom: no indexer\n  at x.cs"}),
            ));
        }
        (path == "history/movie").then(|| {
            assert_eq!(request.query("movieId").as_deref(), Some("3"));
            // An earlier grab of the same movie is no replacement.
            let old = json!({"id": 9, "movieId": 3, "date": "2026-06-15T12:00:00Z", "eventType": "grabbed",
                "sourceTitle": "Old", "downloadId": "OLD"});
            let mut all = vec![old];
            if was_started.load(Ordering::SeqCst) {
                all.extend(events.as_array().unwrap().clone());
            }
            Reply::json(&json!(all))
        })
    });
    let clock = Clock::at("2026-06-15T12:00:00Z").with_pauses(1000);
    let input = Input {
        clock: Some(&clock),
        ..Input::default()
    };
    let run =
        home(&[("radarr", &fake.url)]).run_with(&["queue", "retry", &stalled, "--wait"], input);
    (run, fake, clock)
}

#[test]
fn retry_with_wait_shows_the_new_release() {
    let event = |id: u32, kind: &str| {
        json!({"id": id, "movieId": 3, "date": "2026-06-15T12:00:00Z", "eventType": kind, "sourceTitle": "Film.New",
            "downloadId": "NEW", "quality": {"quality": {"name": "WEBDL-1080p"}}, "data": {"indexer": "Lab"}})
    };
    let grabbed = json!([event(10, "downloadFailed"), event(11, "grabbed")]);
    for (status, events, code, result, releases) in [
        ("completed", grabbed.clone(), 0, "grabbed", 1),
        ("started", grabbed, 0, "grabbed", 1),
        (
            "completed",
            json!([event(10, "downloadFailed")]),
            0,
            "nothing_found",
            0,
        ),
        ("started", json!([]), 12, "unknown", 0),
        ("failed", json!([]), 12, "failed", 0),
    ] {
        let (run, fake, clock) = retry(status, events);
        assert_eq!(
            (run.code, &run.json["search_result"]),
            (code, &json!(result)),
            "{status}: {}",
            run.err
        );
        assert_eq!(run.json["new_releases"].as_array().unwrap().len(), releases);
        if releases == 1 {
            assert_eq!(
                run.json["new_releases"][0],
                json!({"title": "Film.New", "quality": "WEBDL-1080p", "indexer": "Lab"})
            );
        }
        if result == "unknown" {
            assert_eq!(clock.now().to_string(), "2026-06-15T12:05:00Z");
            assert_eq!(run.json["problem"]["kind"], "unknown_outcome");
            assert!(
                run.hint()
                    .contains("mediactl history --service radarr --type grabbed")
            );
        }
        if result == "failed" {
            let message = run.json["problem"]["message"].as_str().unwrap();
            assert!(message.ends_with("Boom: no indexer"), "{message}");
        }
        assert_eq!(writes(&fake).len(), 2, "one removal and one search");
    }
}

#[test]
fn retry_without_wait_does_not_look_at_the_search() {
    let stalled = queue_id("radarr", "latest", "STALLED");
    let fake = Library::new("radarr", "latest").start();
    let run = home(&[("radarr", &fake.url)]).run(&["queue", "retry", &stalled]);
    assert_eq!(
        (
            run.code,
            &run.json["search_result"],
            &run.json["new_releases"]
        ),
        (0, &Value::Null, &Value::Null)
    );
    let seen = fake.lines();
    assert!(
        !seen
            .iter()
            .any(|line| line.contains("history") || line.contains("GET /api/v3/command"))
    );
}

#[test]
fn a_history_that_can_not_be_read_stops_the_retry_before_it_changes_anything() {
    let stalled = queue_id("radarr", "latest", "STALLED");
    let fake = Library::new("radarr", "latest").start_with(|request| {
        request
            .path()
            .contains("history")
            .then(|| Reply::text(500, ""))
    });
    let run = home(&[("radarr", &fake.url)]).run(&["queue", "retry", &stalled, "--wait"]);
    assert_eq!(run.kind(), "bad_response");
    assert_eq!(writes(&fake), Vec::<String>::new());
}
