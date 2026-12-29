//! `api`: any request, but only to the configured app, sent once, and with every secret hidden in the answer.

mod support;

use serde_json::{Value, json};
use support::apps::{
    self, ADMIN_PASSWORD, JACKETT_KEY, PLEX_TOKEN, RADARR_KEY, TDARR_KEY, TRANSMISSION_PASSWORD,
};
use support::home::write;
use support::{FakeApp, Home, Reply};

fn radarr(app: &FakeApp) -> Home {
    Home::with_service("radarr", &app.url, &format!("api_key = \"{RADARR_KEY}\""))
}

/// Radarr shows the key of Jackett in the address of an indexer, for example.
#[test]
fn an_answer_does_not_show_the_secret_of_another_service() {
    let app =
        FakeApp::start(|_| Reply::json(&json!({"note": format!("see /x/{JACKETT_KEY}/feed")})));
    let home = Home::with_config(&format!(
        "[services.radarr]\nurl = \"{}\"\napi_key = \"{RADARR_KEY}\"\n[services.jackett]\nenabled = false\nurl = \"http://127.0.0.1:1\"\napi_key = \"{JACKETT_KEY}\"\n",
        app.url
    ));
    let run = home.run(&["api", "radarr", "indexer"]);
    assert_eq!(run.json["note"], "see /x/<redacted>/feed");
}

/// Each service has a command for its secret that leaves a file when it runs.
#[test]
fn read_only_refuses_before_a_secret_is_read_and_before_anything_is_sent() {
    let app = echo();
    let apps = [
        ("radarr", "api_key"),
        ("sonarr", "api_key"),
        ("jackett", "api_key"),
        ("plex", "token"),
        ("tdarr", "api_key"),
        ("transmission", "password"),
    ];
    let with_secret = apps.map(|(name, field)| {
        format!(
            "[services.{name}]\nurl = \"{}\"\n{field} = {{ command = [\"give-secret\"] }}\n",
            app.url
        )
    });
    let config = format!(
        "[services.flaresolverr]\nurl = \"{}\"\n{}",
        app.url,
        with_secret.concat()
    );
    let home = Home::with_config(&config);
    home.add_program("give-secret", "touch \"$0.ran\"; echo some-secret-value");
    let ran = home.directory.path().join("bin/give-secret.ran");
    for argv in [
        &["plex", "library/sections/1/refresh"][..],
        &["plex", "library/metadata/1?checkFiles=1"],
        &["radarr", "indexer/test"],
        &["radarr", "movie/%2e%2e/command"],
        &["radarr", "movie", "-X", "DELETE"],
        &["radarr", "command", "-d", "{\"name\": \"RescanMovie\"}"],
        &["sonarr", "//series"],
        &["jackett", "api/v2.0/indexers/all/results/torznab?t=search"],
        &["transmission", "session-set", "-d", "{}"],
        &[
            "tdarr",
            "cruddb",
            "-d",
            "{\"data\": {\"collection\": \"FileJSONDB\", \"mode\": \"removeAll\"}}",
        ],
        &["flaresolverr", "v1", "-d", "{\"cmd\": \"sessions.create\"}"],
        // The file is not even opened.
        &["radarr", "command", "-d", "@no-such-file"],
    ] {
        // The option counts wherever it stands.
        for before in [true, false] {
            let argv = if before {
                [&["api", "--read-only"], argv].concat()
            } else {
                [&["api"], argv, &["--read-only"]].concat()
            };
            let run = home.run(&argv);
            assert_eq!(run.kind(), "usage", "{argv:?}");
            assert!(run.err.contains("--read-only refused"), "{}", run.err);
        }
    }
    assert!(!ran.exists(), "a secret was read");
    assert_eq!(app.lines(), Vec::<String>::new());
}

#[test]
fn read_only_sends_what_is_known_to_read() {
    let app = echo();
    let run = radarr(&app).run(&["api", "--read-only", "radarr", "movie?tmdbId=603"]);
    assert_eq!((run.code, &run.json["ok"]), (0, &json!(true)));
    let tdarr = Home::with_service("tdarr", &app.url, &format!("api_key = \"{TDARR_KEY}\""));
    let body = "{\"data\": {\"collection\": \"FileJSONDB\", \"mode\": \"getAll\"}}";
    let run = tdarr.run(&["api", "tdarr", "cruddb", "--read-only", "-d", body]);
    assert_eq!(run.code, 0, "{}", run.err);
    assert_eq!(
        app.lines(),
        [
            "GET /api/v3/movie?tmdbId=603".to_owned(),
            "POST /api/v2/cruddb {\"data\":{\"collection\":\"FileJSONDB\",\"mode\":\"getAll\"}}"
                .to_owned(),
        ]
    );

    let transmission = apps::transmission(true, 9);
    let url = format!("{}/transmission/rpc", transmission.url);
    let login = format!("username = \"admin\"\npassword = \"{TRANSMISSION_PASSWORD}\"");
    let run = Home::with_service("transmission", &url, &login).run(&[
        "api",
        "transmission",
        "session-get",
        "--read-only",
        "-d",
        "{\"fields\": [\"version\"]}",
    ]);
    assert_eq!(run.code, 0, "{}", run.err);
}

