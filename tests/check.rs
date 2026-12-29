//! `check`: the commands that the user put in the config.

mod support;

use std::fs;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use support::apps::{PLEX_TOKEN, RADARR_KEY};
use support::{Home, Run};

fn check<'r>(run: &'r Run, name: &str) -> &'r Value {
    let mut items = run.json["items"].as_array().unwrap().iter();
    items.find(|item| item["name"] == name).unwrap()
}

#[test]
fn a_check_passes_with_exit_code_0() {
    let home = Home::with_config("[checks.disk]\ncommand = [\"disk\", \"a b\", \"$HOME;id\"]\n");
    home.add_program("disk", "echo \"$# $1 $2\"; echo warning >&2");
    let run = home.run(&["check"]);
    assert_eq!((run.code, &run.json["ok"]), (0, &json!(true)));
    let disk = check(&run, "disk");
    assert_eq!(
        (&disk["passed"], &disk["exit_code"]),
        (&json!(true), &json!(0))
    );
    // The two outputs have no common order. There is no shell, so nothing is expanded.
    let output = disk["output"].as_str().unwrap();
    assert!(
        output.contains("2 a b $HOME;id") && output.contains("warning"),
        "{output}"
    );
    assert_eq!(
        (&disk["output_truncated"], &disk["problem"]),
        (&json!(false), &Value::Null)
    );
}

#[test]
fn one_failure_exits_20_and_hides_no_other_check() {
    let home = Home::with_config(
        "[checks.bad]\ncommand = [\"bad\"]\n[checks.good]\ncommand = [\"good\"]\n[checks.killed]\ncommand = [\"killed\"]\n[checks.missing]\ncommand = [\"no-such-program\"]\n[checks.slow]\ncommand = [\"slow\"]\ntimeout_seconds = 1\n",
    );
    home.add_program("bad", "echo broken; exit 3");
    home.add_program("good", "echo fine");
    home.add_program("killed", "kill -9 $$");
    home.add_program("slow", "echo started; sleep 20");
    let started = Instant::now();
    let run = home.run(&["check"]);
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!((run.code, &run.json["ok"]), (20, &json!(false)));
    assert!(run.err.is_empty(), "a complete report is not an error");
    for (name, passed, code, kind) in [
        ("bad", false, json!(3), Value::Null),
        ("good", true, json!(0), Value::Null),
        ("killed", false, Value::Null, json!("bad_response")),
        ("missing", false, Value::Null, json!("not_configured")),
        ("slow", false, Value::Null, json!("timeout")),
    ] {
        let item = check(&run, name);
        assert_eq!(item["passed"], passed, "{name}");
        assert_eq!(item["exit_code"], code, "{name}");
        assert_eq!(
            item["problem"].get("kind").cloned().unwrap_or_default(),
            kind,
            "{name}"
        );
    }
    assert_eq!(check(&run, "slow")["output"], "started");
    let text = home.run(&["check", "bad", "slow", "-o", "text"]).out;
    assert!(
        text.starts_with("FAIL  bad  ") && text.contains("exit_code=3\n    broken\n"),
        "{text}"
    );
    assert!(
        text.contains("  ! The check did not end within 1 s\n"),
        "{text}"
    );
}

#[test]
fn checks_run_side_by_side() {
    let home = Home::with_config(
        "[checks.a]\ncommand = [\"meet\", \"a\", \"b\"]\n[checks.b]\ncommand = [\"meet\", \"b\", \"a\"]\n",
    );
    // Each one waits for the other, so one after the other would never end.
    home.add_program(
        "meet",
        "touch \"$HOME/$1\"; n=0; while [ ! -e \"$HOME/$2\" ]; do sleep 0.05; n=$((n+1)); [ $n -lt 200 ] || exit 1; done",
    );
    assert_eq!(home.run(&["check"]).code, 0);
}

#[test]
fn only_the_named_checks_run() {
    let home = Home::with_config(
        "[checks.a]\ncommand = [\"mark\", \"a\"]\n[checks.b]\ncommand = [\"mark\", \"b\"]\n",
    );
    home.add_program("mark", "touch \"$HOME/$1\"");
    let run = home.run(&["check", "b"]);
    assert_eq!((run.code, &run.json["total"]), (0, &json!(1)));
    let marks = home.directory.path().join("home");
    assert!(marks.join("b").exists() && !marks.join("a").exists());

    let wrong = home.run(&["check", "a", "nope"]);
    assert_eq!(wrong.kind(), "not_configured");
    assert!(wrong.hint().contains("a, b"), "{}", wrong.hint());
    assert!(
        !marks.join("a").exists(),
        "nothing runs when a name is wrong"
    );
    assert_eq!(
        Home::with_config("").run(&["check"]).kind(),
        "not_configured"
    );
}

