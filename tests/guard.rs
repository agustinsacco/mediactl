//! `encode guard` against an old and a new Tdarr. The decisions have their own tests beside the code.

mod support;

use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jiff::Timestamp;
use mediactl::commands::encode::warnings_since;
use mediactl::core::files::FileLock;
use serde_json::{Value, json};
use support::apps::{PLEX_TOKEN, TDARR_KEY};
use support::spaced::{SPACED_SECRET, around_the_cut, assert_no_part};
use support::tdarr::{FILE, FakePlex, FakeTdarr, Killer, NODE, OTHER_NODE};
use support::{Clock, Home, Input, Reply, Run};

const VERSIONS: [&str; 2] = ["oldest", "latest"];
const NOW: &str = "2026-12-27T22:00:00Z";
const MINUTE: Duration = Duration::from_secs(60);

struct Lab {
    tdarr: FakeTdarr,
    plex: FakePlex,
    home: Home,
    clock: Clock,
}

impl Lab {
    /// `guard` is what stands below `[guard]`.
    fn new(version: &'static str, guard: &str) -> Self {
        let (tdarr, plex) = (FakeTdarr::new(version), FakePlex::new(version));
        let home = Home::with_config(&config(&tdarr.app.url, &plex.app.url, guard));
        Self {
            tdarr,
            plex,
            home,
            clock: Clock::at(NOW),
        }
    }

    fn cancelling(version: &'static str) -> Self {
        Self::new(
            version,
            &format!("node = \"{NODE}\"\ncancel_running = true"),
        )
    }

    fn run(&self, argv: &[&str]) -> Run {
        let input = Input {
            clock: Some(&self.clock),
            ..Input::default()
        };
        self.home.run_with(argv, input)
    }

    fn pass(&self) -> Run {
        self.run(&["encode", "guard"])
    }

    fn state_file(&self) -> PathBuf {
        self.home
            .directory
            .path()
            .join("home/.local/state/mediactl/guard.json")
    }

    fn state(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.state_file()).unwrap()).unwrap()
    }

    fn set_transcoding(&self, transcodes: bool) {
        self.plex.state().transcodes = transcodes;
    }
}

fn config(tdarr: &str, plex: &str, guard: &str) -> String {
    format!(
        "[services.tdarr]\nurl = \"{tdarr}\"\napi_key = \"{TDARR_KEY}\"\ntimeout_seconds = 1\n[services.plex]\nurl = \"{plex}\"\ntoken = \"{PLEX_TOKEN}\"\ntimeout_seconds = 1\n[guard]\n{guard}\n"
    )
}

fn unused_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn actions(run: &Run) -> Vec<&str> {
    let actions = run.json["actions"].as_array().unwrap();
    actions
        .iter()
        .map(|action| action["action"].as_str().unwrap())
        .collect()
}

#[test]
fn a_transcode_pauses_the_node_and_its_job_is_queued_again() {
    for version in VERSIONS {
        let lab = Lab::cancelling(version);
        let quiet = lab.pass();
        assert_eq!(
            (quiet.code, &quiet.json["busy"], &quiet.json["changed"]),
            (0, &json!(false), &json!(false))
        );
        assert_eq!(lab.tdarr.changes(), Vec::<String>::new());

        lab.set_transcoding(true);
        let staged = lab.tdarr.state().staged[0].clone();
        let id = lab.tdarr.node_id();
        let worker = {
            let state = lab.tdarr.state();
            state.nodes[&id]["workers"]
                .as_object()
                .unwrap()
                .keys()
                .next()
                .unwrap()
                .clone()
        };
        let busy = lab.pass();
        assert_eq!(busy.code, 0, "{}", busy.err);
        assert_eq!(actions(&busy), ["pause", "cancel", "requeue"]);
        assert_eq!(
            (&busy.json["held"], &busy.json["requeue_pending"]),
            (&json!(true), &json!(1))
        );
        let post =
            |path: &str, data: Value| format!("POST /api/v2/{path} {}", json!({ "data": data }));
        assert_eq!(
            lab.tdarr.changes(),
            [
                post(
                    "update-node",
                    json!({"nodeID": id, "nodeUpdates": {"nodePaused": true}})
                ),
                post(
                    "cancel-worker-item",
                    json!({"nodeID": id, "workerID": worker, "cause": "user"})
                ),
                post(
                    "transcode-user-verdict",
                    json!({"obj": staged, "verdict": "reset"})
                ),
            ]
        );
        assert!(!lab.tdarr.is_paused(OTHER_NODE));

        lab.tdarr.let_cancelled_workers_report();
        lab.set_transcoding(false);
        for _ in 0..4 {
            lab.clock.advance(MINUTE);
            assert_eq!(actions(&lab.pass()), Vec::<&str>::new());
        }
        assert!(lab.tdarr.is_paused(NODE));
        lab.clock.advance(MINUTE);
        let resumed = lab.pass();
        assert_eq!(
            (actions(&resumed), &resumed.json["held"]),
            (vec!["resume"], &json!(false))
        );
        assert_eq!(resumed.json["requeue_pending"], 0);
        assert!(!lab.tdarr.is_paused(NODE));
        assert_eq!(lab.tdarr.file_status(FILE), "Queued");
        assert_eq!(lab.tdarr.state().staged, Vec::<Value>::new());
    }
}

