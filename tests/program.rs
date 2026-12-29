//! What only the real program shows: processes, pipes, the environment and a panic.

mod support;

use std::io::Read as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use mediactl::core::interrupt;
use nix::errno::Errno;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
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

const INSIDE: &str = "MEDIACTL_TEST_INSIDE";

/// Runs one test of this file again, in a process of its own. The panic hook and signals belong to a whole process.
fn run_inside(test: &str) -> Output {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(INSIDE, "1")
        .output()
        .unwrap()
}

#[test]
fn a_panic_prints_no_data() {
    if std::env::var_os(INSIDE).is_some() {
        let secret = "hunter2-long";
        std::process::exit(i32::from(mediactl::guarded(|| {
            panic!("the key is {secret}")
        })));
    }
    let output = run_inside("a_panic_prints_no_data");
    assert_eq!(output.status.code(), Some(1));
    let err = text(&output.stderr);
    assert!(
        err.starts_with("internal error at tests/program.rs:"),
        "{err}"
    );
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(!text(&output.stdout).contains("hunter2"));
}

/// Starts the program with a secret command that never ends, and waits until that command runs.
fn start_with_hanging_secret(home: &Home, hang: &str) -> (std::process::Child, i32) {
    let marker = home.directory.path().join("child");
    home.add_program(
        "hang",
        &format!(
            "echo $$ > '{0}.new'; mv '{0}.new' '{0}'; {hang}",
            marker.display()
        ),
    );
    home.write_config("version = 1\n[services.radarr]\nurl = \"http://127.0.0.1:1\"\napi_key = { command = [\"hang\"] }\n");
    let program = home.program(&["status"]).spawn().unwrap();
    let started = Instant::now();
    while !marker.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the command did not start"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let child = std::fs::read_to_string(&marker)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    (program, child)
}

