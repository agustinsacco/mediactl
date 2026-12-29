//! `encode status|pause|resume|errors|job` against an old and a new Tdarr.

mod support;

use std::fs;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use mediactl::commands::encode::failed_since;
use mediactl::core::files::FileLock;
use serde_json::{Value, json};
use support::apps::{PLEX_TOKEN, TDARR_KEY};
use support::spaced::{SPACED_SECRET, around_the_cut, assert_no_part};
use support::tdarr::{FILE, FakeTdarr, NODE, OTHER_NODE, fixture};
use support::{Clock, FakeApp, Home, Input, Reply, Run};

const VERSIONS: [&str; 2] = ["oldest", "latest"];
/// The recordings are from this day.
const NOW: &str = "2026-12-28T00:00:00Z";
const BROKEN: &str = "/media/tdarr/broken.mkv";

fn config(url: &str) -> String {
    format!("[services.tdarr]\nurl = \"{url}\"\napi_key = \"{TDARR_KEY}\"\ntimeout_seconds = 1\n")
}

fn home(tdarr: &FakeTdarr) -> Home {
    Home::with_config(&config(&tdarr.app.url))
}

fn run(home: &Home, argv: &[&str]) -> Run {
    let clock = Clock::at(NOW);
    let input = Input {
        clock: Some(&clock),
        ..Input::default()
    };
    home.run_with(argv, input)
}

fn unused_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// The footprint and the job of the recorded failure.
fn failed_job(version: &str) -> (String, String) {
    let reports = fixture("tdarr", version, "reports-of-file.json");
    let parts: Vec<&str> = reports[0].as_str().unwrap().split("()").collect();
    (parts[0].to_owned(), parts[3].to_owned())
}

/// The ID that `encode errors` shows for it. An old Tdarr has no list of jobs.
fn job_id(version: &str) -> String {
    let (footprint, job) = failed_job(version);
    match version {
        "oldest" => format!("{footprint}/{job}"),
        _ => job,
    }
}

/// How many failed jobs the recording has: cancelled jobs of a flow count too.
fn failed_jobs(version: &str) -> usize {
    let jobs = fixture("tdarr", version, "jobs-db.json");
    let is_failed = |job: &&Value| job["status"] == "Transcode error";
    jobs.as_array().unwrap().iter().filter(is_failed).count()
}

#[test]
fn status_shows_nodes_libraries_and_failures() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let result = run(&home(&tdarr), &["encode", "status"]);
        assert_eq!(result.code, 0, "{}", result.err);
        let data = &result.json;
        assert_eq!(data["global_pause"], false);
        let nodes = data["nodes"].as_array().unwrap();
        assert_eq!(
            (&nodes[0]["node"], &nodes[1]["node"]),
            (&json!(NODE), &json!(OTHER_NODE))
        );
        let worker = &nodes[0]["workers"][0];
        assert_eq!(
            (&worker["file"], &worker["type"]),
            (&json!(FILE), &json!("transcodecpu"))
        );
        assert!(
            (worker["progress"].as_f64().unwrap() - 0.0004).abs() < 1e-9,
            "0.04 percent"
        );
        let library = &data["libraries"][0];
        assert_ne!(library["library"], library["id"]);
        // The numbers of an old Tdarr can be behind its files.
        let errors = if version == "oldest" { 2 } else { 1 };
        assert_eq!(
            (
                &library["files"],
                &library["transcoded"],
                &library["errors"]
            ),
            (&json!(3), &json!(1), &json!(errors))
        );
        // 132497 bytes became some 33000. Both versions encoded the same file.
        let saved = library["saved_bytes"].as_i64().unwrap();
        assert!((99_000..100_000).contains(&saved), "{version}: {saved}");
        assert_eq!(data["saved_bytes"], library["saved_bytes"]);
        assert_eq!(data["guard"]["hold"], Value::Null);
        // An old Tdarr has no list of jobs.
        let failed = failed_jobs(version);
        assert_eq!(
            (
                &data["failed_total"],
                data["failed"].as_array().unwrap().len()
            ),
            (&json!(failed), failed.min(5))
        );
        assert_eq!(tdarr.changes(), Vec::<String>::new());
    }
}

#[test]
fn space_saved_can_be_negative() {
    let tdarr = FakeTdarr::new("oldest");
    tdarr.state().statistics[0]["pies"][1][4] = json!(-1.5);
    let result = run(&home(&tdarr), &["encode", "status"]);
    assert_eq!(
        result.json["libraries"][0]["saved_bytes"],
        -1_610_612_736_i64
    );
    let text = run(&home(&tdarr), &["encode", "status", "-o", "text"]).out;
    assert!(
        text.contains("saved=-1.6GB") && text.contains("saved in total: -1.6GB"),
        "{text}"
    );
}

#[test]
fn an_empty_tdarr_is_shown_as_empty() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        {
            let mut state = tdarr.state();
            state.nodes = json!({});
            state.libraries = json!([]);
            state.files.clear();
            state.jobs.clear();
        }
        let home = home(&tdarr);
        let status = run(&home, &["encode", "status"]).json;
        assert_eq!(
            (
                &status["nodes"],
                &status["libraries"],
                &status["saved_bytes"]
            ),
            (&json!([]), &json!([]), &json!(0))
        );
        assert_eq!(
            run(&home, &["encode", "status", "-o", "text"]).out,
            "no nodes are connected\n"
        );
        let errors = run(&home, &["encode", "errors"]);
        assert_eq!(
            errors.json,
            json!({"items": [], "total": 0, "truncated": false})
        );
        // There is no node to pause, but the global switch still works.
        assert_eq!(run(&home, &["encode", "pause"]).json["changed"], true);
        assert_eq!(tdarr.changes().len(), 1);
    }
}