#[test]
fn a_late_error_of_the_cancelled_worker_queues_the_file_again() {
    for version in VERSIONS {
        let lab = Lab::cancelling(version);
        lab.set_transcoding(true);
        lab.pass();
        lab.tdarr.let_cancelled_workers_report();
        for file in &mut lab.tdarr.state().files {
            if file["_id"] == FILE {
                file["TranscodeDecisionMaker"] = "Transcode error".into();
            }
        }
        let before = lab.tdarr.changes().len();
        lab.clock.advance(MINUTE);
        assert_eq!(actions(&lab.pass()), ["requeue"]);
        let expected = json!({"data": {"collection": "FileJSONDB", "mode": "update", "docID": FILE, "obj": {"TranscodeDecisionMaker": "Queued"}}});
        assert_eq!(
            lab.tdarr.changes()[before..],
            [format!("POST /api/v2/cruddb {expected}")]
        );
        assert_eq!(lab.tdarr.file_status(FILE), "Queued");
        assert_eq!(lab.state()["requeue"], json!([]));
    }
}

/// The real program dies by SIGKILL before or after each of its requests. The state is written before a request and
/// after it, so this also is every place between two writes.
#[test]
fn a_program_killed_at_any_request_is_repaired_by_the_next_pass() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    let output = lab.home.program(&["encode", "guard"]).output().unwrap();
    assert!(output.status.success());
    assert_eq!(lab.tdarr.changes().len(), 3);
    let requests = lab.tdarr.app.seen().len() + lab.plex.app.seen().len();
    assert!(requests >= 10, "{requests}");
    let kills: Vec<(usize, bool)> = (0..requests)
        .flat_map(|at| [(at, false), (at, true)])
        .collect();
    std::thread::scope(|scope| {
        for some in kills.chunks(kills.len().div_ceil(4)) {
            scope.spawn(move || {
                for (at, is_after) in some {
                    kill_and_repair(*at, *is_after);
                }
            });
        }
    });
}

fn kill_and_repair(at: usize, is_after: bool) {
    let step = format!("request {at}, after: {is_after}");
    let mut lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    let killer = Arc::new(Killer::new(at, is_after));
    lab.tdarr.state().killer = Some(Arc::clone(&killer));
    lab.plex.state().killer = Some(Arc::clone(&killer));
    let mut child = lab.home.program(&["encode", "guard"]).spawn().unwrap();
    killer
        .process
        .store(child.id().try_into().unwrap(), Ordering::SeqCst);
    assert_eq!(
        child.wait().unwrap().code(),
        None,
        "{step}: it was not killed"
    );
    lab.tdarr.state().killer = None;
    lab.plex.state().killer = None;

    // The program had the real clock.
    lab.clock = Clock::at(&Timestamp::now().to_string());
    lab.clock.advance(MINUTE);
    lab.tdarr.let_cancelled_workers_report();
    assert_eq!(lab.pass().code, 0, "{step}");
    assert!(lab.tdarr.is_paused(NODE), "{step}");
    assert_eq!(lab.state()["hold"]["phase"], "held", "{step}");

    lab.tdarr.let_cancelled_workers_report();
    lab.set_transcoding(false);
    lab.clock.advance(MINUTE * 5);
    assert_eq!(lab.pass().code, 0, "{step}");
    assert!(!lab.tdarr.is_paused(NODE), "{step}: held for ever");
    assert!(!lab.tdarr.is_paused(OTHER_NODE), "{step}");
    assert_eq!(lab.tdarr.file_status(FILE), "Queued", "{step}");
    assert_eq!(
        lab.tdarr.state().staged,
        Vec::<Value>::new(),
        "{step}: the file never starts again"
    );
    assert_eq!(lab.state()["requeue"], json!([]), "{step}");
    let others = lab.tdarr.state().nodes["other-id"]["workers"].clone();
    assert_eq!(others["other-worker"]["isCancelled"], Value::Null, "{step}");
}