/// It could be the file with the secrets, and `--read-only` runs without a question.
#[test]
fn a_read_only_call_sends_no_file() {
    let app = apps::tdarr(false);
    let home = Home::with_service("tdarr", &app.url, "");
    let run = home.run(&[
        "api",
        "tdarr",
        "client/jobs",
        "--read-only",
        "-d",
        "@config.toml",
    ]);
    assert_eq!(run.code, 2, "{}", run.err);
    assert!(run.err.contains("takes no file"), "{}", run.err);
    assert!(app.lines().is_empty(), "{:?}", app.lines());
}

fn echo() -> FakeApp {
    FakeApp::start(|_| Reply::json(&json!({"ok": true})))
}

#[test]
fn each_app_gets_its_path_and_its_credential() {
    for (name, secret, path, line, header) in [
        (
            "radarr",
            format!("api_key = \"{RADARR_KEY}\""),
            "movie?tmdbId=603",
            "GET /api/v3/movie?tmdbId=603",
            ("x-api-key", RADARR_KEY),
        ),
        (
            "radarr",
            format!("api_key = \"{RADARR_KEY}\""),
            "calendar?start=2026-01-01T00:00:00Z",
            "GET /api/v3/calendar?start=2026-01-01T00:00:00Z",
            ("x-api-key", RADARR_KEY),
        ),
        (
            "tdarr",
            format!("api_key = \"{TDARR_KEY}\""),
            "x?a=b:c",
            "GET /api/v2/x?a=b:c",
            ("x-api-key", TDARR_KEY),
        ),
        (
            "sonarr",
            format!("api_key = \"{RADARR_KEY}\""),
            "/api/v3/series",
            "GET /api/v3/series",
            ("x-api-key", RADARR_KEY),
        ),
        (
            "radarr",
            format!("api_key = \"{RADARR_KEY}\""),
            "ping",
            "GET /ping",
            ("x-api-key", RADARR_KEY),
        ),
        (
            "radarr",
            format!("api_key = \"{RADARR_KEY}\""),
            "pingx",
            "GET /api/v3/pingx",
            ("x-api-key", RADARR_KEY),
        ),
        (
            "tdarr",
            format!("api_key = \"{TDARR_KEY}\""),
            "get-nodes",
            "GET /api/v2/get-nodes",
            ("x-api-key", TDARR_KEY),
        ),
        (
            "plex",
            format!("token = \"{PLEX_TOKEN}\""),
            "/library/sections",
            "GET /library/sections",
            ("x-plex-token", PLEX_TOKEN),
        ),
        (
            "flaresolverr",
            String::new(),
            "health",
            "GET /health",
            ("accept", "application/json"),
        ),
    ] {
        let app = echo();
        let run = Home::with_service(name, &app.url, &secret).run(&["api", name, path]);
        assert_eq!(
            (run.code, &run.json),
            (0, &json!({"ok": true})),
            "{}",
            run.err
        );
        assert_eq!(app.lines(), [line]);
        assert_eq!(app.seen()[0].header(header.0), Some(header.1));
    }
}

