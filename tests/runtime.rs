//! What a command gets around it: the keys of the config that change a connection, the clock, the terminal, and how a
//! result ends.

mod support;

use std::fs;
use std::time::Duration;

use mediactl::adapters::plex::PLEX_TV;
use mediactl::core::error::{Error, ErrorKind};
use mediactl::core::output::Outcome;
use mediactl::core::runtime::{Runtime, in_parallel};
use mediactl::core::secret::Secret;
use serde_json::json;
use support::apps::{self, PLEX_TOKEN, RADARR_KEY};
use support::home::write;
use support::{Clock, FakeApp, Home, Input, Reply};

fn add_test_authority(home: &Home) {
    let pem = include_str!("support/tls/ca.pem");
    write(&home.config_dir().join("ca.pem"), pem, 0o600);
}

#[test]
fn ca_file_is_beside_the_config_and_makes_a_certificate_trusted() {
    let app = FakeApp::start_tls("server", |request| apps::arr_reply("radarr", request));
    let service = format!(
        "[services.radarr]\nurl = \"{}\"\napi_key = \"{RADARR_KEY}\"\n",
        app.url
    );
    let home = Home::with_config(&service);
    assert_eq!(
        home.run(&["status"]).service("radarr")["problem"]["kind"],
        "tls"
    );
    home.write_config(&format!("version = 1\nca_file = \"ca.pem\"\n{service}"));
    add_test_authority(&home);
    let run = home.run(&["status"]);
    assert_eq!(run.service("radarr")["up"], true, "{}", run.out);
}

#[test]
fn the_proxy_and_the_headers_of_a_service_are_used() {
    let proxy = FakeApp::start(|_| Reply::json(&json!({"through": "proxy"})));
    let mut home = Home::with_config(&format!(
        "[services.flaresolverr]\nurl = \"http://app.example:8191\"\nproxy = \"{}\"\nheaders = {{ X-A = {{ env = \"HEADER\" }} }}\n",
        proxy.url
    ));
    home.set_env("HEADER", "the-header-value");
    let run = home.run(&["api", "flaresolverr", "health"]);
    assert_eq!(run.json, json!({"through": "proxy"}), "{}", run.err);
    let seen = proxy.seen();
    assert!(
        seen[0].target.contains("app.example:8191"),
        "{}",
        seen[0].target
    );
}

#[test]
fn a_header_of_the_config_is_sent_to_the_service() {
    let app = FakeApp::start(|_| Reply::json(&json!({})));
    let mut home = Home::with_config(&format!(
        "[services.flaresolverr]\nurl = \"{}\"\nheaders = {{ X-A = {{ env = \"HEADER\" }} }}\n",
        app.url
    ));
    home.set_env("HEADER", "the-header-value");
    home.run(&["api", "flaresolverr", "health"]);
    assert_eq!(app.seen()[0].header("x-a"), Some("the-header-value"));
}

#[test]
fn plex_tv_gets_the_token_and_nothing_else_of_the_service() {
    let plex_tv = FakeApp::start_tls("server", |_| Reply::json(&json!({"ok": true})));
    let server = FakeApp::start(|_| Reply::json(&json!({})));
    let mut home = Home::with_config(&format!(
        "ca_file = \"ca.pem\"\n[services.plex]\nurl = \"{0}\"\nproxy = \"{0}\"\ntoken = \"{PLEX_TOKEN}\"\nheaders = {{ X-A = {{ env = \"HEADER\" }} }}\n",
        server.url
    ));
    home.set_env("HEADER", "the-header-value");
    add_test_authority(&home);
    let input = Input {
        plex_tv: Some(plex_tv.url.clone()),
        ..Input::default()
    };
    let run = home.run_host(input, |host| {
        let runtime = Runtime::new(host, None);
        let service = runtime.config().unwrap().service("plex").unwrap();
        let token = Secret::new(PLEX_TOKEN, &runtime.redactor);
        let client = runtime.http_to(service, &runtime.plex_tv).unwrap();
        let answer = client
            .read("/api/servers")
            .secret_header("X-Plex-Token", &token)
            .send();
        assert_eq!(answer.unwrap().status, 200);
        let plain = runtime.http_to(service, &server.url);
        assert!(plain.is_err(), "the token never travels without TLS");
        0
    });
    assert_eq!(run.code, 0);
    let seen = plex_tv.seen();
    assert_eq!(seen[0].header("x-plex-token"), Some(PLEX_TOKEN));
    assert_eq!(seen[0].header("x-a"), None);
    assert_eq!(server.connections(), 0, "also not as a proxy");
    assert_eq!(PLEX_TV, "https://plex.tv");
}

#[test]
fn a_test_can_move_the_clock_and_end_a_series() {
    let clock = Clock::at("2026-01-01T00:00:00Z").with_pauses(2);
    let input = Input {
        clock: Some(&clock),
        ..Input::default()
    };
    let run = Home::new().run_host(input, |host| {
        let runtime = Runtime::new(host, None);
        loop {
            runtime
                .emit(&Outcome::new(json!(runtime.now().to_string()), ""))
                .unwrap();
            if !runtime.pause(Duration::from_secs(60)) {
                return mediactl::finish(&Outcome::nothing(), &runtime);
            }
        }
    });
    assert_eq!(
        run.out,
        "\"2026-01-01T00:00:00Z\"\n\"2026-01-01T00:01:00Z\"\n\"2026-01-01T00:02:00Z\"\n"
    );
    clock.set("2025-01-01T00:00:00Z");
    assert_eq!(clock.now().to_string(), "2025-01-01T00:00:00Z");
}