#[test]
fn an_app_that_cannot_be_read_changes_nothing() {
    let guard = format!("node = \"{NODE}\"\ncancel_running = true");
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::slow(), "timeout"),
        (Reply::html(), "bad_response"),
        (Reply::text(503, ""), "unreachable"),
        // None of these says that nobody transcodes.
        (Reply::json(&json!({"MediaContainer": {}})), "bad_response"),
        (
            Reply::json(&json!({"MediaContainer": {"size": 1}})),
            "bad_response",
        ),
        (Reply::json(&json!({})), "bad_response"),
    ] {
        let lab = Lab::cancelling("latest");
        lab.set_transcoding(true);
        lab.pass();
        lab.tdarr.let_cancelled_workers_report();
        lab.set_transcoding(false);
        let before = lab.tdarr.changes();
        lab.plex.state().broken = Some(reply);
        lab.clock.advance(MINUTE * 60);
        let run = lab.pass();
        assert_eq!((run.kind().as_str(), run.out.as_str()), (kind, ""));
        assert_eq!(lab.tdarr.changes(), before);
        assert_eq!(lab.state()["hold"]["phase"], "held");
    }
    for (tdarr, plex) in [(true, false), (false, true)] {
        let lab = Lab::cancelling("latest");
        lab.set_transcoding(true);
        let address = |is_down: bool, url: &str| {
            if is_down {
                unused_address()
            } else {
                url.to_owned()
            }
        };
        let text = config(
            &address(tdarr, &lab.tdarr.app.url),
            &address(plex, &lab.plex.app.url),
            &guard,
        );
        lab.home.write_config(&format!("version = 1\n{text}"));
        assert_eq!(lab.pass().kind(), "unreachable");
        assert_eq!(lab.tdarr.changes(), Vec::<String>::new());
    }
    for (key, name) in [(TDARR_KEY, "tdarr"), (PLEX_TOKEN, "plex")] {
        let lab = Lab::cancelling("latest");
        lab.set_transcoding(true);
        let text = lab.home.config_text().replace(key, "another-key-0123");
        lab.home.write_config(&text);
        assert_eq!(lab.pass().kind(), "auth", "{name}");
        assert_eq!(lab.tdarr.changes(), Vec::<String>::new());
    }
    for path in ["get-nodes", "cruddb"] {
        let lab = Lab::cancelling("latest");
        lab.set_transcoding(true);
        lab.tdarr.state().broken = vec![(path, Reply::html())];
        assert_eq!(lab.pass().kind(), "bad_response", "{path}");
        assert_eq!(lab.tdarr.changes(), Vec::<String>::new());
    }
}

#[test]
fn a_pass_leaves_the_node_alone_when_someone_else_decides() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.tdarr.state().settings["pauseAllNodes"] = true.into();
    assert_eq!(lab.pass().json["skipped"], "global_pause");
    lab.tdarr.state().settings["pauseAllNodes"] = false.into();
    let id = lab.tdarr.node_id();
    lab.tdarr.state().nodes[&id]["nodePaused"] = true.into();
    assert_eq!(lab.pass().json["skipped"], "paused_by_someone_else");
    lab.tdarr.state().nodes.as_object_mut().unwrap().remove(&id);
    let gone = lab.pass();
    assert_eq!(
        (gone.code, &gone.json["skipped"]),
        (0, &json!("node_not_connected"))
    );
    assert_eq!(lab.tdarr.changes(), Vec::<String>::new());
}

#[test]
fn a_second_pass_at_the_same_time_does_nothing() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    let path = lab.state_file().with_file_name("guard.lock");
    let held = FileLock::acquire(&path, Duration::ZERO).unwrap().unwrap();
    let run = lab.pass();
    assert_eq!(
        (run.code, &run.json["skipped"], &run.json["changed"]),
        (0, &json!("locked"), &json!(false))
    );
    assert_eq!(lab.tdarr.app.connections() + lab.plex.app.connections(), 0);
    drop(held);
    assert_eq!(lab.pass().json["changed"], true);
}