#[test]
fn pause_and_resume_send_exactly_what_is_needed() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let home = home(&tdarr);
        let id = tdarr.node_id();
        let global = |value: bool| {
            format!(
                "POST /api/v2/cruddb {{\"data\":{{\"collection\":\"SettingsGlobalJSONDB\",\"docID\":\"globalsettings\",\"mode\":\"update\",\"obj\":{{\"pauseAllNodes\":{value}}}}}}}"
            )
        };
        let node = |id: &str, value: bool| {
            format!(
                "POST /api/v2/update-node {{\"data\":{{\"nodeID\":\"{id}\",\"nodeUpdates\":{{\"nodePaused\":{value}}}}}}}"
            )
        };
        let paused = run(&home, &["encode", "pause"]);
        assert_eq!((paused.code, &paused.json["changed"]), (0, &json!(true)));
        assert_eq!(
            tdarr.changes(),
            [global(true), node(&id, true), node("other-id", true)]
        );
        assert_eq!(
            paused.json["nodes"][0],
            json!({"node": NODE, "id": id, "paused": true, "changed": true, "problem": null})
        );

        let again = run(&home, &["encode", "pause"]);
        assert_eq!(
            (&again.json["changed"], tdarr.changes().len()),
            (&json!(false), 3)
        );

        let resumed = run(&home, &["encode", "resume"]);
        assert_eq!(resumed.json["global_pause"], false);
        assert_eq!(
            tdarr.changes()[3..],
            [global(false), node(&id, false), node("other-id", false)]
        );
    }
}

#[test]
fn a_node_that_refuses_makes_the_result_partial() {
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().broken = vec![("update-node", Reply::text(400, "no"))];
    let result = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!((result.code, result.kind().as_str()), (12, "partial"));
    assert_eq!(result.json["changed"], true);
    for node in result.json["nodes"].as_array().unwrap() {
        assert_eq!(
            (&node["paused"], &node["problem"]["kind"]),
            (&json!(false), &json!("rejected"))
        );
    }
}

fn node<'r>(run: &'r Run, name: &str) -> &'r Value {
    let nodes = run.json["nodes"].as_array();
    let nodes = nodes.unwrap_or_else(|| panic!("no result: {}", run.err));
    nodes.iter().find(|node| node["node"] == name).unwrap()
}

/// Tdarr says "OK" to everything, also to a node that is not there.
#[test]
fn pause_and_resume_show_what_tdarr_has_and_not_what_they_asked_for() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let home = home(&tdarr);
        tdarr.state().is_deaf = true;
        let paused = run(&home, &["encode", "pause"]);
        assert_eq!((paused.code, paused.kind().as_str()), (12, "partial"));
        assert_eq!(paused.json["global_pause"], true);
        for name in [NODE, OTHER_NODE] {
            let node = node(&paused, name);
            assert_eq!(
                (&node["paused"], &node["changed"], &node["problem"]["kind"]),
                (&json!(false), &json!(false), &json!("bad_response")),
                "{version} {node}"
            );
        }
        tdarr.state().is_deaf = false;
        assert_eq!(run(&home, &["encode", "pause"]).code, 0);
        tdarr.state().is_deaf = true;
        let resumed = run(&home, &["encode", "resume"]);
        assert_eq!(resumed.code, 12);
        assert_eq!(resumed.json["global_pause"], false);
        assert_eq!(node(&resumed, NODE)["paused"], true);
    }
}

#[test]
fn a_node_that_changed_without_an_answer_is_shown_as_changed() {
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().lost = vec![("update-node", Reply::text(502, ""))];
    let paused = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!(paused.code, 0, "{}", paused.err);
    let node = node(&paused, NODE);
    assert_eq!(
        (&node["paused"], &node["changed"], &node["problem"]),
        (&json!(true), &json!(true), &Value::Null)
    );
}

#[test]
fn a_node_that_nobody_can_look_at_after_the_change_is_not_known() {
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().nodes_after_change = Some(Reply::text(500, ""));
    let paused = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!((paused.code, paused.kind().as_str()), (12, "partial"));
    assert_eq!(
        (&paused.json["changed"], &paused.json["global_pause"]),
        (&json!(true), &json!(true)),
        "the switch can be read"
    );
    let node = node(&paused, NODE);
    assert_eq!(
        (&node["paused"], &node["changed"], &node["problem"]["kind"]),
        (&Value::Null, &Value::Null, &json!("unknown_outcome"))
    );

    // The switch was on already, so nothing is known to have changed.
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().settings["pauseAllNodes"] = true.into();
    tdarr.state().nodes_after_change = Some(Reply::text(500, ""));
    let paused = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!(paused.kind(), "unknown_outcome");
    assert!(
        paused
            .hint()
            .contains("mediactl encode status --service tdarr"),
        "{}",
        paused.hint()
    );
}

