//! Each adapter against a fake of its app.

mod support;

use std::time::Duration;

use mediactl::adapters::jackett::{JackettAdmin, JackettClient};
use mediactl::adapters::transmission::TransmissionClient;
use mediactl::adapters::{Report, adapter};
use mediactl::core::app::App;
use mediactl::core::error::{ErrorKind, Result};
use mediactl::core::http::{HttpClient, HttpSettings};
use mediactl::core::redact::Redactor;
use mediactl::core::runtime::Runtime;
use serde_json::{Value, json};
use support::apps::{
    self, ADMIN_PASSWORD, JACKETT_KEY, PLEX_TOKEN, RADARR_KEY, TDARR_KEY, TRANSMISSION_PASSWORD,
};
use support::{FakeApp, Home, Reply};

fn check(home: &Home) -> Result<Option<String>> {
    on_service(home, |app, runtime, service| {
        adapter(app).check(runtime, service)
    })
}

fn report(home: &Home) -> Result<Report> {
    on_service(home, |app, runtime, service| {
        adapter(app).report(runtime, service)
    })
}

fn on_service<T>(
    home: &Home,
    work: impl FnOnce(App, &Runtime, &mediactl::core::config::Service) -> T,
) -> T {
    home.with_runtime(|runtime| {
        let service = runtime.config().unwrap().services().next().unwrap();
        work(service.app, runtime, service)
    })
}

#[test]
fn each_adapter_recognizes_its_own_app_and_no_other() {
    let fakes = [
        (App::Radarr, apps::arr("radarr")),
        (App::Sonarr, apps::arr("sonarr")),
        (App::Transmission, apps::transmission(true, 9)),
        (App::Jackett, apps::jackett()),
        (App::Flaresolverr, apps::flaresolverr()),
        (App::Plex, apps::plex()),
        (App::Tdarr, apps::tdarr(true)),
    ];
    for (expected, fake) in &fakes {
        let matches: Vec<App> = App::ALL
            .into_iter()
            .filter(|app| {
                let http = HttpClient::new(HttpSettings {
                    name: "candidate",
                    url: &fake.url,
                    proxy: None,
                    timeout: Duration::from_secs(1),
                    roots: None,
                    retry_reads: false,
                    redactor: Redactor::new(),
                })
                .unwrap();
                matches!(adapter(*app).fingerprint(&http), Ok(Some(_)))
            })
            .collect();
        assert_eq!(matches, [*expected]);
        for request in fake.seen() {
            for name in ["authorization", "x-api-key", "x-plex-token", "cookie"] {
                assert_eq!(
                    request.header(name),
                    None,
                    "{expected}: no credential is sent"
                );
            }
            assert!(!request.target.contains("apikey"));
        }
    }
}

#[test]
fn arr_reports_its_state() {
    let app = apps::arr("radarr");
    let good = Home::with_service("radarr", &app.url, &format!("api_key = \"{RADARR_KEY}\""));
    assert_eq!(check(&good).unwrap().as_deref(), Some("5.14.0.9383"));
    let report = report(&good).unwrap();
    assert_eq!(
        Value::Object(report.facts),
        json!({"queued": 3, "free_bytes": 2_500_000_000_000_u64})
    );
    assert_eq!(report.warnings, ["warning: Indexer is slow"]);
    let wrong = Home::with_service("radarr", &app.url, "api_key = \"wrong-key\"");
    assert_eq!(check(&wrong).unwrap_err().kind, ErrorKind::Auth);
    let missing = Home::with_service("radarr", &app.url, "");
    let error = check(&missing).unwrap_err();
    assert_eq!(error.kind, ErrorKind::NotConfigured);
    assert!(
        error
            .hint
            .unwrap()
            .contains("mediactl secret set radarr.api_key")
    );
}

#[test]
fn arr_warns_about_a_broken_queue_and_folder() {
    let app = FakeApp::routes(vec![
        (
            "GET /api/v3/system/status",
            Reply::json(&json!({"version": "4.0.1"})),
        ),
        ("GET /api/v3/health", Reply::json(&json!([]))),
        (
            "GET /api/v3/queue/status",
            Reply::json(&json!({"totalCount": 0, "errors": true, "warnings": true})),
        ),
        (
            "GET /api/v3/queue",
            Reply::json(&json!({"totalRecords": 0, "records": []})),
        ),
        (
            "GET /api/v3/rootfolder",
            Reply::json(&json!([{"path": "/tv", "accessible": false}])),
        ),
    ]);
    let report = report(&Home::with_service(
        "sonarr",
        &app.url,
        "api_key = \"sonarr-key\"",
    ))
    .unwrap();
    assert_eq!(
        report.warnings,
        [
            "the download queue has errors",
            "the root folder /tv is not accessible"
        ]
    );
    assert_eq!(report.facts["free_bytes"], Value::Null);
}