#[test]
fn a_body_is_sent_exactly_and_once() {
    let app = echo();
    let home = radarr(&app);
    let file = home.directory.path().join("body.json");
    write(&file, "{\"from\": \"file\"}", 0o600);
    let at_file = format!("@{}", file.display());
    home.run(&["api", "radarr", "command", "-d", r#"{"name":"RssSync"}"#]);
    home.run(&["api", "radarr", "tag/1", "-X", "put", "--data", &at_file]);
    home.pipe(&["api", "radarr", "x", "-d", "-"], "{\"from\":\"stdin\"}");
    home.run(&["api", "radarr", "tag/1", "-X", "DELETE"]);
    assert_eq!(
        app.lines(),
        [
            r#"POST /api/v3/command {"name":"RssSync"}"#,
            r#"PUT /api/v3/tag/1 {"from":"file"}"#,
            r#"POST /api/v3/x {"from":"stdin"}"#,
            "DELETE /api/v3/tag/1",
        ]
    );
}

#[test]
fn a_request_that_must_not_be_sent_is_not_sent() {
    let (app, other) = (echo(), echo());
    let home = radarr(&app);
    let absolute = format!("{}/x", other.url);
    let relative = absolute.trim_start_matches("http:");
    for argv in [
        &["api", "radarr", &absolute][..],
        &["api", "radarr", relative],
        &["api", "radarr", "../../x"],
        &["api", "radarr", "api/%2e%2e/%2E%2E/x"],
        &["api", "radarr", "\\\\host\\x"],
        &["api", "radarr", "x", "-X", "CONNECT"],
        &["api", "radarr", "x", "-d", "not json"],
        &["api", "radarr", "x", "-d", "@/no/such/file"],
        &[
            "api",
            "radarr",
            "x",
            "-d",
            r#"{"a":[{"apiKey":"<redacted>"}]}"#,
        ],
        &["api", "radarr", "x", "-d", ""],
    ] {
        let run = home.run(argv);
        assert_eq!((run.code, run.kind().as_str()), (2, "usage"), "{argv:?}");
        assert_eq!(run.out, "");
    }
    assert_eq!(home.run(&["api", "sonarr", "x"]).kind(), "not_configured");
    assert_eq!(app.connections() + other.connections(), 0);
}

#[test]
fn a_wrong_body_is_not_repeated() {
    let app = echo();
    let run = radarr(&app).pipe(
        &["api", "radarr", "x", "-d", "-"],
        "{\"password\": \"hunter2-long\"",
    );
    assert_eq!(run.kind(), "usage");
    assert!(!run.err.contains("hunter2"));
}

#[test]
fn secrets_in_the_answer_are_hidden() {
    let app = apps::arr("radarr");
    let home = radarr(&app);
    let run = home.run(&["api", "radarr", "config/host"]);
    assert_eq!(
        run.json,
        json!({"port": 7878, "apiKey": "<redacted>", "note": "use <redacted>"})
    );
    let text = home
        .run(&["api", "radarr", "config/host", "-o", "text"])
        .out;
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), run.json);
}

#[test]
fn a_secret_with_special_characters_is_hidden_in_every_form() {
    let password = r#"pä"ss%w+o/r d"#;
    let forms = [
        password.to_owned(),
        "p%C3%A4%22ss%25w%2Bo%2Fr%20d".to_owned(),
        "p%c3%a4%22ss%25w%2bo%2fr+d".to_owned(),
        "cMOkInNzJXcrby9yIGQ=".to_owned(),
        r#"p\u00e4\"ss%w+o/r d"#.to_owned(),
    ];
    let answer = json!({ "log": forms, "kept": "ordinary" });
    let app = FakeApp::start(move |_| Reply::json(&answer));
    let home = Home::with_service(
        "flaresolverr",
        &app.url,
        "headers = { X-Pass = { file = \"pass\" } }",
    );
    write(&home.config_dir().join("pass"), password, 0o600);
    // Not every byte may be in a header, but these may.
    let run = home.run(&["api", "flaresolverr", "x"]);
    assert_eq!(run.code, 0, "{}", run.err);
    let log: Vec<&str> = run.json["log"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap())
        .collect();
    assert_eq!(log[..3], ["<redacted>"; 3]);
    assert!(log[3].trim_end_matches('=') == "<redacted>", "{log:?}");
    assert_eq!(log[4], "<redacted>");
    assert_eq!(run.json["kept"], "ordinary");
}

#[test]
fn other_answers_are_wrapped() {
    let page = FakeApp::start(|_| Reply::html());
    let run = radarr(&page).run(&["api", "radarr", "x"]);
    assert_eq!(run.code, 0);
    assert_eq!(run.json["content_type"], "text/html");
    assert!(run.json["body"].as_str().unwrap().starts_with("<!DOCTYPE"));
    let empty = FakeApp::start(|_| Reply::text(200, ""));
    let run = radarr(&empty).run(&["api", "radarr", "x", "-X", "DELETE"]);
    assert_eq!(run.json, json!({"body": "", "content_type": "text/plain"}));
}

#[test]
fn a_failure_has_its_kind_and_is_never_tried_again() {
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::text(404, ""), "not_found"),
        (
            Reply::text(400, r#"[{"errorMessage":"Bad path"}]"#),
            "rejected",
        ),
        (Reply::text(503, ""), "unknown_outcome"),
        (Reply::dropped(), "unknown_outcome"),
        (Reply::slow(), "unknown_outcome"),
    ] {
        let app = FakeApp::start(move |_| reply.clone());
        let run = radarr(&app).run(&["api", "radarr", "x"]);
        assert_eq!(run.kind(), kind);
        assert_eq!(run.out, "");
        assert_eq!(app.seen().len(), 1, "{kind}");
        // No command of mediactl shows what a raw call did.
        assert_eq!(
            run.err.contains("Look in radarr before you try again."),
            kind == "unknown_outcome"
        );
        assert_eq!(
            run.err.contains("mediactl secret set radarr."),
            kind == "auth"
        );
    }
    let run = Home::with_service("radarr", "http://127.0.0.1:1", "api_key = \"abcdef\"")
        .run(&["api", "radarr", "x", "-X", "POST"]);
    assert_eq!(run.kind(), "unreachable", "nothing was sent");
}