#[test]
fn a_signal_stops_the_child_and_then_the_program() {
    // Under `nohup` the tests ignore SIGHUP, and a program inherits that. A signal with a handler starts as usual there.
    let is_hangup = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(signal_hook::consts::SIGHUP, is_hangup).unwrap();
    // The last one closes its pipes and still runs.
    for (signal, code, hang) in [
        (Signal::SIGINT, 130, "sleep 25"),
        (Signal::SIGTERM, 143, "sleep 25"),
        (Signal::SIGINT, 130, "exec >&- 2>&-; sleep 25"),
        #[cfg(target_os = "linux")]
        (Signal::SIGHUP, 129, "sleep 25"),
    ] {
        let home = Home::new();
        let (program, child) = start_with_hanging_secret(&home, hang);
        if hang.starts_with("exec") {
            // Long enough to see the closed pipes and to wait for the end of the child.
            std::thread::sleep(Duration::from_millis(500));
        }
        let sent = Instant::now();
        kill(Pid::from_raw(program.id().cast_signed()), signal).unwrap();
        let output = program.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{:?}", output.status);
        assert!(
            sent.elapsed() < Duration::from_secs(10),
            "{:?}",
            sent.elapsed()
        );
        assert_eq!(text(&output.stdout), "");
        // The group of the child is gone, with the `sleep` that it started.
        while killpg(Pid::from_raw(child), None) != Err(Errno::ESRCH) {
            assert!(
                sent.elapsed() < Duration::from_secs(15),
                "the child still runs"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn nohup_still_works() {
    let app = FakeApp::start(|request| {
        Reply::Slow(
            Duration::from_millis(700),
            Box::new(support::apps::arr_reply("radarr", request)),
        )
    });
    let mut home = radarr(&app);
    home.set_env("KEY", RADARR_KEY);
    // What nohup does, without its file for the output.
    let program = Command::new("/bin/sh")
        .args(["-c", "trap '' HUP; exec \"$0\" doctor"])
        .arg(env!("CARGO_BIN_EXE_mediactl"))
        .env_clear()
        .envs(home.env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    while app.seen().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    kill(Pid::from_raw(program.id().cast_signed()), Signal::SIGHUP).unwrap();
    let output = program.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{:?}", output.status);
}

/// Such a parent leaves the kernel to reap its children, and the programs that it starts inherit that.
#[test]
fn a_parent_that_ignores_the_end_of_its_children_changes_nothing() {
    let home = Home::with_config(
        "[checks.bad]\ncommand = [\"bad\"]\n[checks.good]\ncommand = [\"good\"]\n[checks.inherits]\ncommand = [\"inherits\"]\n",
    );
    home.add_program("bad", "echo broken; exit 3");
    home.add_program("good", "echo fine");
    // Bit 17 is SIGCHLD.
    home.add_program(
        "inherits",
        "[ -e /proc/self/status ] || exit 0; mask=$(sed -n 's/^SigIgn:[[:space:]]*//p' /proc/$$/status); [ $((0x$mask >> 16 & 1)) = 0 ]",
    );
    let started = Instant::now();
    // Not a shell: some of them do not pass an ignored SIGCHLD on.
    let output = Command::new("/usr/bin/perl")
        .args(["-e", "$SIG{CHLD} = 'IGNORE'; exec @ARGV"])
        .args([env!("CARGO_BIN_EXE_mediactl"), "check"])
        .env_clear()
        .envs(home.env())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(output.status.code(), Some(20), "{}", text(&output.stderr));
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let codes: Vec<&Value> = ["bad", "good", "inherits"]
        .iter()
        .map(|name| {
            let mut items = result["items"].as_array().unwrap().iter();
            &items.find(|item| item["name"] == *name).unwrap()["exit_code"]
        })
        .collect();
    assert_eq!(codes, [&json!(3), &json!(0), &json!(0)], "{result}");
}

#[test]
fn a_signal_during_a_request_ends_the_program_at_once() {
    // To wait for the answer would take longer than the limit below.
    let app = FakeApp::start(|_| Reply::Slow(Duration::from_secs(25), Box::new(Reply::dropped())));
    let mut home = radarr(&app);
    home.set_env("KEY", RADARR_KEY);
    let program = home.program(&["status"]).spawn().unwrap();
    let started = Instant::now();
    while app.seen().is_empty() {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    let sent = Instant::now();
    kill(Pid::from_raw(program.id().cast_signed()), Signal::SIGTERM).unwrap();
    let output = program.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(143));
    assert!(
        sent.elapsed() < Duration::from_secs(10),
        "{:?}",
        sent.elapsed()
    );
}

#[test]
fn a_signal_ends_a_pause_early_and_the_caller_can_finish() {
    if std::env::var_os(INSIDE).is_some() {
        interrupt::listen().unwrap();
        assert!(interrupt::pause(Duration::from_millis(1)));
        let sender = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            kill(Pid::this(), Signal::SIGTERM).unwrap();
        });
        let started = Instant::now();
        assert!(!interrupt::pause(Duration::from_secs(20)));
        assert!(started.elapsed() < Duration::from_secs(5));
        sender.join().unwrap();
        println!("finished");
        std::process::exit(interrupt::exit_code().unwrap().into());
    }
    let output = run_inside("a_signal_ends_a_pause_early_and_the_caller_can_finish");
    assert_eq!(output.status.code(), Some(143), "{}", text(&output.stderr));
    assert!(text(&output.stdout).contains("finished"));
}

#[test]
fn parallel_init_keeps_every_service() {
    let home = Home::new();
    std::thread::scope(|scope| {
        for number in 1..=8 {
            let home = &home;
            scope.spawn(move || {
                let add = format!("radarr-{number}=http://127.0.0.1:1");
                let output = home
                    .program(&["init", "--no-discover", "--add", &add])
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{}", text(&output.stderr));
            });
        }
    });
    let config = home.config_text();
    for number in 1..=8 {
        assert!(
            config.contains(&format!("[services.radarr-{number}]")),
            "{config}"
        );
    }
}

#[test]
fn a_shell_can_load_the_completions_from_a_pipe() {
    let home = Home::new();
    // eval instead of `source <(...)`, which does nothing in the old bash of macOS.
    let output = Command::new("/bin/bash")
        .args([
            "-c",
            "eval \"$(\"$0\" completions bash)\" && complete -p mediactl",
        ])
        .arg(env!("CARGO_BIN_EXE_mediactl"))
        .env("HOME", home.directory.path())
        .output()
        .unwrap();
    assert!(
        text(&output.stdout).contains("mediactl"),
        "{}",
        text(&output.stderr)
    );
}