#[test]
fn a_state_that_cannot_be_read_stops_the_guard_and_keeps_the_hold() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.pass();
    lab.set_transcoding(false);
    lab.clock.advance(MINUTE * 60);
    let good = fs::read_to_string(lab.state_file()).unwrap();
    let before = lab.tdarr.changes();
    let newer = good.replacen("\"version\": 1", "\"version\": 2", 1);
    assert_ne!(newer, good);
    for (text, word) in [
        ("", "damaged"),
        (&good[..good.len() / 2], "damaged"),
        ("{}", "damaged"),
        (&newer, "newer"),
    ] {
        fs::write(lab.state_file(), text).unwrap();
        let run = lab.pass();
        assert_eq!(run.kind(), "conflict");
        assert!(
            run.error()["message"].as_str().unwrap().contains(word),
            "{}",
            run.err
        );
        assert_eq!(
            fs::read_to_string(lab.state_file()).unwrap(),
            text,
            "it was changed"
        );
        assert_eq!(lab.tdarr.changes(), before);
        let status = lab.run(&["encode", "status"]);
        assert_eq!(
            (status.code, &status.json["guard"]["problem"]["kind"]),
            (0, &json!("conflict"))
        );
    }
    // A newer file belongs to a newer mediactl. A damaged one is put aside when a person decides.
    assert_eq!(lab.run(&["encode", "resume"]).kind(), "conflict");
    assert_eq!(lab.tdarr.changes(), before);
    fs::write(lab.state_file(), &good[..good.len() / 2]).unwrap();
    let resumed = lab.run(&["encode", "resume"]);
    assert_eq!(resumed.code, 0, "{}", resumed.err);
    assert!(
        resumed.err.contains("guard.json.damaged"),
        "{}",
        resumed.err
    );
    assert!(!lab.tdarr.is_paused(NODE));
    let aside = lab.state_file().with_file_name("guard.json.damaged");
    assert_eq!(fs::read_to_string(aside).unwrap(), good[..good.len() / 2]);
    assert_eq!(lab.pass().code, 0);
}

#[test]
fn a_damaged_state_stays_until_pause_or_resume_is_done() {
    for command in ["pause", "resume"] {
        for (path, reply) in [
            ("cruddb", Reply::text(503, "")),
            ("get-nodes", Reply::text(503, "")),
            ("update-node", Reply::text(400, "no")),
        ] {
            let lab = Lab::cancelling("latest");
            lab.set_transcoding(true);
            lab.pass();
            fs::write(lab.state_file(), "{").unwrap();
            lab.tdarr.state().broken = vec![(path, reply)];
            let run = lab.run(&["encode", command]);
            assert_ne!(run.code, 0, "{command} {path}");
            lab.tdarr.state().broken.clear();
            assert_eq!(
                fs::read_to_string(lab.state_file()).unwrap(),
                "{",
                "{command} {path}"
            );
            assert_eq!(lab.pass().kind(), "conflict", "{command} {path}");
            assert_eq!(lab.run(&["encode", command]).code, 0, "{command} {path}");
            assert_eq!(lab.tdarr.is_paused(NODE), command == "pause");
            assert_eq!(lab.pass().code, 0, "{command} {path}");
        }
    }
}

#[test]
fn a_damaged_state_waits_for_the_tdarr_of_the_guard() {
    let lab = Lab::cancelling("latest");
    let other = FakeTdarr::new("latest");
    let text = lab.home.config_text();
    lab.home.write_config(&format!(
        "{text}tdarr = \"tdarr\"\n[services.tdarr-b]\nurl = \"{}\"\napi_key = \"{TDARR_KEY}\"\n",
        other.app.url
    ));
    lab.set_transcoding(true);
    assert_eq!(lab.pass().code, 0);
    lab.set_transcoding(false);
    fs::write(lab.state_file(), "{").unwrap();
    let run = lab.run(&["encode", "resume", "--service", "tdarr-b"]);
    assert_eq!(run.code, 0, "{}", run.err);
    assert!(run.err.contains("--service tdarr\n"), "{}", run.err);
    assert_eq!(fs::read_to_string(lab.state_file()).unwrap(), "{");
    assert_eq!(lab.pass().kind(), "conflict");
    assert_eq!(lab.run(&["encode", "resume", "--service", "tdarr"]).code, 0);
    assert_eq!((lab.tdarr.is_paused(NODE), lab.pass().code), (false, 0));
}

#[test]
fn a_state_cut_inside_a_character_is_damaged_too() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.pass();
    let good = fs::read_to_string(lab.state_file()).unwrap();
    let text = good.replace("long.mkv", "Am\u{e9}lie.mkv");
    let cut = &text.as_bytes()[..=text.find('\u{e9}').unwrap()];
    assert!(std::str::from_utf8(cut).is_err());
    fs::write(lab.state_file(), cut).unwrap();
    let run = lab.pass();
    assert_eq!(run.kind(), "conflict", "{}", run.err);
    assert!(run.hint().contains("encode resume"), "{}", run.hint());
    let resumed = lab.run(&["encode", "resume"]);
    assert_eq!(resumed.code, 0, "{}", resumed.err);
    assert!(!lab.tdarr.is_paused(NODE));
    let aside = lab.state_file().with_file_name("guard.json.damaged");
    assert_eq!(fs::read(aside).unwrap(), cut);
    assert_eq!(lab.pass().code, 0);
}