/// Seen on a real Tdarr: a node has another ID after its machine restarted.
#[test]
fn a_node_that_comes_back_with_another_id_during_the_command_is_looked_at() {
    let tdarr = FakeTdarr::new("latest");
    let mut nodes = tdarr.state().nodes.clone();
    let node_now = nodes.as_object_mut().unwrap().remove(&tdarr.node_id());
    nodes["new-id"] = node_now.unwrap();
    tdarr.state().nodes_after_change = Some(Reply::json(&nodes));
    let paused = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!(paused.code, 12);
    let node = node(&paused, NODE);
    assert_eq!(
        (&node["id"], &node["paused"], &node["changed"]),
        (&json!("new-id"), &json!(false), &json!(false))
    );
    assert_eq!(node["problem"]["kind"], "bad_response");
}

#[test]
fn a_node_that_connects_during_the_command_is_shown() {
    let tdarr = FakeTdarr::new("latest");
    let mut nodes = tdarr.state().nodes.clone();
    for node in nodes.as_object_mut().unwrap().values_mut() {
        node["nodePaused"] = true.into();
    }
    nodes["late-id"] = json!({"nodeName": "late-node", "nodePaused": false, "workers": {}});
    tdarr.state().nodes_after_change = Some(Reply::json(&nodes));
    let paused = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!(paused.code, 12);
    let late = node(&paused, "late-node");
    assert_eq!(
        (&late["paused"], &late["changed"], &late["problem"]["kind"]),
        (&json!(false), &json!(false), &json!("bad_response"))
    );
    assert_eq!(node(&paused, NODE)["problem"], Value::Null);
}

#[test]
fn a_switch_that_stays_as_it_was_is_a_failure() {
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().is_switch_deaf = true;
    let paused = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!((paused.code, &paused.json["changed"]), (12, &json!(true)));
    assert_eq!(paused.json["global_pause"], false);
}

#[test]
fn an_entry_of_an_unknown_node_is_not_a_node() {
    let tdarr = FakeTdarr::new("oldest");
    tdarr.state().nodes["no-such-node"] = json!({"nodePaused": true});
    let home = home(&tdarr);
    assert_eq!(
        run(&home, &["encode", "status"]).json["nodes"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        run(&home, &["status"]).service("tdarr")["facts"]["nodes"],
        2
    );
    run(&home, &["encode", "pause"]);
    assert!(
        !tdarr
            .changes()
            .iter()
            .any(|line| line.contains("no-such-node"))
    );
}

/// Every command reads the nodes in the same way, and one entry that is not as expected hides no other node.
#[test]
fn a_node_with_an_odd_entry_is_shown_as_not_known_everywhere() {
    for version in VERSIONS {
        for (odd, is_known) in [
            (json!({"nodeName": "odd-node", "workers": {}}), false),
            (
                json!({"nodeName": "odd-node", "nodePaused": "yes", "workers": {}}),
                false,
            ),
            (
                json!({"nodeName": "odd-node", "nodePaused": true, "workers": 5}),
                true,
            ),
        ] {
            let tdarr = FakeTdarr::new(version);
            tdarr.state().nodes["odd-id"] = odd.clone();
            let home = home(&tdarr);
            let status = run(&home, &["status"]);
            let service = status.service("tdarr");
            assert_eq!(service["problem"], Value::Null, "{version} {odd}");
            assert_eq!(service["facts"]["nodes"], 3);
            let (paused_nodes, paused) = if is_known {
                (json!(["odd-node"]), json!(true))
            } else {
                (json!([]), Value::Null)
            };
            assert_eq!(service["facts"]["paused_nodes"], paused_nodes, "{odd}");
            // Its pause or its workers can't be read.
            let warnings = service["warnings"].as_array().unwrap();
            assert_eq!(warnings.len(), 1, "{service}");
            assert!(warnings[0].as_str().unwrap().contains("odd-node"));
            assert_eq!(run(&home, &["doctor"]).service("tdarr")["ok"], true);

            let encode = run(&home, &["encode", "status"]);
            assert_eq!(encode.code, 0, "{}", encode.err);
            let nodes = encode.json["nodes"].as_array().unwrap();
            let shown: Vec<_> = nodes
                .iter()
                .map(|node| (node["node"].as_str().unwrap(), &node["paused"]))
                .collect();
            assert_eq!(
                shown,
                [
                    (NODE, &json!(false)),
                    ("odd-node", &paused),
                    (OTHER_NODE, &json!(false))
                ]
            );
        }
    }
}

/// Workers that can't be read. The last one has a job, but nobody can tell which.
fn odd_workers() -> [Value; 3] {
    [
        json!({"file": "/media/a.mkv", "percentage": "half"}),
        json!(5),
        json!({"file": "/media/a.mkv", "job": {"jobId": 7, "type": "transcode"}}),
    ]
}

#[test]
fn an_odd_worker_is_counted_and_hides_nothing_else() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let id = tdarr.node_id();
        let home = home(&tdarr);
        let workers = |unread: u64| {
            let encode = run(&home, &["encode", "status"]).json;
            let nodes = encode["nodes"].as_array().unwrap();
            for node in nodes {
                let expected = if node["id"] == id { unread } else { 0 };
                assert_eq!(node["unread_workers"], expected, "{version} {node}");
            }
            let node = nodes.iter().find(|node| node["id"] == id).unwrap();
            assert_eq!(node["paused"], true, "{version}");
            node["workers"].clone()
        };
        let text = || run(&home, &["encode", "status", "-o", "text"]).out;
        let status = || run(&home, &["status"]).service("tdarr").clone();
        let warning = |words: &str| json!([format!("The node {NODE} has {words}")]);

        tdarr.state().nodes[&id]["nodePaused"] = true.into();
        let before = workers(0);
        let facts = status()["facts"].clone();
        assert_eq!(facts["paused_nodes"], json!([NODE]));
        assert_eq!(status()["warnings"], json!([]));
        assert_ne!(before, json!([]), "{version}");
        assert!(!text().contains("can't be read"));

        for (number, odd) in odd_workers().into_iter().enumerate() {
            tdarr.state().nodes[&id]["workers"][format!("odd-{number}")] = odd;
        }
        assert_eq!(workers(3), before, "{version}");
        assert!(text().contains("\n  ! 3 workers that can't be read\n"));
        assert_eq!(status()["facts"], facts, "{version}");
        assert_eq!(
            status()["warnings"],
            warning("3 workers that can't be read. Their jobs are missing here")
        );

        // No list of workers at all: nobody knows how many there are, but it is not "none".
        tdarr.state().nodes[&id]["workers"] = json!(5);
        assert_eq!(workers(1), json!([]));
        assert_eq!(
            status()["warnings"],
            warning("1 worker that can't be read. Its job is missing here")
        );
    }
}