#[test]
fn a_queue_that_cannot_be_counted_is_not_an_empty_one() {
    let app = FakeApp::start(|request| match request.path() {
        "/api/v3/queue" => Reply::text(500, ""),
        _ => apps::arr_reply("sonarr", request),
    });
    let config = format!("api_key = \"{RADARR_KEY}\"");
    let report = report(&Home::with_service("sonarr", &app.url, &config)).unwrap();
    assert_eq!(report.facts["queued"], Value::Null);
    assert!(
        report.warnings[1].starts_with("the download queue was not counted: "),
        "{:?}",
        report.warnings
    );
}

/// The old Transmission locks everybody out after 100 calls without a good login.
#[test]
fn a_transmission_that_refuses_the_login_is_asked_once() {
    let app = apps::transmission(false, 9);
    let home = Home::with_service("transmission", &app.url, "");
    for argv in [&["status"][..], &["doctor"], &["torrents"]] {
        let before = app.seen().len();
        home.run(argv);
        assert_eq!(app.seen().len() - before, 1, "{argv:?}");
    }
}

fn transmission_home(app: &FakeApp, password: &str) -> Home {
    Home::with_config(&apps::transmission_config(&app.url, password))
}

#[test]
fn transmission_speaks_both_protocols() {
    for (is_json_rpc, version) in [(true, "4.1.0"), (false, "3.00")] {
        let app = apps::transmission(is_json_rpc, 9);
        let report = report(&transmission_home(&app, TRANSMISSION_PASSWORD)).unwrap();
        assert_eq!(report.version.as_deref(), Some(version));
        assert_eq!(report.facts["active"], 2);
        assert_eq!(report.facts["down_bytes_per_second"], 1_500_000);
        let names: Vec<Value> = app.seen()[1..]
            .iter()
            .map(|request| request.json()["method"].clone())
            .collect();
        let expected = if is_json_rpc {
            ["session_get", "session_stats"]
        } else {
            ["session-get", "session-stats"]
        };
        assert_eq!(names, expected);
    }
}