#[test]
fn a_hold_of_a_service_that_was_renamed_can_be_ended() {
    let lab = Lab::cancelling("latest");
    let other = FakeTdarr::new("latest");
    lab.set_transcoding(true);
    lab.pass();
    lab.set_transcoding(false);
    let text = lab
        .home
        .config_text()
        .replace("[services.tdarr]", "[services.tdarr-main]");
    lab.home.write_config(&format!(
        "{text}tdarr = \"tdarr-main\"\n[services.tdarr-b]\nurl = \"{}\"\napi_key = \"{TDARR_KEY}\"\n",
        other.app.url
    ));
    let run = lab.pass();
    assert_eq!(run.kind(), "conflict");
    assert!(
        run.hint()
            .ends_with("mediactl encode resume --service tdarr-main"),
        "{}",
        run.hint()
    );
    let status = lab.run(&["encode", "status", "--service", "tdarr-main"]);
    assert_eq!(status.json["guard"]["hold"]["node"], NODE);
    // The held node is not on this one.
    let wrong = lab.run(&["encode", "resume", "--service", "tdarr-b"]);
    assert_eq!(wrong.json["hold_cleared"], false);
    let resumed = lab.run(&["encode", "resume", "--service", "tdarr-main"]);
    assert_eq!(resumed.json["hold_cleared"], true);
    assert_eq!((lab.tdarr.is_paused(NODE), lab.pass().code), (false, 0));
}

#[test]
fn a_person_who_uses_encode_pause_or_resume_ends_the_hold() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.pass();
    let status = lab.run(&["encode", "status"]).json;
    assert_eq!(status["guard"]["hold"]["node"], NODE);
    assert_eq!(lab.run(&["encode", "pause"]).json["hold_cleared"], true);
    lab.set_transcoding(false);
    lab.clock.advance(MINUTE * 60);
    lab.tdarr.state().settings["pauseAllNodes"] = false.into();
    assert_eq!(lab.pass().json["skipped"], "paused_by_someone_else");
    assert!(lab.tdarr.is_paused(NODE));

    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.pass();
    let resumed = lab.run(&["encode", "resume"]);
    assert_eq!(
        (&resumed.json["hold_cleared"], lab.tdarr.is_paused(NODE)),
        (&json!(true), false)
    );
    assert_eq!(lab.state()["hold"], Value::Null);
}

/// Seen on a real Tdarr: a node had another ID after its machine restarted.
#[test]
fn a_held_node_with_a_new_id_is_still_the_same_node() {
    for version in VERSIONS {
        let lab = Lab::cancelling(version);
        lab.set_transcoding(true);
        lab.pass();
        lab.tdarr.let_cancelled_workers_report();
        for file in &mut lab.tdarr.state().files {
            if file["_id"] == FILE {
                file["TranscodeDecisionMaker"] = "Transcode error".into();
            }
        }
        lab.tdarr.give_node_a_new_id("restarted-id");
        lab.set_transcoding(false);
        lab.clock.advance(MINUTE);
        let run = lab.pass();
        assert_eq!(
            (actions(&run), &run.json["held"]),
            (vec!["requeue"], &json!(true)),
            "{version}"
        );
        assert_eq!(lab.tdarr.file_status(FILE), "Queued");
        lab.clock.advance(MINUTE * 5);
        assert_eq!(actions(&lab.pass()), ["resume"], "{version}");
        assert!(!lab.tdarr.is_paused(NODE));
        let changes = lab.tdarr.changes();
        assert!(changes.last().unwrap().contains("restarted-id"));
        assert_eq!(lab.state()["requeue"], json!([]));
    }
}

#[test]
fn encode_resume_keeps_the_hold_on_a_node_that_is_away() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.pass();
    lab.tdarr.let_cancelled_workers_report();
    lab.set_transcoding(false);
    let id = lab.tdarr.node_id();
    let node = lab.tdarr.state().nodes[&id].clone();
    lab.tdarr.state().nodes.as_object_mut().unwrap().remove(&id);
    let run = lab.run(&["encode", "resume"]);
    assert_eq!((run.code, &run.json["hold_cleared"]), (0, &json!(false)));
    assert!(run.err.contains(NODE), "{}", run.err);

    lab.tdarr.state().nodes[&id] = node;
    assert!(lab.tdarr.is_paused(NODE), "it comes back as it left");
    lab.clock.advance(MINUTE * 5);
    assert_eq!(actions(&lab.pass()), ["resume"]);
    assert!(!lab.tdarr.is_paused(NODE));
}