#[test]
fn a_worker_without_a_file_and_a_job_is_not_active() {
    let tdarr = FakeTdarr::new("latest");
    let id = tdarr.node_id();
    tdarr.state().nodes[&id]["workers"]["idle"] = json!({"idle": true, "job": {}, "file": ""});
    let home = home(&tdarr);
    let status = run(&home, &["status"]);
    assert_eq!(status.service("tdarr")["facts"]["active_jobs"], 2);
}

#[test]
fn errors_name_the_cause_from_the_report() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let result = run(&home(&tdarr), &["encode", "errors"]);
        assert_eq!(
            (result.code, &result.json["total"]),
            (0, &json!(failed_jobs(version).max(1))),
            "{version}"
        );
        let item = &result.json["items"][0];
        assert_eq!(item["id"], job_id(version));
        assert_eq!(item["file"], BROKEN);
        assert_eq!(item["file_in_error"], true);
        assert_eq!(item["cause"], "encoder not available on this node");
        assert_eq!(item["problem"], Value::Null);
    }
}

#[test]
fn errors_shows_files_in_error_first_and_keeps_to_the_time_and_the_limit() {
    let tdarr = FakeTdarr::new("latest");
    {
        let mut state = tdarr.state();
        state.jobs.retain(|job| job["file"] == BROKEN);
        let failed = state.jobs[0].clone();
        // Newer jobs than the recorded one, whose files are fine by now, and one from long ago.
        for (name, start) in [
            ("one", 1_798_412_900_000_i64),
            ("two", 1_798_412_950_000),
            ("old", 1_700_000_000_000),
        ] {
            let mut job = failed.clone();
            job["_id"] = name.into();
            job["job"]["jobId"] = name.into();
            job["file"] = format!("/m/{name}.mkv").into();
            job["start"] = start.into();
            state.jobs.push(job);
        }
        let mut check = failed;
        check["_id"] = "check".into();
        check["job"]["jobId"] = "check".into();
        check["job"]["type"] = "healthcheck".into();
        // Tdarr's filter looks for a part of the text.
        check["status"] = "Healthcheck error".into();
        state.jobs.push(check);
    }
    let home = home(&tdarr);
    let ids = |argv: &[&str]| -> Vec<String> {
        let items = run(&home, argv).json["items"].clone();
        items
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        ids(&["encode", "errors"]),
        [job_id("latest").as_str(), "two", "one", "check"]
    );
    let all = run(&home, &["encode", "errors", "--since", "2020-01-01"]).json;
    assert_eq!(all["total"], 5);
    assert_eq!(
        all["items"][3]["file_in_error"],
        Value::Null,
        "a health check says nothing about the encode"
    );
    // The reports of these jobs are gone, and that is no failure of the command.
    assert_eq!(
        (&all["items"][1]["cause"], &all["items"][1]["problem"]),
        (&Value::Null, &Value::Null)
    );

    let (footprint, job) = failed_job("latest");
    let some = run(&home, &["encode", "errors", "--limit", "1"]).json;
    assert_eq!(
        (
            some["items"].as_array().unwrap().len(),
            &some["total"],
            &some["truncated"]
        ),
        (1, &json!(4), &json!(true))
    );
    assert_eq!(
        ids(&["encode", "errors", "--since", "10m"]),
        [format!("{footprint}/{job}")],
        "only the file that is still in error"
    );
    assert_eq!(
        run(&home, &["encode", "errors", "--since", "soon"]).kind(),
        "usage"
    );
}

#[test]
fn the_text_of_errors_says_when_the_list_is_cut() {
    let tdarr = FakeTdarr::new("latest");
    {
        let mut state = tdarr.state();
        let failed = state.jobs.iter().find(|job| job["file"] == BROKEN);
        let failed = failed.unwrap().clone();
        state.jobs = vec![failed; 3];
    }
    let home = home(&tdarr);
    let text = |limit: &str| {
        let argv = ["encode", "errors", "--limit", limit, "--output", "text"];
        run(&home, &argv).out
    };
    let cut = text("2");
    assert!(
        cut.trim_end().ends_with("\n2 of 3. Add --limit for more"),
        "{cut}"
    );
    assert!(!text("3").contains("--limit"));
}

