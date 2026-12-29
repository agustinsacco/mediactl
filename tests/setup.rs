//! `discover`, `init` and `secret`: from nothing to a working config, without losing or showing anything.

mod support;

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

use serde_json::{Value, json};
use support::apps::{self, JACKETT_KEY, PLEX_TOKEN, RADARR_KEY};
use support::home::{set_mode, write};
use support::{FakeApp, Home, Input, Reply};

fn names(list: &Value, key: &str) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item[key].as_str().unwrap().to_owned())
        .collect()
}

/// A `docker` that lists one container with this fake behind it.
fn add_docker(home: &Home, app: &FakeApp, image: &str, port: u16) {
    let config = home.directory.path().join("appdata");
    fs::create_dir_all(&config).unwrap();
    write(
        &config.join("config.xml"),
        &format!("<Config><ApiKey>{RADARR_KEY}</ApiKey></Config>"),
        0o600,
    );
    let mut ports = json!({});
    ports[format!("{port}/tcp")] = json!([{"HostIp": "", "HostPort": app.port().to_string()}]);
    let containers = json!([{
        "Name": "/media-app",
        "Config": {"Image": image, "Env": ["SECRET=env-of-the-container"]},
        "NetworkSettings": {"Ports": ports},
        "Mounts": [{"Destination": "/config", "Source": config}]
    }]);
    let listing = home.directory.path().join("containers.json");
    fs::write(&listing, containers.to_string()).unwrap();
    home.add_program(
        "docker",
        &format!(
            "case $1 in ps) echo 0123abcd;; inspect) cat '{}';; esac",
            listing.display()
        ),
    );
}

