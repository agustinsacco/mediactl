//! `status` and `doctor`: reports that never hide one app because another is broken.

mod support;

use std::net::TcpListener;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::apps::{self, JACKETT_KEY, PLEX_TOKEN, RADARR_KEY, TDARR_KEY, TRANSMISSION_PASSWORD};
use support::home::set_mode;
use support::{FakeApp, Home, Input, Reply};

const REPORTS: [&str; 2] = ["status", "doctor"];

fn radarr_at(url: &str) -> Home {
    Home::with_config(&format!(
        "[services.radarr]\nurl = \"{url}\"\ntimeout_seconds = 1\napi_key = \"{RADARR_KEY}\"\n"
    ))
}

fn unused_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

#[test]
fn all_seven_apps_work_together() {
    let fakes = [
        apps::arr("radarr"),
        apps::arr("sonarr"),
        apps::transmission(true, 2),
        apps::jackett(),
        apps::flaresolverr(),
        apps::plex(),
        apps::tdarr(true),
    ];
    let [
        radarr,
        sonarr,
        transmission,
        jackett,
        flaresolverr,
        plex,
        tdarr,
    ] = &fakes;
    let home = Home::with_config(&format!(
        r#"
[services.radarr]
url = "{}"
api_key = "{RADARR_KEY}"
[services.sonarr]
url = "{}"
api_key = "{RADARR_KEY}"
[services.transmission]
url = "{}/transmission/rpc"
username = "admin"
password = "{TRANSMISSION_PASSWORD}"
[services.jackett]
url = "{}"
api_key = "{JACKETT_KEY}"
[services.flaresolverr]
url = "{}"
[services.plex]
url = "{}"
token = "{PLEX_TOKEN}"
[services.tdarr]
url = "{}"
api_key = "{TDARR_KEY}"
"#,
        radarr.url,
        sonarr.url,
        transmission.url,
        jackett.url,
        flaresolverr.url,
        plex.url,
        tdarr.url
    ));
    for command in REPORTS {
        let run = home.run(&[command]);
        assert_eq!(
            (run.code, &run.json["ok"], &run.json["total"]),
            (0, &json!(true), &json!(7)),
            "{}",
            run.out
        );
    }
    let text = home.run(&["status", "-o", "text"]).out;
    assert!(
        text.contains(
            "radarr  up  5.14.0.9383  free=2.5TB  queued=3\n  ! warning: Indexer is slow\n"
        ),
        "{text}"
    );
    assert!(text.contains("paused_nodes=[\"cpu\"]"), "{text}");
}

#[test]
fn one_broken_app_does_not_hide_the_others() {
    let app = apps::arr("radarr");
    let home = Home::with_config(&format!(
        "[services.radarr]\nurl = \"{}\"\napi_key = \"{RADARR_KEY}\"\n[services.sonarr]\nurl = \"{}\"\napi_key = \"{RADARR_KEY}\"\n[services.plex]\nurl = \"{}\"\n",
        app.url,
        unused_address(),
        app.url
    ));
    let status = home.run(&["status"]);
    assert_eq!((status.code, &status.json["ok"]), (0, &json!(false)));
    assert_eq!(status.service("radarr")["up"], true);
    assert_eq!(status.service("sonarr")["problem"]["kind"], "unreachable");
    assert_eq!(status.service("plex")["problem"]["kind"], "not_configured");

    let doctor = home.run(&["doctor"]);
    assert_eq!((doctor.code, &doctor.json["ok"]), (20, &json!(false)));
    assert!(
        doctor.err.is_empty(),
        "a report with problems is not an error"
    );
    assert_eq!(doctor.service("radarr")["ok"], true);
    let only = home.run(&["doctor", "--service", "radarr"]);
    assert_eq!((only.code, &only.json["total"]), (0, &json!(1)));
}

#[test]
fn each_way_to_fail_has_its_kind() {
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::slow(), "timeout"),
        (Reply::html(), "bad_response"),
        (Reply::text(503, ""), "unreachable"),
        (Reply::redirect("/login?returnUrl=/"), "auth"),
        (Reply::json(&json!({})), "bad_response"),
    ] {
        let app = FakeApp::start(move |_| reply.clone());
        let home = radarr_at(&app.url);
        for command in REPORTS {
            let run = home.run(&[command]);
            assert_eq!(run.service("radarr")["problem"]["kind"], kind, "{command}");
            assert_eq!(run.service("radarr")["version"], Value::Null);
        }
    }
}