#[test]
fn a_partial_result_is_printed_before_its_error() {
    let run = Home::new().run_host(Input::default(), |host| {
        let outcome = Outcome::new(json!({"items": [{"id": 1, "changed": true}]}), "text")
            .with_error(Error::new(ErrorKind::Partial, "Only 1 of 2 was changed"));
        mediactl::finish(&outcome, &Runtime::new(host, None))
    });
    assert_eq!(run.code, 12);
    assert_eq!(run.json["items"][0]["changed"], true);
    assert_eq!(
        (run.kind().as_str(), run.err.lines().count()),
        ("partial", 1)
    );
}

#[test]
fn a_question_needs_a_terminal_for_the_answer_and_for_the_question() {
    let home = Home::with_config("[services.plex]\nurl = \"http://127.0.0.1:1\"\n");
    for (stdin_is_terminal, stderr_is_terminal) in [(true, false), (false, true)] {
        for argv in [&["secret", "set", "plex.token"][..], &["init"]] {
            let input = Input {
                stdin_is_terminal,
                stderr_is_terminal,
                hidden: vec![PLEX_TOKEN],
                ..Input::default()
            };
            let run = home.run_with(argv, input);
            assert_eq!(run.kind(), "input_required", "{argv:?}");
            assert_eq!(run.hidden_questions, Vec::<String>::new());
        }
    }
    assert!(!fs::exists(home.config_dir().join("secrets.json")).unwrap());
}

#[test]
fn output_of_others_hides_the_secrets_of_every_service() {
    let mut home = Home::with_config(
        "[services.radarr]\nurl = \"http://127.0.0.1:1\"\napi_key = { command = [\"give-key\"] }\n\
         [services.sonarr]\nurl = \"http://127.0.0.1:1\"\nenabled = false\nheaders = { X-A = { env = \"HEADER\" } }\n\
         [services.tdarr]\nurl = \"http://127.0.0.1:1\"\napi_key = { env = \"NOT_SET\" }\n",
    );
    home.add_program(
        "give-key",
        "echo run >> \"$HOME/runs\"; sleep 0.2; echo key-of-the-command",
    );
    home.set_env("HEADER", "the-header-value");
    home.set_env("MEDIACTL_SONARR_API_KEY", "key-of-the-environment");
    let run = home.run_host(Input::default(), |host| {
        let runtime = Runtime::new(host, None);
        let text = "key-of-the-command the-header-value key-of-the-environment";
        let shown = in_parallel(&[(); 3], |()| {
            runtime.hide_all_secrets().unwrap();
            runtime.redactor.text(text)
        });
        assert_eq!(shown, ["<redacted> <redacted> <redacted>"; 3]);
        0
    });
    assert_eq!(run.err.lines().count(), 1, "{}", run.err);
    assert!(run.err.contains("tdarr.api_key") && run.err.contains("is not hidden"));
    let runs = fs::read_to_string(home.directory.path().join("home/runs")).unwrap();
    assert_eq!(runs.lines().count(), 1, "the command runs once");
}

/// A dump of the headers has the login as Base64, and a command such as `logs` never connects to Transmission itself.
#[test]
fn what_is_made_from_a_secret_is_hidden_with_it() {
    let mut home = Home::with_config(
        "[services.transmission]\nurl = \"http://127.0.0.1:1\"\nusername = \"admin\"\npassword = { env = \"SEEDBOX\" }\n\
         [services.plex]\nurl = \"http://127.0.0.1:1\"\ntoken = { env = \"SEEDBOX\" }\nheaders = { X-Auth = { env = \"BEARER\" }, Authorization = { env = \"BASIC\" } }\n",
    );
    home.set_env("SEEDBOX", "transmission-pass/word");
    home.set_env("BEARER", "Bearer proxy-token-0123456789");
    home.set_env("BASIC", "Basic cHJveHk6cHJveHktcGFzcw==");
    home.with_runtime(|runtime| {
        runtime.hide_all_secrets().unwrap();
        for text in [
            r#"{"authorization": ["Basic YWRtaW46dHJhbnNtaXNzaW9uLXBhc3Mvd29yZA=="]}"#,
            "got YWRtaW46dHJhbnNtaXNzaW9uLXBhc3Mvd29yZA",
            "login admin:transmission-pass/word",
            r#"["proxy-token-0123456789"]"#,
            r#"["cHJveHk6cHJveHktcGFzcw"]"#,
            "login proxy:proxy-pass",
        ] {
            let shown = runtime.redactor.text(text);
            for part in ["YWRtaW46", "pass", "proxy-token", "cHJveHk6"] {
                assert!(!shown.contains(part), "{shown}");
            }
        }
    });
}
