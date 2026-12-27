//! What only the real program shows: processes, pipes, the environment and a panic.

mod support;

use std::io::Read as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::apps::{self, RADARR_KEY};
use support::{FakeApp, Home, Reply, feed};

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn error_of(output: &Output) -> Value {
    let err = text(&output.stderr);
    let line: Value = serde_json::from_str(err.lines().last().unwrap()).unwrap();
    line["error"].clone()
}

fn radarr(app: &FakeApp) -> Home {
    Home::with_config(&format!(
        "[services.radarr]\nurl = \"{}\"\napi_key = {{ env = \"KEY\" }}\n",
        app.url
    ))
}

#[test]
fn a_usage_error_in_a_pipe_is_json() {
    let output = Home::new().program(&["status", "--nope"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(text(&output.stdout), "");
    assert_eq!(error_of(&output)["kind"], "usage");
}

#[test]
fn it_prints_its_version() {
    let output = Home::new().program(&["--version"]).output().unwrap();
    assert_eq!(
        text(&output.stdout),
        concat!("mediactl ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

#[test]
fn proxies_of_the_environment_and_redirects_get_no_connection() {
    let (app, elsewhere) = (
        apps::arr("radarr"),
        FakeApp::start(|_| Reply::json(&json!({}))),
    );
    let mut home = radarr(&app);
    home.set_env("KEY", RADARR_KEY);
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        home.set_env(name, &elsewhere.url);
        home.set_env(&name.to_lowercase(), &elsewhere.url);
    }
    let output = home.program(&["status"]).output().unwrap();
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["ok"], true, "{status}");
    assert!(!app.seen().is_empty());

    let target = format!("{}/stolen", elsewhere.url);
    let moved = FakeApp::start(move |_| Reply::redirect(&target));
    let mut home = radarr(&moved);
    home.set_env("KEY", RADARR_KEY);
    let output = home.program(&["api", "radarr", "movie"]).output().unwrap();
    assert_eq!(error_of(&output)["kind"], "bad_response");
    assert_eq!(moved.seen().len(), 1);
    assert_eq!(elsewhere.connections(), 0);
}

#[test]
fn parallel_secret_set_keeps_every_value() {
    let names: Vec<String> = (1..=8).map(|number| format!("radarr-{number}")).collect();
    let services: Vec<String> = names
        .iter()
        .map(|name| format!("[services.{name}]\nurl = \"http://127.0.0.1:1\"\n"))
        .collect();
    let home = Home::with_config(&services.concat());
    std::thread::scope(|scope| {
        for name in &names {
            let home = &home;
            scope.spawn(move || {
                let field = format!("{name}.api_key");
                let output = feed(
                    &mut home.program(&["secret", "set", &field]),
                    &format!("key-of-{name}"),
                );
                assert!(output.status.success(), "{}", text(&output.stderr));
            });
        }
    });
    let store = std::fs::read_to_string(home.config_dir().join("secrets.json")).unwrap();
    let store: Value = serde_json::from_str(&store).unwrap();
    for name in &names {
        assert_eq!(store[format!("{name}.api_key")], format!("key-of-{name}"));
    }
}

/// Runs with a pipe on stdin that stays open and silent, as under a service manager or an agent.
fn run_with_silent_stdin(command: &mut Command) -> Output {
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    let silent = child.stdin.take();
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(20) {
            child.kill().unwrap();
            panic!("it waits for input");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(silent);
    child.wait_with_output().unwrap()
}

#[test]
fn init_without_a_terminal_never_waits_for_input() {
    let home = Home::new();
    let bare = run_with_silent_stdin(&mut home.program(&["init"]));
    assert_eq!(bare.status.code(), Some(11));
    assert_eq!(error_of(&bare)["kind"], "input_required");
    let add = [
        "init",
        "--no-discover",
        "--add",
        "radarr=http://127.0.0.1:1",
    ];
    let added = run_with_silent_stdin(&mut home.program(&add));
    assert!(added.status.success(), "{}", text(&added.stderr));
}

#[test]
fn a_reader_that_stops_early_is_not_an_error() {
    let mut child = Home::new().program(&["schema"]).spawn().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut [0; 10]).unwrap();
    drop(stdout);
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        (output.status.code(), output.status.signal()),
        (Some(0), None)
    );
    assert_eq!(text(&output.stderr), "");
}

/// The body runs in a second process, because the panic hook belongs to the whole process.
#[test]
fn a_panic_prints_no_data() {
    const INSIDE: &str = "MEDIACTL_TEST_PANIC";
    if std::env::var_os(INSIDE).is_some() {
        let secret = "hunter2-long";
        std::process::exit(i32::from(mediactl::guarded(|| {
            panic!("the key is {secret}")
        })));
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_panic_prints_no_data", "--nocapture"])
        .env(INSIDE, "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = text(&output.stderr);
    assert!(
        err.starts_with("internal error at tests/program.rs:"),
        "{err}"
    );
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(!text(&output.stdout).contains("hunter2"));
}