#[test]
fn slow_apps_are_asked_at_the_same_time() {
    let app = FakeApp::start(|_| Reply::slow());
    let services: Vec<String> = (1..=5)
        .map(|n| format!("[services.radarr-{n}]\nurl = \"{}\"\napi_key = \"abcdef-{n}\"\ntimeout_seconds = 1\n", app.url))
        .collect();
    let started = Instant::now();
    let run = Home::with_config(&services.concat()).run(&["status"]);
    assert_eq!(run.json["total"], 5);
    assert!(
        started.elapsed() < Duration::from_millis(2500),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn nothing_configured_is_not_all_well() {
    for command in REPORTS {
        assert_eq!(Home::new().run(&[command]).kind(), "not_configured");
        assert_eq!(
            Home::with_config("").run(&[command]).kind(),
            "not_configured"
        );
        let app = apps::arr("radarr");
        assert_eq!(
            radarr_at(&app.url)
                .run(&[command, "--service", "nope"])
                .kind(),
            "not_configured"
        );
    }
    assert!(!Home::new().config_dir().exists());
    let home = Home::new();
    home.run(&["status"]);
    assert!(!home.config_dir().exists(), "a report creates no file");
}

#[test]
fn a_password_equal_to_an_app_name_does_not_break_the_result() {
    let app = apps::transmission(true, 9);
    let home = Home::with_config(&format!(
        "[services.transmission]\nurl = \"{}/transmission/rpc\"\nusername = \"admin\"\npassword = \"transmission\"\n",
        app.url
    ));
    let run = home.run(&["doctor"]);
    let item = run.service("transmission");
    assert_eq!(item["type"], "transmission");
    assert_eq!(item["url"], format!("{}/transmission/rpc", app.url));
    assert_eq!(item["problem"]["kind"], "auth");
    assert!(
        home.run(&["status", "-o", "text"])
            .out
            .starts_with("transmission  DOWN\n")
    );
}

#[test]
fn hostile_text_of_an_app_cannot_forge_a_line_or_move_the_cursor() {
    let app = FakeApp::start(|request| match request.path() {
        "/api/v3/health" => {
            Reply::json(&json!([{"type": "error", "message": "x\nplex  up\u{1b}[2J\u{202e}"}]))
        }
        _ => apps::arr_reply("radarr", request),
    });
    let text = radarr_at(&app.url).run(&["status", "-o", "text"]).out;
    assert_eq!(text.lines().count(), 2, "{text:?}");
    assert!(!text.contains(['\u{1b}', '\u{202e}']));
}

#[test]
fn doctor_warns_about_a_weak_secret_and_an_old_version() {
    let app = FakeApp::routes(vec![(
        "GET /api/v3/system/status",
        Reply::json(&json!({"version": "3.2.2"})),
    )]);
    let home = Home::with_config(&format!(
        "[services.radarr]\nurl = \"{}\"\napi_key = \"dog\"\n",
        app.url
    ));
    let run = home.run(&["doctor"]);
    assert_eq!(run.code, 0, "a warning is not a failure");
    let kinds: Vec<&Value> = run.service("radarr")["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| &item["kind"])
        .collect();
    assert_eq!(kinds, ["weak_secret", "old_version"]);
}

#[test]
fn doctor_reports_an_open_secret_store() {
    let app = apps::flaresolverr();
    let home = Home::with_config(&format!("[services.flaresolverr]\nurl = \"{}\"\n", app.url));
    let store = home.config_dir().join("secrets.json");
    support::home::write(&store, "{}", 0o644);
    let run = home.run(&["doctor"]);
    assert_eq!(run.code, 20);
    assert_eq!(run.json["files"][1]["problem"]["kind"], "insecure_config");
    assert_eq!(run.service("flaresolverr")["ok"], true);
}

#[test]
fn a_config_that_others_can_change_is_never_used() {
    let app = apps::arr("radarr");
    let home = radarr_at(&app.url);
    for (path, bad, good) in [
        (home.config_path(), 0o660, 0o600),
        (home.config_dir(), 0o770, 0o700),
    ] {
        set_mode(&path, bad);
        for argv in [
            &["status"][..],
            &["doctor"],
            &["api", "radarr", "health"],
            &["secret", "list"],
        ] {
            let run = home.run(argv);
            assert_eq!((run.code, run.kind().as_str()), (10, "insecure_config"));
            assert!(run.hint().contains("chmod go-w"), "{}", run.hint());
        }
        set_mode(&path, good);
    }
    assert_eq!(app.connections(), 0);
    set_mode(&home.config_path(), 0o644);
    assert!(
        home.run(&["status"]).hint().contains("chmod 600"),
        "a literal secret needs a private file"
    );
}

#[test]
fn a_terminal_gets_text_and_a_pipe_gets_json() {
    let app = apps::flaresolverr();
    let home = Home::with_config(&format!("[services.flaresolverr]\nurl = \"{}\"\n", app.url));
    assert_eq!(home.run(&["status"]).json["total"], 1);
    let on_terminal = home.run_with(
        &["status"],
        Input {
            stdout_is_terminal: true,
            ..Input::default()
        },
    );
    assert_eq!(on_terminal.out, "flaresolverr  up  3.3.21\n");
}