#[test]
fn a_failed_encode_is_queued_again_by_its_id_or_its_file() {
    for version in VERSIONS {
        for is_file in [true, false] {
            let tdarr = FakeTdarr::new(version);
            let home = home(&tdarr);
            let listed = run(&home, &["encode", "errors"]).json["items"][0].clone();
            let item = listed[if is_file { "file" } else { "id" }]
                .as_str()
                .unwrap();
            let result = run(&home, &["encode", "retry", item]);
            assert_eq!(result.code, 0, "{version} {item}: {}", result.err);
            assert_eq!(
                result.json,
                json!({
                    "changed": true,
                    "file": BROKEN,
                    "status_before": "Transcode error",
                    "status": "Queued",
                    "staged_item_removed": false,
                })
            );
            assert_eq!(tdarr.changes().len(), 1);
            assert_eq!(tdarr.file_status(BROKEN), "Queued");
            // It is not in error any more.
            assert_eq!(run(&home, &["encode", "retry", BROKEN]).kind(), "conflict");
            assert_eq!(tdarr.changes().len(), 1);
        }
    }
}

/// Seen in the lab: the footprint `-rnhBb9Ng`.
#[test]
fn an_id_can_start_with_a_hyphen() {
    let tdarr = FakeTdarr::new("oldest");
    let home = home(&tdarr);
    let id = "-rnhBb9Ng/qlz6eLtZjmn";
    for argv in [
        &["encode", "job", id][..],
        &["encode", "job", id, "--full"],
        &["encode", "job", "--full", id],
        &["encode", "retry", id],
        &["encode", "retry", "--service", "tdarr", id],
    ] {
        let result = run(&home, argv);
        assert_eq!(result.kind(), "not_found", "{argv:?}: {}", result.err);
    }
    for argv in [
        &["encode", "job", "--ful", id][..],
        &["encode", "retry", id, "--nope"],
    ] {
        assert_eq!(run(&home, argv).kind(), "usage", "{argv:?}");
    }

    // The whole way, with the footprint of the lab.
    let report = tdarr.state().reports[0].clone();
    let (footprint, job) = failed_job("oldest");
    for file in &mut tdarr.state().files {
        if file["_id"] == BROKEN {
            file["footprintId"] = "-rnhBb9Ng".into();
        }
    }
    tdarr.state().reports = vec![report.replacen(&footprint, "-rnhBb9Ng", 1)];
    let listed = run(&home, &["encode", "errors"]).json["items"][0]["id"].clone();
    assert_eq!(listed, format!("-rnhBb9Ng/{job}"));
    let result = run(&home, &["encode", "retry", listed.as_str().unwrap()]);
    assert_eq!((result.code, &result.json["file"]), (0, &json!(BROKEN)));
}

#[test]
fn an_old_staged_item_is_removed_before_the_file_is_queued() {
    for status in ["transcodeError", "transcodeCancelled"] {
        let tdarr = FakeTdarr::new("latest");
        let mut old = tdarr.state().staged[0].clone();
        old["_id"] = BROKEN.into();
        old["originalLibraryFile"]["_id"] = BROKEN.into();
        old["status"] = status.into();
        tdarr.state().staged.push(old);
        let result = run(&home(&tdarr), &["encode", "retry", BROKEN]);
        assert_eq!(result.json["staged_item_removed"], true, "{}", result.err);
        let changes = tdarr.changes();
        assert_eq!(changes.len(), 2);
        assert!(changes[0].contains("/transcode-user-verdict"));
        assert!(changes[1].contains("/cruddb"));
        assert_eq!(tdarr.state().staged.len(), 1, "the other item stays");
    }
}

#[test]
fn a_retry_that_makes_no_sense_changes_nothing() {
    type Prepare = fn(&FakeTdarr);
    let cases: [(&str, &str, Prepare, &str); 8] = [
        ("unknown job", "no-such-job", |_| {}, "not_found"),
        ("unknown report", "no/such-job", |_| {}, "not_found"),
        ("unknown file", "/media/tdarr/no.mkv", |_| {}, "not_found"),
        ("not in error", FILE, |_| {}, "conflict"),
        (
            "a worker has it",
            FILE,
            |tdarr| {
                for file in &mut tdarr.state().files {
                    file["TranscodeDecisionMaker"] = "Transcode error".into();
                }
                tdarr.state().staged.clear();
            },
            "conflict",
        ),
        (
            "it is staged",
            BROKEN,
            |tdarr| {
                let mut item = tdarr.state().staged[0].clone();
                item["originalLibraryFile"]["_id"] = BROKEN.into();
                tdarr.state().staged.push(item);
            },
            "conflict",
        ),
        (
            "not in the library",
            BROKEN,
            |tdarr| tdarr.state().away.push(BROKEN.to_owned()),
            "not_found",
        ),
        (
            "nobody knows whether it is in the library",
            BROKEN,
            |tdarr| {
                tdarr.state().broken = vec![("scan-individual-file", Reply::json(&json!({})))];
            },
            "bad_response",
        ),
    ];
    for version in VERSIONS {
        for (name, item, prepare, kind) in &cases {
            let tdarr = FakeTdarr::new(version);
            prepare(&tdarr);
            let result = run(&home(&tdarr), &["encode", "retry", item]);
            assert_eq!(result.kind(), *kind, "{version} {name}: {}", result.err);
            assert_eq!(result.out, "", "{name}");
            assert_eq!(tdarr.changes(), Vec::<String>::new(), "{version} {name}");
        }
    }
    // A health check has a job too.
    let tdarr = FakeTdarr::new("latest");
    for job in &mut tdarr.state().jobs {
        job["job"]["type"] = "healthcheck".into();
    }
    let result = run(&home(&tdarr), &["encode", "retry", &job_id("latest")]);
    assert_eq!(result.kind(), "conflict");
    assert!(result.err.contains("health check"), "{}", result.err);
}