#[test]
fn a_pause_that_fails_is_tried_again_and_never_counts_as_done() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.tdarr.state().broken = vec![("update-node", Reply::text(502, ""))];
    let run = lab.pass();
    assert_eq!((run.code, run.kind().as_str()), (15, "unknown_outcome"));
    assert_eq!(lab.state()["hold"]["phase"], "pausing");
    assert_eq!(
        lab.tdarr.changes().len(),
        1,
        "nothing is cancelled on a node that may still run"
    );
    lab.tdarr.state().broken.clear();
    assert_eq!(actions(&lab.pass()), ["pause", "cancel", "requeue"]);
}

#[test]
fn a_file_that_tdarr_refuses_is_partial_and_the_rest_is_done() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.tdarr.state().broken = vec![("transcode-user-verdict", Reply::text(400, "no"))];
    let run = lab.pass();
    assert_eq!((run.code, run.kind().as_str()), (12, "partial"));
    assert_eq!(run.json["actions"][2]["problem"]["kind"], "rejected");
    assert_eq!(run.json["requeue_pending"], 1);
    lab.tdarr.state().broken.clear();
    lab.tdarr.let_cancelled_workers_report();
    lab.clock.advance(MINUTE);
    assert_eq!(actions(&lab.pass()), ["requeue"]);
}

#[test]
fn the_config_must_say_which_node() {
    let lab = Lab::new("latest", "quiet_seconds = 60");
    let run = lab.run(&["encode", "guard", "--watch"]);
    assert_eq!(run.kind(), "not_configured");
    assert!(
        run.hint().contains("lab-node, other-node"),
        "{}",
        run.hint()
    );

    let lab = Lab::cancelling("latest");
    lab.tdarr.state().nodes["other-id"]["nodeName"] = NODE.into();
    lab.set_transcoding(true);
    assert_eq!(lab.pass().kind(), "conflict", "two nodes with one name");
    assert_eq!(lab.tdarr.changes(), Vec::<String>::new());
}

#[test]
fn the_guard_needs_to_know_only_its_own_node() {
    let lab = Lab::cancelling("latest");
    lab.tdarr.state().nodes["other-id"]
        .as_object_mut()
        .unwrap()
        .remove("nodePaused");
    lab.set_transcoding(true);
    assert_eq!(actions(&lab.pass()), ["pause", "cancel", "requeue"]);

    let lab = Lab::cancelling("latest");
    let id = lab.tdarr.node_id();
    let mut state = lab.tdarr.state();
    state.nodes[&id]
        .as_object_mut()
        .unwrap()
        .remove("nodePaused");
    drop(state);
    lab.set_transcoding(true);
    assert_eq!(lab.pass().kind(), "bad_response");
    assert_eq!(lab.tdarr.changes(), Vec::<String>::new());
}

/// It would act on fewer workers than there are: the job of the odd one would go on, and nothing would say so.
#[test]
fn the_guard_does_nothing_while_it_cannot_read_a_worker_of_its_node() {
    for version in VERSIONS {
        for odd in [
            json!({"file": "/media/a.mkv", "percentage": "half"}),
            json!(5),
            json!({"file": "/media/a.mkv", "job": {"jobId": 7, "type": "transcode"}}),
        ] {
            let lab = Lab::cancelling(version);
            let id = lab.tdarr.node_id();
            lab.tdarr.state().nodes[&id]["workers"]["odd"] = odd.clone();
            lab.set_transcoding(true);
            let run = lab.pass();
            assert_eq!(run.kind(), "bad_response", "{version} {odd}");
            let message = run.error()["message"].to_string();
            assert!(
                message.contains(NODE) && message.contains("1 worker that can't be read"),
                "{message}"
            );
            assert_eq!(lab.tdarr.changes(), Vec::<String>::new());

            // It goes on when the worker can be read again. One of another node does not matter.
            let mut state = lab.tdarr.state();
            let workers = state.nodes[&id]["workers"].as_object_mut().unwrap();
            workers.remove("odd");
            state.nodes["other-id"]["workers"] = json!({ "odd": odd });
            drop(state);
            assert_eq!(actions(&lab.pass()), ["pause", "cancel", "requeue"]);
        }
    }
}