#[test]
fn transmission_renews_an_expired_session_and_writes_once() {
    let app = apps::transmission(true, 1);
    let good = transmission_home(&app, TRANSMISSION_PASSWORD);
    on_service(&good, |_, runtime, service| {
        let client = TransmissionClient::connect(runtime, service).unwrap();
        client.read(runtime, "session-get", &json!({})).unwrap();
        // The session of the first call is over now.
        client
            .write(runtime, "torrent-start", &json!({"ids": [1]}), None)
            .unwrap();
        let error = client.write(runtime, "nope", &json!({}), None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Rejected);
        assert!(error.message.contains("Method not found"));
    });
    let accepted = app
        .seen()
        .iter()
        .filter(|request| {
            request
                .body
                .windows(13)
                .any(|part| part == b"torrent_start")
        })
        .map(|request| {
            request
                .header("x-transmission-session-id")
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    assert_eq!(
        accepted,
        ["session-0000000000000001", "session-0000000000000002"],
        "the first one was refused with 409"
    );
}

#[test]
fn transmission_explains_a_wrong_login_and_a_wrong_path() {
    let app = apps::transmission(true, 9);
    assert_eq!(
        check(&transmission_home(&app, "wrong-password"))
            .unwrap_err()
            .kind,
        ErrorKind::Auth
    );
    let page = FakeApp::start(|_| Reply::redirect("/transmission/web/"));
    let error = check(&Home::with_service("transmission", &page.url, "")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::BadResponse);
    assert!(error.hint.unwrap().contains("/transmission/rpc"));
}

#[test]
fn jackett_errors_with_status_200_are_errors() {
    let app = apps::jackett();
    let wrong = Home::with_service("jackett", &app.url, "api_key = \"wrong-key\"");
    let error = check(&wrong).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(!format!("{error:?}").contains("wrong-key"));
    let good = Home::with_service("jackett", &app.url, &format!("api_key = \"{JACKETT_KEY}\""));
    assert_eq!(check(&good).unwrap(), None);
    assert_eq!(report(&good).unwrap().facts["indexers"], 2);
    let page = FakeApp::start(|_| Reply::html());
    let error = check(&Home::with_service(
        "jackett",
        &page.url,
        "api_key = \"some-key\"",
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::BadResponse);
}

#[test]
fn jackett_admin_logs_in_and_hides_the_cookie() {
    let app = apps::jackett();
    let secrets =
        |password: &str| format!("api_key = \"{JACKETT_KEY}\"\nadmin_password = \"{password}\"");
    let good = Home::with_service("jackett", &app.url, &secrets(ADMIN_PASSWORD));
    assert_eq!(check(&good).unwrap().as_deref(), Some("0.22.1000"));
    on_service(&good, |_, runtime, service| {
        JackettAdmin::login(runtime, service).unwrap();
        assert!(runtime.redactor.finds_secret("x cookie-0123456789 x"));
        assert!(
            JackettClient::new(runtime, service)
                .unwrap()
                .torznab(&[("t", "nope")])
                .is_err()
        );
    });
    let wrong = Home::with_service("jackett", &app.url, &secrets("wrong-password"));
    let error = check(&wrong).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.hint.unwrap().contains("jackett.admin_password"));
}

#[test]
fn a_jackett_without_a_password_tells_its_version_and_a_locked_one_gets_no_password() {
    let key = format!("api_key = \"{JACKETT_KEY}\"");
    let open = apps::open_jackett();
    let free = Home::with_service("jackett", &open.url, &key);
    assert_eq!(check(&free).unwrap().as_deref(), Some("0.22.1000"));
    let found = report(&free).unwrap();
    assert_eq!(
        (found.version.as_deref(), found.version_note),
        (Some("0.22.1000"), None)
    );

    for password in [ADMIN_PASSWORD, "wrong-password"] {
        let locked = apps::jackett();
        let secrets = format!("{key}\nadmin_password = \"{password}\"");
        let found = report(&Home::with_service("jackett", &locked.url, &secrets)).unwrap();
        assert_eq!((found.version, &found.facts["indexers"]), (None, &2.into()));
        assert!(found.version_note.unwrap().contains("mediactl doctor"));
        let posts = locked.seen();
        assert!(posts.iter().all(|request| request.method == "GET"));
    }

    // A page that breaks behind a working search is no problem of Jackett, and is said.
    let broken = FakeApp::start(|request| match request.path() {
        "/UI/Login" => Reply::text(500, "gone"),
        _ => Reply::text(200, "<indexers/>"),
    });
    let half = Home::with_service("jackett", &broken.url, &key);
    let found = report(&half).unwrap();
    assert_eq!(found.version, None);
    assert!(found.version_note.is_some());
    assert_eq!(check(&half).unwrap(), None);
}

#[test]
fn plex_counts_only_video_transcodes() {
    let app = apps::plex();
    let good = Home::with_service("plex", &app.url, &format!("token = \"{PLEX_TOKEN}\""));
    assert_eq!(check(&good).unwrap().as_deref(), Some("1.41.0.8992"));
    let report = report(&good).unwrap();
    assert_eq!(
        Value::Object(report.facts),
        json!({"streams": 3, "transcoding": 1})
    );
    assert_eq!(
        check(&Home::with_service(
            "plex",
            &app.url,
            "token = \"guest-token\""
        ))
        .unwrap_err()
        .kind,
        ErrorKind::Auth
    );
    let empty = FakeApp::routes(vec![
        (
            "GET /status/sessions",
            Reply::json(&json!({"MediaContainer": {"size": 0}})),
        ),
        (
            "GET /identity",
            Reply::json(&json!({"MediaContainer": {"version": "1.40"}})),
        ),
    ]);
    let facts = self::report(&Home::with_service(
        "plex",
        &empty.url,
        "token = \"plex-token\"",
    ))
    .unwrap()
    .facts;
    assert_eq!(facts["streams"], 0);
}

#[test]
fn tdarr_needs_its_key_only_with_a_login() {
    let open = apps::tdarr(false);
    let without_key = report(&Home::with_service("tdarr", &open.url, "")).unwrap();
    assert_eq!(
        Value::Object(without_key.facts),
        json!({"nodes": 2, "active_jobs": 2, "paused_nodes": ["cpu"]})
    );
    let closed = apps::tdarr(true);
    assert_eq!(
        check(&Home::with_service("tdarr", &closed.url, ""))
            .unwrap_err()
            .kind,
        ErrorKind::Auth
    );
    let good = Home::with_service("tdarr", &closed.url, &format!("api_key = \"{TDARR_KEY}\""));
    assert_eq!(check(&good).unwrap().as_deref(), Some("2.35.02"));
}

#[test]
fn flaresolverr_must_say_its_name() {
    let app = apps::flaresolverr();
    assert_eq!(
        check(&Home::with_service("flaresolverr", &app.url, ""))
            .unwrap()
            .as_deref(),
        Some("3.3.21")
    );
    let other = FakeApp::start(|_| Reply::json(&json!({"msg": "hello"})));
    let error = check(&Home::with_service("flaresolverr", &other.url, "")).unwrap_err();
    assert_eq!(error.kind, ErrorKind::BadResponse);
}