#[test]
fn the_output_is_cut_and_has_no_secret() {
    let home = Home::with_config(&format!(
        "[services.radarr]\nurl = \"http://127.0.0.1:1\"\napi_key = \"{RADARR_KEY}\"\n[checks.loud]\ncommand = [\"loud\"]\n[checks.leak]\ncommand = [\"leak\"]\n"
    ));
    home.add_program(
        "loud",
        "i=0; while [ $i -lt 3000 ]; do echo \"line $i xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; i=$((i+1)); done",
    );
    home.add_program(
        "leak",
        &format!("echo 'token={PLEX_TOKEN}'; echo 'it is {RADARR_KEY} here'; printf '\\033[2Jclear\\n'; env"),
    );
    let run = home.run(&["check"]);
    let loud = check(&run, "loud");
    let output = loud["output"].as_str().unwrap();
    assert_eq!(loud["output_truncated"], true);
    assert!(output.len() <= 64 << 10 && output.len() > 60 << 10);
    assert!(output.starts_with("line ") && output.contains("\nline 2999 x"));
    let leak = check(&run, "leak")["output"].as_str().unwrap();
    assert!(
        leak.starts_with("token=<redacted>\nit is <redacted> here\n"),
        "{leak}"
    );
    let text = home.run(&["check", "leak", "-o", "text"]).out;
    assert!(!text.contains('\u{1b}'), "{text:?}");
}

#[test]
fn a_secret_with_a_colour_in_its_middle_is_hidden() {
    let home = Home::with_config(&format!(
        "[services.radarr]\nurl = \"http://127.0.0.1:1\"\napi_key = \"{RADARR_KEY}\"\n[checks.leak]\ncommand = [\"leak\"]\n"
    ));
    let (start, end) = RADARR_KEY.split_at(10);
    home.add_program(
        "leak",
        &format!("printf 'key {start}\\033[1m{end}\\033[0m\\n  next\\n'"),
    );
    let run = home.run(&["check"]);
    assert_eq!(check(&run, "leak")["output"], "key <redacted>\n  next");
}

#[test]
fn a_check_does_not_see_the_secrets_of_mediactl() {
    let mut home = Home::with_config("[checks.env]\ncommand = [\"show-env\"]\n");
    home.set_env("MEDIACTL_RADARR_API_KEY", "from-the-environment");
    home.add_program("show-env", "env > \"$HOME/env\"");
    assert_eq!(home.run(&["check"]).code, 0);
    let seen = fs::read_to_string(home.directory.path().join("home/env")).unwrap();
    assert!(seen.contains("HOME=") && !seen.contains("from-the-environment"));
}

#[test]
fn a_program_does_not_get_the_secrets_that_the_config_takes_from_the_environment() {
    let mut home = Home::with_config(
        r#"[services.radarr]
url = "http://127.0.0.1:1"
api_key = { env = "RADARR_KEY" }
headers = { CF-Access-Client-Secret = { env = "CF_SECRET" } }
[services.sonarr]
url = "http://127.0.0.1:1"
api_key = { command = ["read-key"] }
[services.transmission]
url = "http://127.0.0.1:1"
enabled = false
username = { env = "USER" }
password = { env = "TRANSMISSION_PASSWORD" }
[checks.env]
command = ["show-env"]
"#,
    );
    let names = ["RADARR_KEY", "CF_SECRET", "TRANSMISSION_PASSWORD"];
    for name in names {
        home.set_env(name, &format!("value-of-{name}"));
    }
    home.set_env("USER", "ann");
    home.add_program("show-env", "env > \"$HOME/env\"");
    // It can need one to log in to a password manager.
    home.add_program(
        "read-key",
        "env > \"$HOME/env-of-secret\"; echo sonarr-key-0123",
    );
    let run = home.run(&["check"]);
    assert_eq!((run.code, run.err.as_str()), (0, ""));
    let seen = |file: &str| fs::read_to_string(home.directory.path().join("home").join(file));
    let (check, secret) = (seen("env").unwrap(), seen("env-of-secret").unwrap());
    assert!(check.contains("USER=ann"), "{check}");
    for name in names {
        assert!(!check.contains(name), "{check}");
        assert!(secret.contains(name), "{secret}");
    }
}