#[test]
fn several_services_need_a_name_below_guard() {
    let lab = Lab::cancelling("latest");
    let more = "[services.plex-b]\nurl = \"http://192.0.2.1:32400\"\ntoken = \"some-token-0123\"\n";
    let text = lab.home.config_text();
    lab.home.write_config(&format!("{text}{more}"));
    let run = lab.pass();
    assert_eq!(run.kind(), "usage");
    assert!(run.hint().contains("[guard]"), "{}", run.hint());
    lab.home
        .write_config(&format!("{text}plex = \"plex\"\n{more}"));
    assert_eq!(lab.pass().code, 0);
}

#[test]
fn the_cpu_command_counts_only_when_it_gives_a_number() {
    let guard = format!(
        "node = \"{NODE}\"\nmax_cpu_percent = 50\nresume_cpu_percent = 30\ncpu_command = [\"cpu\"]"
    );
    let lab = Lab::new("latest", &guard);
    let program = |script: &str| lab.home.add_program("cpu", script);
    for script in [
        "echo",
        "echo busy",
        "echo 101",
        "echo -1",
        "echo NaN",
        "echo 5; exit 1",
    ] {
        program(script);
        assert_eq!(lab.pass().kind(), "bad_response", "{script}");
    }
    program("echo 40");
    assert_eq!(lab.pass().json["busy"], false);
    assert_eq!(lab.tdarr.changes(), Vec::<String>::new());
    program("echo 80.5%");
    let busy = lab.pass().json;
    assert_eq!(
        (&busy["reason"], &busy["held"]),
        (&json!("other work uses 80% of the CPU"), &json!(true))
    );
    program("echo 40");
    assert_eq!(
        lab.pass().json["busy"],
        true,
        "a held node waits for the lower limit"
    );
    program("echo 20");
    lab.clock.advance(MINUTE * 5);
    assert_eq!(actions(&lab.pass()), ["resume"]);

    // Plex is a reason by itself, so a broken command does not keep the node running.
    program("exit 1");
    lab.set_transcoding(true);
    assert_eq!(actions(&lab.pass()), ["pause"]);

    let lab = Lab::new(
        "latest",
        &format!("node = \"{NODE}\"\ncpu_command = [\"cpu\"]"),
    );
    assert_eq!(lab.pass().kind(), "not_configured");
    // The use is never below 0, so a held node would never resume.
    for limits in [
        "max_cpu_percent = 50\nresume_cpu_percent = 0",
        "max_cpu_percent = 0",
    ] {
        let lab = Lab::new(
            "latest",
            &format!("node = \"{NODE}\"\n{limits}\ncpu_command = [\"cpu\"]"),
        );
        lab.home.add_program("cpu", "echo 0");
        let run = lab.pass();
        assert_eq!(run.kind(), "not_configured", "{limits}");
        assert!(run.hint().contains("resume_cpu_percent"), "{}", run.hint());
    }
}

#[test]
fn plex_is_refreshed_after_new_encodes() {
    for version in VERSIONS {
        let lab = Lab::new(
            version,
            &format!("node = \"{NODE}\"\nrefresh_plex_seconds = 600"),
        );
        lab.pass();
        lab.clock.advance(MINUTE * 10);
        assert_eq!(actions(&lab.pass()), Vec::<&str>::new(), "nothing new");
        lab.tdarr.state().statistics[0]["totalTranscodeCount"] = json!(2.0);
        assert_eq!(actions(&lab.pass()), ["refresh_plex"]);
        let refresh = "GET /library/sections/1/refresh";
        let count = || {
            lab.plex
                .app
                .lines()
                .iter()
                .filter(|line| *line == refresh)
                .count()
        };
        assert_eq!(count(), 1);
        lab.tdarr.state().statistics[0]["totalTranscodeCount"] = json!(3);
        lab.clock.advance(MINUTE);
        lab.pass();
        assert_eq!(count(), 1, "not too often");
    }
}

#[test]
fn a_library_that_fails_keeps_no_other_from_its_refresh() {
    for answer in [Reply::text(404, ""), Reply::text(503, "")] {
        let lab = Lab::new(
            "latest",
            &format!("node = \"{NODE}\"\nrefresh_plex_seconds = 600"),
        );
        lab.pass();
        lab.clock.advance(MINUTE * 10);
        lab.tdarr.state().statistics[0]["totalTranscodeCount"] = json!(2.0);
        lab.plex.state().first_library = Some(answer);
        let run = lab.pass();
        assert_eq!((run.code, run.kind().as_str()), (12, "partial"));
        assert_eq!(actions(&run), ["refresh_plex"]);
        let action = &run.json["actions"][0];
        assert_eq!(
            (&action["changed"], &run.json["changed"]),
            (&json!(true), &json!(true))
        );
        assert!(action["problem"].is_object());
        assert!(
            lab.plex
                .app
                .lines()
                .contains(&"GET /library/sections/1/refresh".to_owned())
        );
    }
}