#[test]
fn transmission_takes_an_rpc_method() {
    let app = apps::transmission(true, 9);
    let secrets = format!("username = \"admin\"\npassword = \"{TRANSMISSION_PASSWORD}\"");
    let home = Home::with_service(
        "transmission",
        &format!("{}/transmission/rpc", app.url),
        &secrets,
    );
    let run = home.run(&[
        "api",
        "transmission",
        "session_get",
        "-d",
        r#"{"fields":["version"]}"#,
    ]);
    assert_eq!(run.json, json!({"version": "4.1.0 (abc)"}));
    let sent = app.seen().pop().unwrap();
    assert_eq!(
        (sent.method.as_str(), sent.target.as_str(), sent.json()),
        (
            "POST",
            "/transmission/rpc",
            json!({"jsonrpc": "2.0", "id": 1, "method": "session_get", "params": {"fields": ["version"]}})
        )
    );
    let count = app.connections();
    assert_eq!(
        home.run(&["api", "transmission", "session_get", "-X", "GET"])
            .kind(),
        "usage"
    );
    assert_eq!(
        home.run(&["api", "transmission", "session_get", "-d", "[1]"])
            .kind(),
        "usage"
    );
    assert_eq!(app.connections(), count);
    assert_eq!(
        home.run(&["api", "transmission", "nope"]).kind(),
        "rejected"
    );
}

#[test]
fn jackett_gets_its_key_in_the_query() {
    let app = apps::jackett();
    let home = Home::with_service("jackett", &app.url, &format!("api_key = \"{JACKETT_KEY}\""));
    let path = "/api/v2.0/indexers/all/results/torznab/api?t=indexers";
    let run = home.run(&["api", "jackett", path]);
    assert!(run.json["body"].as_str().unwrap().contains("<indexer id="));
    assert_eq!(app.lines(), [format!("GET {path}&apikey={JACKETT_KEY}")]);
    let refused = home.run(&[
        "api",
        "jackett",
        "/api/v2.0/indexers/all/results/torznab/api?t=nope",
    ]);
    assert_eq!(refused.kind(), "rejected");
}

#[test]
fn a_plex_path_that_starts_with_a_colon_works() {
    let app = echo();
    let home = Home::with_service("plex", &app.url, &format!("token = \"{PLEX_TOKEN}\""));
    for path in [":/prefs", "/:/prefs", ":/timeline?ratingKey=1"] {
        assert_eq!(home.run(&["api", "plex", path]).code, 0, "{path}");
    }
    assert_eq!(
        app.lines(),
        [
            "GET /:/prefs",
            "GET /:/prefs",
            "GET /:/timeline?ratingKey=1"
        ]
    );
}

#[test]
fn the_management_api_of_jackett_gets_the_login() {
    let app = apps::jackett();
    let secrets = format!("api_key = \"{JACKETT_KEY}\"\nadmin_password = \"{ADMIN_PASSWORD}\"");
    let admin = Home::with_service("jackett", &app.url, &secrets);
    for path in ["api/v2.0/server/config", "/api/v2.0/server/config"] {
        let run = admin.run(&["api", "jackett", path]);
        assert_eq!(
            run.json,
            json!({"app_version": "0.22.1000", "api_key": "<redacted>"}),
            "{}",
            run.err
        );
        let sent = app.seen().pop().unwrap();
        assert_eq!(sent.target, "/api/v2.0/server/config", "it needs no key");
    }
    let before = app.seen().len();
    let search = "api/v2.0/indexers/all/results/torznab/api?t=indexers";
    assert_eq!(admin.run(&["api", "jackett", search]).code, 0);
    let seen = app.seen();
    assert_eq!(seen.len(), before + 1, "a search needs no login");
    assert_eq!(seen[before].header("cookie"), None);
}

#[test]
fn a_missing_jackett_password_is_named() {
    let locked = apps::jackett();
    let closed = FakeApp::start(|_| Reply::text(401, ""));
    for app in [&locked, &closed] {
        let home = Home::with_service("jackett", &app.url, &format!("api_key = \"{JACKETT_KEY}\""));
        let run = home.run(&["api", "jackett", "api/v2.0/server/config"]);
        assert_eq!(run.kind(), "not_configured");
        assert!(
            run.hint().contains("jackett.admin_password"),
            "{}",
            run.hint()
        );
    }
}

#[test]
fn a_jackett_without_a_password_needs_none() {
    let app = apps::open_jackett();
    let home = Home::with_service("jackett", &app.url, &format!("api_key = \"{JACKETT_KEY}\""));
    let run = home.run(&["api", "jackett", "api/v2.0/server/config"]);
    assert_eq!(run.json["app_version"], "0.22.1000", "{}", run.err);
}