#[test]
fn a_retry_without_a_clear_answer_is_an_unknown_outcome() {
    let tdarr = FakeTdarr::new("latest");
    let mut old = tdarr.state().staged[0].clone();
    old["originalLibraryFile"]["_id"] = BROKEN.into();
    old["status"] = "transcodeError".into();
    tdarr.state().staged = vec![old];
    tdarr.state().lost = vec![("transcode-user-verdict", Reply::dropped())];
    let result = run(&home(&tdarr), &["encode", "retry", BROKEN]);
    assert_eq!(result.kind(), "unknown_outcome", "{}", result.err);
    assert_eq!(tdarr.changes().len(), 1, "nothing is sent after it");
}

#[test]
fn a_file_still_in_error_is_listed_whatever_its_age() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let home = home(&tdarr);
        // The recorded failure is some hours old.
        let result = run(&home, &["encode", "errors", "--since", "1m"]).json;
        assert_eq!(result["total"], 1, "{version}");
        let item = &result["items"][0];
        assert_eq!(
            (&item["file"], &item["file_in_error"]),
            (&json!(BROKEN), &json!(true))
        );
        assert_eq!(item["cause"], "encoder not available on this node");
        let id = item["id"].as_str().unwrap();
        assert_eq!(run(&home, &["encode", "job", id]).code, 0, "{id}");

        // The report of all errors asks for what is new.
        home.with_runtime(|runtime| {
            let service = runtime.config().unwrap().services().next().unwrap();
            let since = |time: &str| {
                let since: Timestamp = time.parse().unwrap();
                failed_since(runtime, service, since, usize::MAX).unwrap().1
            };
            let all = failed_jobs(version).max(1);
            assert_eq!((since("2026-12-27T00:00:00Z"), since(NOW)), (all, 0));
        });
    }
}

#[test]
fn a_newer_health_check_does_not_hide_the_failed_transcode() {
    let tdarr = FakeTdarr::new("oldest");
    let transcode = tdarr.state().reports[0].clone();
    let mut parts: Vec<&str> = transcode.split("()").collect();
    parts[2..].copy_from_slice(&["healthcheck", "a-check", "1798419999999.txt"]);
    let check = parts.join("()");
    tdarr.state().reports.push(check);
    let item = run(&home(&tdarr), &["encode", "errors"]).json["items"][0].clone();
    assert_eq!(item["id"], job_id("oldest"));
    assert_eq!(item["cause"], "encoder not available on this node");
}

#[test]
fn the_job_of_a_worker_can_be_shown_once_it_has_a_report() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let report = tdarr.state().reports[0].clone();
        let parts: Vec<&str> = report.split("()").collect();
        let id = tdarr.node_id();
        for worker in tdarr.state().nodes[&id]["workers"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            worker["job"]["footprintId"] = parts[0].into();
            worker["job"]["jobId"] = parts[3].into();
            worker["job"]["fileId"] = report.as_str().into();
        }
        let home = home(&tdarr);
        let status = run(&home, &["encode", "status"]).json;
        let job = status["nodes"][0]["workers"][0]["job"].as_str().unwrap();
        let shown = run(&home, &["encode", "job", job]);
        assert_eq!(shown.code, 0, "{version} {job}: {}", shown.err);
    }
}

#[test]
fn the_schema_says_that_the_guard_takes_no_service() {
    let schema = run(&Home::new(), &["schema"]).json;
    let commands = schema["commands"].as_array().unwrap();
    for command in commands {
        let name = command["name"].as_str().unwrap();
        if name.starts_with("encode ") {
            let args = command["args"].as_array().unwrap();
            let takes_service = args.iter().any(|arg| arg["name"] == "--service");
            assert_eq!(takes_service, !command["scope"].is_null(), "{name}");
        }
    }
}

#[test]
fn a_file_that_an_old_table_still_lists_is_not_in_error() {
    let tdarr = FakeTdarr::new("oldest");
    for file in &mut tdarr.state().files {
        if file["_id"] == FILE {
            file["TranscodeDecisionMaker"] = "Not required".into();
            file["isStale"] = true.into();
        }
    }
    let result = run(&home(&tdarr), &["encode", "errors"]).json;
    assert_eq!(result["total"], 1);
    assert_eq!(result["items"][0]["file"], BROKEN);
}

#[test]
fn more_failed_jobs_than_one_page_are_all_counted() {
    let tdarr = FakeTdarr::new("latest");
    {
        let mut state = tdarr.state();
        let failed = state
            .jobs
            .iter()
            .find(|job| job["status"] == "Transcode error")
            .unwrap()
            .clone();
        state.jobs = vec![failed; 1500];
    }
    let result = run(&home(&tdarr), &["encode", "errors", "--limit", "1"]).json;
    assert_eq!(
        (&result["total"], &result["truncated"]),
        (&json!(1500), &json!(true))
    );
}

#[test]
fn a_report_that_cannot_be_read_is_a_problem_of_its_item() {
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().broken = vec![("read-job-file", Reply::text(500, "broken"))];
    let result = run(&home(&tdarr), &["encode", "errors"]);
    let item = &result.json["items"][0];
    assert_eq!(
        (result.code, &item["cause"], &item["problem"]["kind"]),
        (0, &Value::Null, &json!("bad_response"))
    );
}