#[test]
fn an_action_without_a_clear_answer_is_not_known() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    lab.tdarr.state().broken = vec![("transcode-user-verdict", Reply::text(502, ""))];
    let run = lab.pass();
    assert_eq!((run.code, &run.json["changed"]), (12, &json!(true)));
    let changed: Vec<&Value> = run.json["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| &action["changed"])
        .collect();
    assert_eq!(changed, [&json!(true), &json!(true), &Value::Null]);

    lab.tdarr.let_cancelled_workers_report();
    lab.clock.advance(MINUTE);
    let run = lab.pass();
    assert_eq!((run.code, run.kind().as_str()), (15, "unknown_outcome"));
}

#[test]
fn watch_goes_on_after_a_failed_pass_and_its_log_stays_small() {
    let mut lab = Lab::new("latest", &format!("node = \"{NODE}\""));
    lab.clock = Clock::at(NOW).with_pauses(29);
    lab.plex.state().broken = Some(Reply::text(401, ""));
    let failed = lab.run(&["encode", "guard", "--watch"]);
    assert_eq!((failed.code, failed.out.as_str()), (0, ""));
    assert_eq!(failed.err.lines().count(), 30, "one error for each pass");
    assert_eq!(failed.kind(), "auth");
    assert_eq!(
        lab.clock.now().to_string(),
        "2026-12-27T22:30:00Z",
        "one pass each minute"
    );
    let log = lab.state()["log"].clone();
    assert_eq!(
        (log.as_array().unwrap().len(), &log[0]["count"]),
        (1, &json!(30))
    );

    lab.plex.state().broken = None;
    lab.set_transcoding(true);
    lab.clock = Clock::at("2026-12-28T04:00:00Z").with_pauses(2);
    let run = lab.run(&["encode", "guard", "--watch"]);
    let results: Vec<Value> = run
        .out
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let changed: Vec<&Value> = results.iter().map(|result| &result["changed"]).collect();
    assert_eq!(
        changed,
        [&json!(true), &json!(false), &json!(false)],
        "{}",
        run.out
    );
}

#[test]
fn warnings_are_there_for_the_report_of_all_errors() {
    let lab = Lab::cancelling("latest");
    lab.plex.state().broken = Some(Reply::text(401, ""));
    lab.pass();
    lab.home.with_runtime(|runtime| {
        let at = |time: &str| warnings_since(runtime, time.parse().unwrap()).unwrap();
        let warnings = at(NOW);
        assert_eq!((warnings.len(), warnings[0].count), (1, 1));
        assert!(
            warnings[0].text.contains("plex rejected"),
            "{}",
            warnings[0].text
        );
        assert_eq!(at("2026-12-27T22:00:01Z"), []);
    });
    Home::new().with_runtime(|runtime| {
        assert_eq!(warnings_since(runtime, NOW.parse().unwrap()).unwrap(), []);
    });
}

/// The warning is in a file, and nothing hides a secret there later.
#[test]
fn a_warning_shows_no_part_of_a_secret_with_spaces() {
    let lab = Lab::cancelling("latest");
    let token = format!("token = \"{PLEX_TOKEN}\"\n");
    let with_header = format!("{token}headers = {{ X-Proxy = \"{SPACED_SECRET}\" }}\n");
    let config = lab.home.config_text().replace(&token, &with_header);
    lab.home.write_config(&config);
    for text in around_the_cut(300) {
        lab.plex.state().broken = Some(Reply::text(500, &text));
        let run = lab.pass();
        assert!(run.err.contains("z z z"), "{}", run.err);
        assert_no_part(&run.err);
    }
    let state = lab.state().to_string();
    assert!(state.contains("z z z"), "{state}");
    assert_no_part(&state);
}

#[test]
fn text_says_what_the_guard_does() {
    let lab = Lab::cancelling("latest");
    lab.set_transcoding(true);
    let text = lab.run(&["encode", "guard", "-o", "text"]).out;
    assert_eq!(
        text,
        format!(
            "{NODE}  held by the guard  (Plex transcodes 1 video)\n  pause\n  cancel  {FILE}\n  requeue  {FILE}\n"
        )
    );
    let status = lab.run(&["encode", "status", "-o", "text"]).out;
    assert!(
        status.starts_with(&format!(
            "the guard holds {NODE}: Plex transcodes 1 video, since {NOW}\n"
        )),
        "{status}"
    );
}