#[test]
fn from_nothing_to_working() {
    let app = apps::arr("radarr");
    let home = Home::new();
    let add = format!("radarr={}", app.url);
    let first = home.run(&["init", "--add", &add]);
    assert_eq!(
        (&first.json["changed"], &first.json["ready"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(names(&first.json["missing"], "name"), ["radarr.api_key"]);
    assert_eq!(first.json["missing"][0]["env"], "MEDIACTL_RADARR_API_KEY");
    assert!(
        first.json["next_steps"][0]
            .as_str()
            .unwrap()
            .starts_with("mediactl secret set radarr.api_key")
    );
    assert_eq!(home.run(&["doctor"]).code, 20);

    let stored = home.pipe(
        &["secret", "set", "radarr.api_key"],
        &format!("{RADARR_KEY}\n"),
    );
    assert_eq!((stored.code, &stored.json["changed"]), (0, &json!(true)));
    let again = home.run(&["init", "--add", &add]);
    assert_eq!(
        (&again.json["changed"], &again.json["ready"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(again.json["next_steps"], json!(["mediactl status"]));
    assert_eq!(home.run(&["doctor"]).code, 0);
}

#[test]
fn everything_that_init_writes_is_private() {
    let home = Home::new();
    home.run(&["init", "--add", "radarr=http://127.0.0.1:1"]);
    home.pipe(&["secret", "set", "radarr.api_key"], RADARR_KEY);
    let mode = |path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(home.config_dir()), 0o700);
    for file in fs::read_dir(home.config_dir()).unwrap() {
        assert_eq!(mode(file.unwrap().path()), 0o600);
    }
}

#[test]
fn the_second_init_changes_nothing() {
    let app = apps::arr("radarr");
    let home = Home::new();
    let argv = [
        "init",
        "--add",
        &format!("radarr={}", app.url),
        "--secret-ref",
        "radarr.api_key=env:KEY",
    ];
    home.run(&argv);
    let state = || {
        let metadata = fs::metadata(home.config_path()).unwrap();
        (home.config_text(), metadata.ino(), metadata.mtime_nsec())
    };
    let before = state();
    let second = home.run(&argv);
    assert_eq!((second.code, &second.json["changed"]), (0, &json!(false)));
    assert_eq!(state(), before);
}

#[test]
fn init_never_overwrites_without_replace() {
    let app = apps::arr("radarr");
    let mut home = Home::new();
    home.set_env("KEY", RADARR_KEY);
    let add = format!("movies={}", app.url);
    let made = home.run(&[
        "init",
        "--add",
        &add,
        "--secret-ref",
        "movies.api_key=env:KEY",
    ]);
    assert_eq!(
        made.json["services"][0]["type"], "radarr",
        "found by asking, because the name does not say it"
    );
    assert_eq!(made.json["ready"], true);
    let before = home.config_text();
    for argv in [
        &["init", "--add", "movies=http://127.0.0.1:1"][..],
        &["init", "--secret-ref", "movies.api_key=env:OTHER"],
        // The first part is fine. It must not be written when the second is not.
        &[
            "init",
            "--add",
            "plex=http://127.0.0.1:1",
            "--secret-ref",
            "movies.api_key=env:OTHER",
        ],
    ] {
        assert_eq!(home.run(argv).kind(), "conflict", "{argv:?}");
        assert_eq!(home.config_text(), before);
    }
    let changed = home.run(&[
        "init",
        "--secret-ref",
        "movies.api_key=env:OTHER",
        "--replace",
    ]);
    assert_eq!(changed.json["changed"], true);
    assert_eq!(home.config_text(), before.replace("\"KEY\"", "\"OTHER\""));
    assert_eq!(
        home.pipe(&["secret", "set", "movies.api_key"], "another")
            .kind(),
        "conflict"
    );
}

#[test]
fn a_dry_run_writes_nothing() {
    let home = Home::new();
    let run = home.run(&["init", "--add", "plex=http://127.0.0.1:1", "--dry-run"]);
    assert_eq!(
        (&run.json["changed"], &run.json["would_change"]),
        (&json!(false), &json!(true))
    );
    assert_eq!(names(&run.json["missing"], "name"), ["plex.token"]);
    assert!(!home.config_dir().exists());
}

#[test]
fn a_wrong_flag_changes_nothing_and_is_not_repeated() {
    let home = Home::new();
    for argv in [
        &["init", "--add", "radarr"][..],
        &["init", "--add", "Radarr=http://h"],
        &["init", "--add", "radarr=http://user:hunter2-long@h"],
        &[
            "init",
            "--add",
            "radarr=http://h",
            "--secret-ref",
            "radarr.api_key=hunter2-long",
        ],
        &[
            "init",
            "--add",
            "radarr=http://h",
            "--secret-ref",
            "radarr.token=env:A",
        ],
        &[
            "init",
            "--add",
            "radarr=http://h",
            "--secret-ref",
            "hunter2-long=env:A",
        ],
        &["init", "--add", "films=http://127.0.0.1:1"],
        &["init", "--hunter2-long"],
        &["init", "hunter2-long"],
        &["secret", "set", "hunter2-long"],
        &["secret", "set", "radarr.api_key", "hunter2-long"],
        &["secret", "set", "radarr.api_key", "--value=hunter2-long"],
    ] {
        let run = home.run(argv);
        assert_eq!((run.code, run.kind().as_str()), (2, "usage"), "{argv:?}");
        assert!(!run.err.contains("hunter2-long"), "{argv:?}: {}", run.err);
    }
    assert!(!home.config_path().exists());
}

#[test]
fn secrets_on_stdin_are_stored_and_never_shown() {
    let app = apps::arr("radarr");
    let home = Home::new();
    let argv = [
        "init",
        "--add",
        &format!("radarr={}", app.url),
        "--secrets-stdin",
    ];
    // The harness checks that the key is in no output.
    for broken in [
        format!("{{\"radarr.api_key\": \"{RADARR_KEY}\""),
        format!("[\"{RADARR_KEY}\"]"),
        format!("{{\"{RADARR_KEY}\": \"x\"}}"),
        format!("{{\"radarr.api_key\": [\"{RADARR_KEY}\"]}}"),
    ] {
        assert_eq!(home.pipe(&argv, &broken).kind(), "usage");
        assert!(!home.config_path().exists());
    }
    let good = json!({"radarr.api_key": RADARR_KEY}).to_string();
    assert_eq!(home.pipe(&argv, &good).json["ready"], true);
    assert_eq!(home.pipe(&argv, &good).json["changed"], false);
    assert!(!home.config_text().contains(RADARR_KEY));
    let other = json!({"radarr.api_key": "another-value"}).to_string();
    assert_eq!(home.pipe(&argv, &other).kind(), "conflict");
}

#[test]
fn a_symlinked_config_stays_a_symlink_and_keeps_its_comments() {
    let home = Home::with_config("");
    let dotfiles = home.directory.path().join("dotfiles");
    fs::create_dir(&dotfiles).unwrap();
    set_mode(&dotfiles, 0o700);
    let text = "# mine\nversion = 1   # first\n\n[services.plex]  # the server\nurl = 'http://127.0.0.1:1' # odd quotes\n\n# the end\n";
    write(&dotfiles.join("mediactl.toml"), text, 0o600);
    fs::remove_file(home.config_path()).unwrap();
    symlink(dotfiles.join("mediactl.toml"), home.config_path()).unwrap();
    let run = home.run(&["init", "--add", "radarr=http://127.0.0.1:2"]);
    assert_eq!(run.json["changed"], true);
    assert!(home.config_path().is_symlink());
    let after = fs::read_to_string(dotfiles.join("mediactl.toml")).unwrap();
    for line in text.lines() {
        assert!(after.contains(line), "{line:?} is gone from {after}");
    }
    assert_eq!(home.run(&["doctor"]).json["total"], 2);
}

#[test]
fn an_optional_login_is_missing_only_when_the_app_wants_one() {
    let closed = apps::transmission(true, 9);
    let run = Home::new().run(&["init", "--add", &format!("transmission={}", closed.url)]);
    assert_eq!(
        names(&run.json["missing"], "name"),
        ["transmission.username", "transmission.password"]
    );
    assert_eq!(
        run.json["services"][0]["url"],
        format!("{}/transmission/rpc", closed.url)
    );
    let open = apps::tdarr(false);
    let run = Home::new().run(&["init", "--add", &format!("tdarr={}", open.url)]);
    assert_eq!(
        (&run.json["missing"], &run.json["ready"]),
        (&json!([]), &json!(true))
    );
}

#[test]
fn init_without_a_terminal_asks_nothing() {
    let run = Home::new().run(&["init"]);
    assert_eq!((run.code, run.kind().as_str()), (11, "input_required"));
    assert!(run.hint().contains("--yes"));
}

#[test]
fn discover_finds_a_container_and_points_at_its_key() {
    let app = apps::arr("radarr");
    let home = Home::new();
    add_docker(&home, &app, "lscr.io/linuxserver/radarr:latest", 7878);
    let run = home.run(&["discover"]);
    assert_eq!(run.json["total"], 1);
    let item = &run.json["items"][0];
    assert_eq!(
        (&item["name"], &item["reachable"]),
        (&json!("radarr"), &json!(true))
    );
    assert_eq!(item["url"], format!("http://127.0.0.1:{}", app.port()));
    assert_eq!(item["source"], "docker media-app");
    assert_eq!(item["local_keys"][0]["readable"], true);
    assert_eq!(item["logs"], json!({"docker": "media-app"}));
    assert!(!run.out.contains("env-of-the-container"));
    assert!(
        app.seen()
            .iter()
            .all(|request| request.header("x-api-key").is_none())
    );
    assert!(!home.config_dir().exists(), "discover writes nothing");
}

#[test]
fn a_container_that_is_silent_is_reported_and_not_added() {
    let silent = FakeApp::start(|_| Reply::dropped());
    let home = Home::new();
    add_docker(&home, &silent, "linuxserver/sonarr", 8989);
    let item = home.run(&["discover"]).json["items"][0].clone();
    assert_eq!(
        (&item["type"], &item["reachable"]),
        (&json!("sonarr"), &json!(false))
    );
    let run = home.run(&["init", "--yes"]);
    assert_eq!(
        (&run.json["services"], &run.json["changed"]),
        (&json!([]), &json!(false))
    );
    assert!(!home.config_path().exists());
}

#[test]
fn a_cluster_is_searched_with_kubectl() {
    let app = apps::plex();
    let home = Home::new();
    let services = json!({"items": [{
        "metadata": {"name": "plex", "namespace": "media"},
        "spec": {"clusterIP": "127.0.0.1", "ports": [{"port": app.port()}]},
        "status": {"loadBalancer": {}}
    }]});
    home.add_program("kubectl", &format!("echo '{services}'"));
    let item = home.run(&["discover"]).json["items"][0].clone();
    assert_eq!(
        (&item["url"], &item["version"]),
        (&json!(app.url), &json!("1.41.0.8992"))
    );
    assert_eq!(item["source"], "kubernetes media/plex");
    assert_eq!(
        item["logs"],
        json!({"kubernetes": {"namespace": "media", "target": "service/plex"}})
    );

    // The one of k3s fails for a user who did not name a file.
    home.add_program(
        "kubectl",
        &format!("[ \"$1\" = --kubeconfig ] && [ -r \"$2\" ] && echo '{services}'"),
    );
    let run = home.run(&["discover"]);
    assert_eq!(run.json["items"], json!([]));
    assert!(run.err.contains("Skipped kubectl"), "{}", run.err);
    let own = home.directory.path().join("home/.kube/config");
    fs::create_dir_all(own.parent().unwrap()).unwrap();
    write(&own, "", 0o600);
    let run = home.run(&["discover"]);
    assert_eq!(run.err, "");
    assert_eq!(
        run.json["items"][0]["logs"]["kubernetes"]["kubeconfig"],
        json!(own)
    );
}

#[test]
fn broken_tools_do_not_stop_discovery() {
    let home = Home::new();
    home.add_program("docker", "echo no permission >&2; exit 1");
    home.add_program("kubectl", "echo '{not json'");
    let run = home.run(&["discover"]);
    assert_eq!((run.code, &run.json["items"]), (0, &json!([])));
    assert!(run.err.contains("Skipped docker"));
}

#[test]
fn a_host_gets_the_default_ports_only() {
    // 192.0.2.1 is reserved for documentation, so nothing answers there.
    let run = Home::new().run(&["discover", "--host", "192.0.2.1"]);
    assert_eq!((run.code, &run.json["total"]), (0, &json!(0)));
    assert_eq!(
        Home::new()
            .run(&["discover", "--host", "http://192.0.2.1/"])
            .kind(),
        "usage"
    );
}

#[test]
fn init_yes_adds_what_was_found_and_uses_local_keys_only_when_asked() {
    let app = apps::arr("radarr");
    let home = Home::new();
    add_docker(&home, &app, "linuxserver/radarr", 7878);
    let plain = home.run(&["init", "--yes"]);
    assert_eq!(names(&plain.json["services"], "name"), ["radarr"]);
    assert_eq!(names(&plain.json["missing"], "name"), ["radarr.api_key"]);
    assert!(
        !home.config_text().contains("logs"),
        "Radarr gives its log over HTTP"
    );
    assert_eq!(home.run(&["init", "--yes"]).json["changed"], false);

    let home = Home::new();
    add_docker(&home, &app, "linuxserver/radarr", 7878);
    let run = home.run(&["init", "--yes", "--local-keys"]);
    assert_eq!(run.json["ready"], true, "{}", run.out);
    assert!(home.config_text().contains("config.xml") && !home.config_text().contains(RADARR_KEY));
}

/// While an app is stopped, another user of the machine can listen on a port and look like it. The key file of the app
/// says on which port the app is.
#[test]
fn a_key_file_is_not_used_for_another_port_than_its_own() {
    let radarr = apps::arr("radarr");
    let jackett = apps::jackett();
    for (app, fake, file, own, other) in [
        (
            "radarr",
            &radarr,
            "home/.config/Radarr/config.xml",
            format!(
                "<Config><Port>{}</Port><ApiKey>{RADARR_KEY}</ApiKey></Config>",
                radarr.port()
            ),
            format!("<Config><Port>7878</Port><ApiKey>{RADARR_KEY}</ApiKey></Config>"),
        ),
        (
            "jackett",
            &jackett,
            "home/.config/Jackett/ServerConfig.json",
            json!({"Port": jackett.port(), "APIKey": JACKETT_KEY}).to_string(),
            json!({"Port": 9117, "APIKey": JACKETT_KEY}).to_string(),
        ),
    ] {
        let home = Home::new();
        let path = home.directory.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write(&path, &other, 0o600);
        let argv = [
            "init",
            "--no-discover",
            "--local-keys",
            "--add",
            &format!("{app}={}", fake.url),
        ];
        let run = home.run(&argv);
        let missing = names(&run.json["missing"], "name");
        assert_eq!(missing, [format!("{app}.api_key")], "{}", run.out);
        let key = if app == "radarr" {
            RADARR_KEY
        } else {
            JACKETT_KEY
        };
        assert!(
            fake.seen()
                .iter()
                .all(|request| request.header("x-api-key").is_none()
                    && !request.target.contains(key)),
            "{app}: the key went to another program"
        );

        write(&path, &own, 0o600);
        let run = home.run(&argv);
        assert_eq!(run.json["ready"], true, "{app}: {}", run.out);
    }
}

#[test]
fn an_app_without_an_api_log_gets_its_container_as_log_source() {
    let app = apps::flaresolverr();
    let home = Home::new();
    add_docker(
        &home,
        &app,
        "ghcr.io/flaresolverr/flaresolverr:latest",
        8191,
    );
    assert_eq!(home.run(&["init", "--yes"]).json["ready"], true);
    assert!(
        home.config_text()
            .contains(r#"logs = { docker = "media-app" }"#),
        "{}",
        home.config_text()
    );
}

#[test]
fn the_wizard_goes_from_nothing_to_working() {
    let (radarr, plex) = (apps::arr("radarr"), apps::plex());
    let home = Home::new();
    add_docker(&home, &radarr, "linuxserver/radarr", 7878);
    // Radarr: yes. Another: yes, after two wrong answers. Then no more, and read the key of Radarr from its file.
    let answers = format!("\nmaybe\ny\nnope\nplex\nnot a url\n{}\n\nn\ny\n", plex.url);
    let run = home.run_with(&["init"], Input::person(&answers, &[PLEX_TOKEN]));
    assert_eq!(
        (run.code, &run.json["ready"]),
        (0, &json!(true)),
        "{}",
        run.err
    );
    assert_eq!(names(&run.json["services"], "name"), ["plex", "radarr"]);
    let question = format!("appdata/config.xml, and send it to {}?", radarr.url);
    assert!(run.err.contains(&question), "{}", run.err);
    assert_eq!(run.hidden_questions.len(), 1);
    assert!(run.hidden_questions[0].starts_with("plex.token"));
    let again = home.run_with(&["init"], Input::person("n\n", &[]));
    assert_eq!(
        (&again.json["changed"], &again.json["ready"]),
        (&json!(false), &json!(true)),
        "{}",
        again.err
    );
}

#[test]
fn the_wizard_does_not_ask_for_an_app_that_the_config_has_under_another_address() {
    let app = apps::arr("radarr");
    let config = format!(
        "[services.radarr]\nurl = \"http://127.0.0.1:1\"\nalso_known_as = [\"{}\"]\napi_key = \"{RADARR_KEY}\"\n",
        app.url
    );
    let home = Home::with_config(&config);
    add_docker(&home, &app, "linuxserver/radarr", 7878);
    let run = home.run_with(&["init"], Input::person("n\n", &[]));
    assert!(run.err.contains("is configured"), "{}", run.err);
    assert!(!run.err.contains("Add Radarr"), "{}", run.err);
}

#[test]
fn a_cancelled_wizard_saves_nothing() {
    let app = apps::arr("radarr");
    let home = Home::new();
    add_docker(&home, &app, "linuxserver/radarr", 7878);
    let run = home.run_with(&["init"], Input::person("y\n", &[]));
    assert_eq!(run.kind(), "input_required");
    assert!(!home.config_path().exists());
}

#[test]
fn secret_set_asks_without_echo_or_reads_a_pipe() {
    let home = Home::with_config("[services.plex]\nurl = \"http://127.0.0.1:1\"\n");
    let store = || fs::read_to_string(home.config_dir().join("secrets.json")).unwrap();
    let typed = home.run_with(
        &["secret", "set", "plex.token"],
        Input::person("", &[PLEX_TOKEN]),
    );
    assert_eq!((typed.code, typed.hidden_questions.len()), (0, 1));
    assert_eq!(
        serde_json::from_str::<Value>(&store()).unwrap(),
        json!({"plex.token": PLEX_TOKEN})
    );
    // A terminal that can't hide the text gives an error, and nothing is read.
    let visible = home.run_with(
        &["secret", "set", "plex.token"],
        Input::person("typed-in-the-open\n", &[]),
    );
    assert_eq!(visible.kind(), "input_required");
    assert!(!store().contains("typed-in-the-open"));
    // Only one newline is not a part of the secret.
    home.pipe(&["secret", "set", "plex.token"], " spaces stay \r\n");
    assert_eq!(
        serde_json::from_str::<Value>(&store()).unwrap(),
        json!({"plex.token": " spaces stay "})
    );
    for empty in ["", "\n"] {
        assert_eq!(
            home.pipe(&["secret", "set", "plex.token"], empty).kind(),
            "input_required"
        );
    }
    assert_eq!(
        home.pipe(&["secret", "set", "plex.token"], "two\nlines\n")
            .kind(),
        "usage"
    );
    assert!(store().contains(" spaces stay "));
}

#[test]
fn a_secret_needs_a_service_that_takes_it() {
    let home = Home::with_config("[services.plex]\nurl = \"http://127.0.0.1:1\"\n");
    assert_eq!(
        home.pipe(&["secret", "set", "radarr.api_key"], "abcdef")
            .kind(),
        "not_configured"
    );
    assert_eq!(
        home.pipe(&["secret", "set", "plex.password"], "abcdef")
            .kind(),
        "usage"
    );
    assert_eq!(
        Home::new()
            .pipe(&["secret", "set", "plex.token"], "abcdef")
            .kind(),
        "not_configured"
    );
    assert!(!home.config_dir().join("secrets.json").exists());
}

#[test]
fn secret_list_shows_places_and_runs_nothing() {
    let marker = tempfile::tempdir().unwrap();
    let touched = marker.path().join("ran");
    let mut home = Home::with_config(&format!(
        r#"
[services.radarr]
url = "http://127.0.0.1:1"
api_key = "{RADARR_KEY}"
[services.plex]
url = "http://127.0.0.1:1"
token = {{ command = ["touch", "{}"] }}
headers = {{ X-Proxy = {{ file = "/run/secrets/proxy" }} }}
[services.sonarr]
url = "http://127.0.0.1:1"
[services.jackett]
url = "http://127.0.0.1:1"
"#,
        touched.display()
    ));
    home.set_env("MEDIACTL_JACKETT_API_KEY", "from-env");
    write(
        &home.config_dir().join("secrets.json"),
        r#"{"gone.token": "left-behind"}"#,
        0o600,
    );
    let run = home.run(&["secret", "list"]);
    let rows: Vec<String> = run.json["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            format!("{}.{} {}", item["service"], item["field"], item["source"]).replace('"', "")
        })
        .collect();
    assert_eq!(
        rows,
        [
            "jackett.api_key env",
            "jackett.admin_password null",
            "plex.token command",
            "plex.headers.X-Proxy file",
            "radarr.api_key config",
            "sonarr.api_key null",
            "gone.token store",
        ]
    );
    assert!(!run.out.contains("from-env") && !run.out.contains("left-behind"));
    assert!(!touched.exists());
    assert!(
        home.run(&["secret", "list", "-o", "text"])
            .out
            .contains("sonarr.api_key")
    );
}

#[test]
fn secret_rm_removes_one_value() {
    let home = Home::with_config("[services.plex]\nurl = \"http://127.0.0.1:1\"\n");
    let none = home.run(&["secret", "rm", "plex.token"]);
    assert_eq!((none.code, &none.json["changed"]), (0, &json!(false)));
    let store = home.config_dir().join("secrets.json");
    write(
        &store,
        r#"{"plex.token": "one-value", "old.token": "two-value"}"#,
        0o600,
    );
    assert_eq!(
        home.run(&["secret", "rm", "old.token"]).json["changed"],
        true
    );
    let left: Value = serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
    assert_eq!(left, json!({"plex.token": "one-value"}));
}

#[test]
fn the_environment_wins_over_the_store_and_the_config_over_both() {
    let app = apps::arr("radarr");
    let mut home = Home::with_config(&format!("[services.radarr]\nurl = \"{}\"\n", app.url));
    home.pipe(&["secret", "set", "radarr.api_key"], "wrong-stored-key");
    assert_eq!(home.run(&["doctor"]).code, 20);
    home.set_env("MEDIACTL_RADARR_API_KEY", RADARR_KEY);
    assert_eq!(home.run(&["doctor"]).code, 0);
    let shadowed = home.pipe(&["secret", "set", "radarr.api_key"], "new-stored-key");
    assert!(shadowed.err.contains("MEDIACTL_RADARR_API_KEY"));
    home.set_env("OTHER", "wrong-other-key");
    home.write_config(&format!(
        "version = 1\n[services.radarr]\nurl = \"{}\"\napi_key = {{ env = \"OTHER\" }}\n",
        app.url
    ));
    assert_eq!(home.run(&["doctor"]).code, 20);
}

#[test]
fn an_app_that_shows_its_login_needs_the_credential() {
    for (app, image, port, fields) in [
        (
            apps::transmission(true, 9),
            "linuxserver/transmission",
            9091,
            &["username", "password"][..],
        ),
        (apps::tdarr(true), "haveagitgat/tdarr", 8265, &["api_key"]),
    ] {
        let home = Home::new();
        add_docker(&home, &app, image, port);
        let item = home.run(&["discover"]).json["items"][0].clone();
        assert_eq!(names(&item["needs"], "field"), fields);
        for need in item["needs"].as_array().unwrap() {
            assert_eq!(need["required"], true, "{item}");
        }
        assert!(
            home.run(&["discover", "-o", "text"])
                .out
                .contains("needs a login")
        );
        let name = item["name"].as_str().unwrap();
        let wanted: Vec<String> = fields
            .iter()
            .map(|field| format!("{name}.{field}"))
            .collect();
        let add = format!("{name}={}", item["url"].as_str().unwrap());
        for argv in [
            &["init", "--yes", "--dry-run"][..],
            &["init", "--add", &add, "--dry-run"],
            &["init", "--yes"],
        ] {
            assert_eq!(
                names(&home.run(argv).json["missing"], "name"),
                wanted,
                "{argv:?}"
            );
        }
        for request in app.seen() {
            for header in ["authorization", "x-api-key"] {
                assert_eq!(request.header(header), None, "nothing is sent for this");
            }
        }
    }
}

#[test]
fn an_app_without_a_login_needs_no_credential() {
    let app = apps::tdarr(false);
    let home = Home::new();
    add_docker(&home, &app, "haveagitgat/tdarr", 8265);
    let item = home.run(&["discover"]).json["items"][0].clone();
    assert_eq!(item["needs"][0]["required"], false);
    assert_eq!(
        home.run(&["init", "--yes", "--dry-run"]).json["missing"],
        json!([])
    );
}

#[test]
fn each_version_of_tdarr_is_recognized() {
    // The oldest version does not tell its version.
    for (version, shown) in [("oldest", json!(null)), ("latest", json!("3.14.00"))] {
        let tdarr = support::tdarr::FakeTdarr::new(version);
        let home = Home::new();
        add_docker(&home, &tdarr.app, "haveagitgat/tdarr", 8265);
        let item = home.run(&["discover"]).json["items"][0].clone();
        assert_eq!(
            (&item["reachable"], &item["version"]),
            (&json!(true), &shown),
            "{version}"
        );
        let add = format!("encoder={}", tdarr.app.url);
        let run = home.run(&["init", "--no-discover", "--add", &add]);
        assert_eq!(run.code, 0, "{version}: {}", run.err);
        assert!(home.config_text().contains("type = \"tdarr\""), "{version}");
    }
}

#[test]
fn the_wizard_says_that_a_login_is_needed() {
    let app = apps::tdarr(true);
    let home = Home::new();
    add_docker(&home, &app, "haveagitgat/tdarr", 8265);
    let run = home.run_with(&["init"], Input::person("y\nn\n", &[apps::TDARR_KEY]));
    assert_eq!(run.json["ready"], true, "{}", run.err);
    assert!(
        !run.hidden_questions[0].contains("optional"),
        "{:?}",
        run.hidden_questions
    );
}

#[test]
fn a_message_names_the_file_that_cannot_be_read() {
    let home = Home::new();
    let missing = home.directory.path().join("run/secrets/plex_token");
    let refused = home.directory.path().join("closed_token");
    write(&refused, "x", 0o000);
    for (field, path) in [("file", &missing), ("file", &refused)] {
        home.write_config(&format!(
            "version = 1\n[services.plex]\nurl = \"http://127.0.0.1:1\"\ntoken = {{ {field} = \"{}\" }}\n",
            path.display()
        ));
        let message = home.run(&["doctor"]).service("plex")["problem"]["message"].clone();
        let message = message.as_str().unwrap();
        assert!(
            message.contains(path.to_str().unwrap()) && message.contains("plex.token"),
            "{message}"
        );
        assert!(!message.contains("<redacted>"), "{message}");
    }
    home.write_config("version = 1\n[services.transmission]\nurl = \"http://127.0.0.1:1\"\napi_key = { env = \"X\" }\n");
    let error = home.run(&["status"]).error();
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains("transmission has no such secret"),
        "{message}"
    );
    assert!(
        message.contains("services.transmission.api_key"),
        "{message}"
    );
}