#[test]
fn the_causes_of_the_user_come_first() {
    let tdarr = FakeTdarr::new("latest");
    let home = Home::with_config(&format!(
        "{}\n[[encode.causes]]\nmatch = \"lab_missing_[a-z]+\"\ncause = \"the lab encoder is missing\"\n",
        config(&tdarr.app.url)
    ));
    let item = run(&home, &["encode", "errors"]).json["items"][0].clone();
    assert_eq!(item["cause"], "the lab encoder is missing");
}

#[test]
fn a_short_report_shows_no_part_of_a_secret_with_spaces() {
    let tdarr = FakeTdarr::new("latest");
    let home = Home::with_config(&format!(
        "{}headers = {{ X-Proxy = \"{SPACED_SECRET}\" }}\n",
        config(&tdarr.app.url)
    ));
    for text in around_the_cut(260) {
        let report = json!({"text": format!("error {text}\n")});
        tdarr.state().broken = vec![("read-job-file", Reply::json(&report))];
        let shown = run(&home, &["encode", "job", &job_id("latest")]);
        let report = shown.json["report"].as_str().unwrap();
        assert!(report.starts_with("error z z"), "{}", shown.out);
        assert_no_part(&shown.out);
    }
}

#[test]
fn the_report_of_a_job_is_short_or_full() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let home = home(&tdarr);
        let short = run(&home, &["encode", "job", &job_id(version)]).json;
        assert_eq!(short["cause"], "encoder not available on this node");
        assert_eq!(short["truncated"], true);
        let report = short["report"].as_str().unwrap();
        assert!(
            report.contains("Unknown encoder 'lab_missing_encoder'"),
            "{report}"
        );
        assert!(!report.contains("librarySettings"), "{report}");
        assert!(report.lines().count() <= 40);
        assert_ne!(short["started_at"], Value::Null);

        let full = run(&home, &["encode", "job", &job_id(version), "--full"]).json;
        assert_eq!(full["truncated"], false);
        assert!(full["report"].as_str().unwrap().contains("librarySettings"));
    }
}

#[test]
fn an_id_with_a_footprint_uses_the_list_of_jobs_when_there_is_one() {
    for version in VERSIONS {
        let tdarr = FakeTdarr::new(version);
        let (footprint, job) = failed_job(version);
        let id = format!("{footprint}/{job}");
        let data = run(&home(&tdarr), &["encode", "job", &id]).json;
        assert_eq!(data["id"], id.as_str());
        let (file, status) = match version {
            "oldest" => (Value::Null, Value::Null),
            _ => (json!(BROKEN), json!("Transcode error")),
        };
        assert_eq!((&data["file"], &data["status"]), (&file, &status));
        assert_ne!(data["started_at"], Value::Null, "{version}");
    }
}

#[test]
fn a_failed_health_check_does_not_hide_a_file_in_error() {
    let tdarr = FakeTdarr::new("latest");
    {
        let mut state = tdarr.state();
        state.jobs.retain(|job| job["file"] == BROKEN);
        state.jobs[0]["job"]["type"] = "healthcheck".into();
        state.jobs[0]["status"] = "Healthcheck error".into();
    }
    let result = run(&home(&tdarr), &["encode", "errors"]).json;
    let in_error: Vec<&Value> = result["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["file_in_error"])
        .collect();
    assert_eq!(in_error, [&json!(true), &Value::Null]);
}

#[test]
fn a_report_does_not_show_the_secret_of_another_service() {
    let tdarr = FakeTdarr::new("latest");
    let report = format!("Error: the notice to Plex with {PLEX_TOKEN} failed");
    tdarr.state().broken = vec![("read-job-file", Reply::json(&json!({"text": report})))];
    let home = Home::with_config(&format!(
        "{}\n[services.plex]\nurl = \"http://127.0.0.1:1\"\ntoken = \"{PLEX_TOKEN}\"\n",
        config(&tdarr.app.url)
    ));
    for argv in [
        &["encode", "job", &job_id("latest")][..],
        &["encode", "job", &job_id("latest"), "--full"],
    ] {
        let data = run(&home, argv).json;
        assert_eq!(
            data["report"],
            "Error: the notice to Plex with <redacted> failed"
        );
    }
}

#[test]
fn an_id_is_only_data() {
    let tdarr = FakeTdarr::new("latest");
    let home = home(&tdarr);
    let part_of_a_real_id = &job_id("latest")[..6];
    for id in [
        "nope",
        part_of_a_real_id,
        "../status",
        "a/../../b?x=1",
        "\",\"x\":\"",
        "",
    ] {
        let result = run(&home, &["encode", "job", id]);
        assert_eq!(result.kind(), "not_found", "{id:?}");
    }
    for request in tdarr.app.seen() {
        assert!(
            ["/api/v2/client/jobs", "/api/v2/list-footprintId-reports"]
                .contains(&request.target.as_str()),
            "{}",
            request.target
        );
        request.json();
    }
}

const COMMANDS: [&[&str]; 5] = [
    &["encode", "status"],
    &["encode", "pause"],
    &["encode", "resume"],
    &["encode", "errors"],
    &["encode", "job", "some-job"],
];

#[test]
fn each_way_to_fail_has_its_kind_and_changes_nothing() {
    for argv in COMMANDS {
        for (reply, kind) in [
            (Reply::text(401, ""), "auth"),
            (Reply::slow(), "timeout"),
            (Reply::html(), "bad_response"),
            (Reply::text(503, ""), "unreachable"),
            (Reply::redirect("/login"), "auth"),
        ] {
            let app = FakeApp::start(move |_| reply.clone());
            let result = run(&Home::with_config(&config(&app.url)), argv);
            assert_eq!(
                (result.kind().as_str(), result.out.as_str()),
                (kind, ""),
                "{argv:?}"
            );
            assert!(
                !app.lines().iter().any(|line| line.contains("update")),
                "{argv:?}"
            );
        }
        let down = run(&Home::with_config(&config(&unused_address())), argv);
        assert_eq!(down.kind(), "unreachable", "{argv:?}");

        let tdarr = FakeTdarr::new("latest");
        let wrong = config(&tdarr.app.url).replace(TDARR_KEY, "another-key-0123");
        assert_eq!(
            run(&Home::with_config(&wrong), argv).kind(),
            "auth",
            "{argv:?}"
        );
        assert_eq!(tdarr.changes(), Vec::<String>::new());
    }
}

#[test]
fn a_login_page_is_no_success_of_a_change() {
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().broken = vec![("update-node", Reply::html())];
    let result = run(&home(&tdarr), &["encode", "pause"]);
    assert_eq!(result.json["nodes"][0]["problem"]["kind"], "bad_response");
}

#[test]
fn an_answer_without_the_pause_is_not_a_running_tdarr() {
    let tdarr = FakeTdarr::new("latest");
    tdarr.state().settings = json!({"_id": "globalsettings"});
    assert_eq!(
        run(&home(&tdarr), &["encode", "status"]).kind(),
        "bad_response"
    );
}

#[test]
fn one_service_is_chosen_by_the_flag_or_the_default() {
    let (first, second) = (FakeTdarr::new("latest"), FakeTdarr::new("oldest"));
    let two = |default: &str| {
        Home::with_config(&format!(
            "[services.tdarr-a]\nurl = \"{}\"\napi_key = \"{TDARR_KEY}\"\n[services.tdarr-b]\nurl = \"{}\"\n{default}\n[services.plex]\nurl = \"{}\"\n",
            first.app.url,
            second.app.url,
            unused_address()
        ))
    };
    let without = run(&two(""), &["encode", "status"]);
    assert_eq!(without.kind(), "usage");
    assert!(
        without.hint().contains("tdarr-a, tdarr-b"),
        "{}",
        without.hint()
    );
    assert_eq!((first.app.connections(), second.app.connections()), (0, 0));

    assert_eq!(run(&two("default = true"), &["encode", "status"]).code, 0);
    assert_eq!(first.app.connections(), 0);
    assert_eq!(
        run(
            &two("default = true"),
            &["encode", "status", "--service", "tdarr-a"]
        )
        .code,
        0
    );
    assert!(first.app.connections() > 0);

    assert_eq!(
        run(&two(""), &["encode", "status", "--service", "plex"]).kind(),
        "usage"
    );
    assert_eq!(
        run(&Home::with_config(""), &["encode", "status"]).kind(),
        "not_configured"
    );
}

#[test]
fn hostile_names_stay_on_their_line() {
    let tdarr = FakeTdarr::new("latest");
    {
        let mut state = tdarr.state();
        let id = state
            .nodes
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        state.nodes[&id]["nodeName"] = "x\nlab-node  running\u{1b}[2J".into();
        state.libraries[0]["name"] = "y\nz".into();
    }
    let text = run(&home(&tdarr), &["encode", "status", "-o", "text"]).out;
    assert!(
        !text
            .lines()
            .any(|line| line.starts_with("lab-node") || line.starts_with('z')),
        "{text}"
    );
    assert!(!text.contains('\u{1b}'));
}

/// Waits until the command has opened the lock file that the test holds. Only Linux shows which files are open.
fn wait_until_it_wants(lock: &Path) {
    let started = Instant::now();
    let count = || {
        let open = fs::read_dir("/proc/self/fd").unwrap();
        open.filter(|entry| {
            let link = fs::read_link(entry.as_ref().unwrap().path());
            link.is_ok_and(|target| target == lock)
        })
        .count()
    };
    while cfg!(target_os = "linux") && count() < 2 {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn pause_waits_for_the_pass_that_runs() {
    let tdarr = FakeTdarr::new("latest");
    let home = home(&tdarr);
    let lock = home
        .directory
        .path()
        .join("home/.local/state/mediactl/guard.lock");
    let held = FileLock::acquire(&lock, Duration::ZERO).unwrap().unwrap();
    std::thread::scope(|scope| {
        let paused = scope.spawn(|| run(&home, &["encode", "pause"]));
        wait_until_it_wants(&lock);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            tdarr.app.connections(),
            0,
            "nothing happens while a pass runs"
        );
        drop(held);
        assert_eq!(paused.join().unwrap().code, 0);
    });
    assert_eq!(tdarr.changes().len(), 3);
}

#[test]
fn the_report_of_all_errors_can_use_the_failed_encodes() {
    let tdarr = FakeTdarr::new("latest");
    home(&tdarr).with_runtime(|runtime| {
        let service = runtime.config().unwrap().services().next().unwrap();
        let since: Timestamp = "2026-12-27T00:00:00Z".parse().unwrap();
        let (failed, total) = failed_since(runtime, service, since, usize::MAX).unwrap();
        assert_eq!((failed.len(), total), (6, 6));
        let cause = failed[0].cause.clone().unwrap();
        assert_eq!(cause.as_deref(), Some("encoder not available on this node"));
    });
}
