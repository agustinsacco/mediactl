//! `config export`: no secret in a file, and nothing in the directory changes but the exported services.

mod support;

use std::fs;
use std::net::TcpListener;
use std::os::unix::fs::symlink;

use serde_json::{Value, json};
use support::apps::{JACKETT_KEY, RADARR_KEY, SECRETS};
use support::settings::{self, Lab, STORED_SECRETS, VERSIONS, WEBHOOK, named, service, writes};
use support::{FakeApp, Reply};

const APPS: [&str; 6] = [
    "jackett",
    "plex",
    "radarr",
    "sonarr",
    "tdarr",
    "transmission",
];

/// All six fakes in one version, and a lab with them.
fn everything(version: &'static str, check: impl FnOnce(&Lab, &[&FakeApp])) {
    let jackett = settings::jackett(version);
    let plex = settings::plex(version);
    let radarr = settings::arr("radarr", version);
    let sonarr = settings::arr("sonarr", version);
    let tdarr = settings::tdarr(version);
    let transmission = settings::transmission(version);
    let fakes = [
        &jackett.app,
        &plex.app,
        &radarr.app,
        &sonarr.app,
        &tdarr.app,
        &transmission.app,
    ];
    let services: Vec<String> = APPS
        .iter()
        .zip(fakes)
        .map(|(app, fake)| service(app, app, fake))
        .collect();
    check(&Lab::new(&services), &fakes);
}

#[test]
fn export_then_diff_is_empty_for_every_area_of_every_app() {
    for version in VERSIONS {
        everything(version, |lab, fakes| {
            lab.export();
            let tree = lab.tree();
            for (app, count) in APPS.iter().zip([4, 3, 15, 15, 3, 2]) {
                let files = tree
                    .keys()
                    .filter(|name| name.starts_with(&format!("{app}/")));
                assert_eq!(files.count(), count, "{version} {app}: {:?}", tree.keys());
            }
            assert_eq!(lab.diff(), Vec::<Value>::new(), "{version}");
            let run = lab.run("diff", &[]);
            assert_eq!(run.json["warnings"], json!([]), "{version}");
            let applied = lab.apply(&["--allow-scripts"]);
            assert_eq!((applied.code, &applied.json["changed"]), (0, &json!(false)));
            for fake in fakes {
                assert_eq!(writes(fake), Vec::<String>::new());
            }
        });
    }
}

#[test]
fn no_file_holds_a_secret_or_a_login() {
    for version in VERSIONS {
        everything(version, |lab, _| {
            lab.export();
            for (name, bytes) in lab.tree() {
                let text = String::from_utf8(bytes).unwrap();
                let logins = ["labuser", "lab-tracker-user", "********"];
                for secret in SECRETS.iter().chain(STORED_SECRETS).chain(&logins) {
                    assert!(!text.contains(secret), "{version} {name} holds {secret}");
                }
            }
        });
    }
}

#[test]
fn a_second_export_changes_nothing() {
    everything("latest", |lab, _| {
        let first = lab.run("export", &[]);
        assert!(
            first.json["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["changed"] == true)
        );
        let before = lab.tree();
        let second = lab.run("export", &[]);
        assert!(
            second.json["items"]
                .as_array()
                .unwrap()
                .iter()
                .all(|item| item["changed"] == false)
        );
        assert_eq!(lab.tree(), before);
        assert!(
            lab.run("export", &["--output", "text"])
                .out
                .contains("radarr  no change  14 files")
        );
    });
}

#[test]
fn names_stand_in_place_of_ids_and_markers_in_place_of_secrets() {
    for app in ["radarr", "sonarr"] {
        for version in VERSIONS {
            let fake = settings::arr(app, version);
            {
                let mut state = fake.state();
                state.set("indexer", "Lab", "downloadClientId", json!(1));
                state.set("indexer", "Lab", "tags", json!([1]));
                state.set("releaseprofile", "Lab", "indexerId", json!(2));
            }
            let lab = Lab::new(&[service(app, app, &fake.app)]);
            lab.export();
            assert_eq!(lab.read(&format!("{app}/tag")), json!([{"label": "lab"}]));
            let indexers = lab.read(&format!("{app}/indexer"));
            let indexer = named(&indexers, "Lab");
            assert_eq!(indexer["downloadClientId"], "Transmission");
            assert_eq!(indexer["tags"], json!(["lab"]));
            assert_eq!(indexer["fields"]["apiKey"], json!({"secret": true}));
            assert_eq!(indexer["fields"]["baseUrl"], "http://indexer");
            assert_eq!(indexer.get("id"), None);
            let profiles = lab.read(&format!("{app}/releaseprofile"));
            assert_eq!(profiles[0]["indexerId"], "Lab through Jackett");
            let client = &lab.read(&format!("{app}/downloadclient"))[0]["fields"];
            assert_eq!(
                (&client["username"], &client["password"]),
                (&json!({"secret": true}), &json!({"secret": true}))
            );
            assert_eq!(
                lab.read(&format!("{app}/delayprofile"))[0]["order"],
                "default"
            );
            assert_eq!(
                lab.read(&format!("{app}/rootfolder"))[0]
                    .as_object()
                    .unwrap()
                    .len(),
                1
            );
            let profile = &lab.read(&format!("{app}/qualityprofile"))[0];
            assert!(profile["cutoff"].is_string());
            assert_eq!(
                profile["items"][0],
                json!({"quality": "Unknown", "allowed": false})
            );
            assert!(
                profile["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|item| item["group"] == "WEB 720p")
            );
        }
    }
}

#[test]
fn a_field_that_the_app_does_not_call_normal_is_a_secret_and_is_reported() {
    for privacy in [Value::Null, json!("somethingNew")] {
        let fake = settings::arr("radarr", "latest");
        fake.state()
            .set_field("indexer", "Lab", "baseUrl", "privacy", privacy);
        let lab = Lab::new(&[service("radarr", "radarr", &fake.app)]);
        let run = lab.run("export", &[]);
        assert_eq!(
            named(&lab.read("radarr/indexer"), "Lab")["fields"]["baseUrl"],
            json!({"secret": true})
        );
        let warnings = run.json["items"][0]["warnings"].to_string();
        assert!(
            warnings.contains("indexer Lab") && warnings.contains("baseUrl"),
            "{warnings}"
        );
    }
}

/// The apps call these normal, or say nothing about them.
#[test]
fn a_secret_that_the_app_does_not_call_one_is_found_by_its_name_or_shape() {
    let radarr = settings::arr("radarr", "latest");
    let mut connection = json!({"name": "Chat", "implementation": "Webhook", "onGrab": true, "tags": [], "fields": []});
    connection["fields"] = json!([
        {"name": "url", "value": WEBHOOK, "type": "url", "privacy": "normal"},
        {"name": "headers", "value": [{"key": "X-Auth", "value": "x"}], "type": "keyValueList", "privacy": "normal"},
        {"name": "method", "value": 1, "type": "select", "privacy": "normal"}
    ]);
    radarr.state().add("notification", connection);
    let tdarr = settings::tdarr("latest");
    tdarr.state().global()["notificationsDiscordWebhook"] = WEBHOOK.into();
    tdarr.state().libraries()[0]["pluginIDs"][0]["InputsDB"] = json!({"apiKey": "x", "size": "5"});
    let jackett = settings::jackett("latest");
    jackett.state().server["proxy_password"] = settings::PROXY_PASSWORD.into();
    let transmission = settings::transmission("latest");
    transmission.state().session["blocklist_url"] = "http://user:pw@example.com/list".into();
    let lab = Lab::new(&[
        service("radarr", "radarr", &radarr.app),
        service("tdarr", "tdarr", &tdarr.app),
        service("jackett", "jackett", &jackett.app),
        service("transmission", "transmission", &transmission.app),
    ]);
    lab.export();
    let hidden = json!({"secret": true});
    let fields = &lab.read("radarr/notification")[0]["fields"];
    assert_eq!(
        (&fields["url"], &fields["headers"], &fields["method"]),
        (&hidden, &hidden, &json!(1))
    );
    assert_eq!(
        lab.read("tdarr/global")["notificationsDiscordWebhook"],
        hidden
    );
    let plugin = &lab.read("tdarr/libraries")[0]["pluginIDs"][0];
    assert_eq!(plugin["InputsDB"], json!({"apiKey": hidden, "size": "5"}));
    let server = lab.read("jackett/server");
    assert_eq!(
        (&server["proxy_password"], &server["api_key"]),
        (&hidden, &hidden)
    );
    assert_eq!(server.get("port"), None);
    let indexer = lab.read("jackett/indexers/mediactl-lab");
    for (item, value) in [
        ("username", &hidden),
        ("password", &hidden),
        ("passkey", &hidden),
        ("sitelink", &json!("http://indexer/")),
    ] {
        assert_eq!(&indexer[item], value, "{item}");
    }
    assert_eq!(lab.read("transmission/session")["blocklist_url"], hidden);
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

#[test]
fn hidden_preferences_of_plex_are_left_out() {
    for version in VERSIONS {
        let plex = settings::plex(version);
        let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
        lab.export();
        let preferences = lab.read("plex/prefs");
        assert_eq!(preferences["FriendlyName"], "lab");
        let facts = settings::fixture("plex", version, "facts");
        let refused = facts["prefs_refused_with_their_own_value"]
            .as_object()
            .unwrap();
        assert!(!refused.is_empty());
        for name in refused
            .keys()
            .map(String::as_str)
            .chain(["MachineIdentifier"])
        {
            assert_eq!(preferences.get(name), None, "{name}");
        }
    }
}

/// It says who needs no login, so it is neither exported nor taken from a file.
#[test]
fn the_networks_that_need_no_login_are_not_exported() {
    let plex = settings::plex("latest");
    plex.state()
        .add_preference("allowedNetworks", "192.0.2.0/24");
    let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
    let run = lab.run("export", &[]);
    assert_eq!(run.code, 0, "{}", run.err);
    assert_eq!(lab.read("plex/prefs").get("allowedNetworks"), None);
    let warnings = run.json["items"][0]["warnings"].to_string();
    assert!(warnings.contains("allowedNetworks"), "{warnings}");
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

/// Jackett gives no sign of what is private, so a text with an ID that nobody knows counts as a secret.
#[test]
fn a_text_of_an_indexer_that_is_not_known_to_be_harmless_is_a_secret_and_is_reported() {
    for version in VERSIONS {
        let jackett = settings::jackett(version);
        let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
        let run = lab.run("export", &[]);
        let indexer = lab.read("jackett/indexers/mediactl-lab");
        assert_eq!(indexer["mam_id"], json!({"secret": true}));
        assert_eq!(indexer["sitelink"], "http://indexer/");
        assert_eq!(indexer["sortrequestedfromsite"], "added");
        let warnings = run.json["items"][0]["warnings"].to_string();
        assert!(
            warnings.contains("mediactl-lab") && warnings.contains("mam_id"),
            "{warnings}"
        );
        // The names that everybody knows need no words.
        assert!(!warnings.contains("password"), "{warnings}");
        assert_eq!(lab.diff(), Vec::<Value>::new());
    }
}

/// The last search before a file is written. The secret can belong to another service, and to one that is not exported.
#[test]
fn a_secret_of_the_config_in_a_setting_stops_the_export() {
    let radarr = settings::arr("radarr", "latest");
    let transmission = settings::transmission("latest");
    let lab = Lab::new(&[
        service("radarr", "radarr", &radarr.app),
        service("transmission", "transmission", &transmission.app),
        "[services.plex]\nurl = \"http://192.0.2.1:32400\"\ntoken = \"abc\"\nenabled = false\n"
            .to_owned(),
    ]);
    for (secret, value) in [
        (JACKETT_KEY, "ordinary"),
        (RADARR_KEY, "/data/radarr-key-0123456789abcdef/x"),
        (RADARR_KEY, "/data/radarr%2Dkey%2D0123456789abcdef"),
        // A short one counts only as a whole value.
        ("abc", "abc"),
    ] {
        transmission.state().session["download_dir"] = value.into();
        let run = lab.run("export", &[]);
        if value == "ordinary" {
            assert_eq!(run.code, 0, "{secret}");
            fs::remove_dir_all(&lab.directory).unwrap();
            continue;
        }
        assert_eq!(run.kind(), "conflict", "{value}");
        let message = run.error()["message"].to_string();
        assert!(
            message.contains("transmission/session.json at download_dir"),
            "{message}"
        );
        assert!(!message.contains(value), "{message}");
        assert!(lab.tree().is_empty(), "{:?}", lab.tree());
    }
}

#[test]
fn a_secret_that_cannot_be_read_stops_the_export() {
    let radarr = settings::arr("radarr", "latest");
    let lab = Lab::new(&[
        service("radarr", "radarr", &radarr.app),
        "[services.plex]\nurl = \"http://192.0.2.1:32400\"\ntoken = { file = \"gone\" }\nenabled = false\n".to_owned(),
    ]);
    let run = lab.run("export", &["--service", "radarr"]);
    assert_ne!(run.code, 0);
    assert!(run.err.contains("plex"), "{}", run.err);
    assert!(lab.tree().is_empty());
}

#[test]
fn everything_else_in_the_directory_stays_byte_for_byte() {
    let radarr = settings::arr("radarr", "latest");
    let second = settings::arr("radarr", "oldest");
    second
        .state()
        .set("config-naming", "", "renameMovies", json!(true));
    let lab = Lab::new(&[
        service("radarr", "radarr", &radarr.app),
        service("radarr-4k", "radarr", &second.app),
    ]);
    let others = [
        (".git/config", "[core]\n"),
        (".git/objects/00", "\u{1}"),
        ("README.md", "mine"),
        ("sonarr/indexer.json", "not even JSON"),
        ("radarr-backup/tag.json", "[]"),
        (".radarr.new-mine", "a file"),
        (".radarr.new-0123456789abcdef/keep", "not made by mediactl"),
    ];
    for (name, text) in others {
        let path = lab.directory.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    lab.export();
    let of_second = |lab: &Lab| -> Vec<(String, Vec<u8>)> {
        lab.tree()
            .into_iter()
            .filter(|(name, _)| name.starts_with("radarr-4k/"))
            .collect()
    };
    let before = of_second(&lab);
    assert_eq!(before.len(), 15);
    assert_eq!(lab.read("radarr-4k/config-naming")["renameMovies"], true);
    assert_eq!(lab.read("radarr/config-naming")["renameMovies"], false);
    radarr
        .state()
        .set("config-naming", "", "renameMovies", json!(true));
    second
        .state()
        .set("config-naming", "", "renameMovies", json!(false));
    assert_eq!(lab.run("export", &["--service", "radarr"]).code, 0);
    assert_eq!(lab.read("radarr/config-naming")["renameMovies"], true);
    assert_eq!(of_second(&lab), before);
    let tree = lab.tree();
    for (name, text) in others {
        assert_eq!(tree[name], text.as_bytes(), "{name}");
    }
    assert_eq!(tree.len(), others.len() + 30);
}

#[test]
fn a_place_that_is_not_ours_is_refused_before_anything_is_written() {
    let radarr = settings::arr("radarr", "latest");
    let plex = settings::plex("latest");
    let new = || {
        Lab::new(&[
            service("plex", "plex", &plex.app),
            service("radarr", "radarr", &radarr.app),
        ])
    };

    let lab = new();
    let outside = lab.home.directory.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(
        outside.join(".mediactl-export"),
        "{\"format\": 1, \"type\": \"radarr\"}",
    )
    .unwrap();
    fs::create_dir(&lab.directory).unwrap();
    symlink(&outside, lab.directory.join("radarr")).unwrap();
    assert_eq!(lab.run("export", &[]).kind(), "conflict");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    assert!(!lab.directory.join("plex").exists());

    for name in ["radarr", ".radarr.old"] {
        let lab = new();
        fs::create_dir_all(lab.directory.join(name)).unwrap();
        fs::write(lab.directory.join(name).join("notes.txt"), "mine").unwrap();
        assert_eq!(lab.run("export", &[]).kind(), "conflict", "{name}");
        assert_eq!(lab.tree().len(), 1, "{name}");
    }
}

#[test]
fn one_broken_app_does_not_stop_the_others_and_keeps_its_old_files() {
    let radarr = settings::arr("radarr", "latest");
    let plex = settings::plex("latest");
    let sonarr = settings::arr("sonarr", "latest");
    let lab = Lab::new(&[
        service("plex", "plex", &plex.app),
        service("radarr", "radarr", &radarr.app),
        service("sonarr", "sonarr", &sonarr.app),
    ]);
    lab.export();
    let before = lab.read("sonarr/tag");
    // Sonarr answers, but not to one of the calls.
    sonarr.state().areas.remove("notification");
    radarr
        .state()
        .set("config-naming", "", "renameMovies", json!(true));
    let run = lab.run("export", &[]);
    assert_eq!((run.code, run.kind().as_str()), (12, "partial"));
    assert_eq!(run.json["items"].as_array().unwrap().len(), 2);
    let services = run.json["services"].as_array().unwrap();
    let kinds: Vec<&Value> = services
        .iter()
        .map(|service| &service["problem"]["kind"])
        .collect();
    assert_eq!(kinds, [&Value::Null, &Value::Null, &json!("not_found")]);
    assert_eq!(run.service("radarr")["changed"], true);
    assert_eq!(lab.read("sonarr/tag"), before);
}

/// A broken app: nothing is written, and the error says what is wrong.
#[test]
fn a_broken_app_has_the_right_kind_and_no_file() {
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    for app in APPS {
        for (reply, kind) in [
            (Some(Reply::text(401, "")), "auth"),
            (Some(Reply::slow()), "timeout"),
            (Some(Reply::html()), "bad_response"),
            (Some(Reply::json(&json!({}))), "bad_response"),
            (None, "unreachable"),
        ] {
            let fake = FakeApp::start(move |_| reply.clone().unwrap_or(Reply::text(503, "")));
            let mut config = service(app, app, &fake);
            if kind == "unreachable" {
                config = config.replace(&fake.url, &format!("http://{closed}"));
            }
            let lab = Lab::new(&[config]);
            let run = lab.run("export", &[]);
            // Jackett shows its login page to everybody who has no cookie.
            let is_login = app == "jackett" && kind == "bad_response";
            let found = run.kind();
            assert!(
                found == kind || (is_login && found == "auth"),
                "{app}: {found}, not {kind}: {}",
                run.err
            );
            assert!(lab.tree().is_empty(), "{app} {kind}");
        }
    }
}

#[test]
fn the_other_type_behind_the_address_is_noticed() {
    let sonarr = settings::arr("sonarr", "latest");
    let lab = Lab::new(&[service("radarr", "radarr", &sonarr.app)]);
    assert_eq!(lab.run("export", &[]).kind(), "bad_response");
    assert!(lab.tree().is_empty());
}

#[test]
fn an_empty_app_gives_empty_lists() {
    let radarr = settings::arr("radarr", "latest");
    for area in [
        "tag",
        "customformat",
        "releaseprofile",
        "rootfolder",
        "downloadclient",
        "indexer",
    ] {
        radarr.state().areas.insert(area.to_owned(), json!([]));
    }
    let lab = Lab::new(&[service("radarr", "radarr", &radarr.app)]);
    lab.export();
    assert_eq!(lab.read("radarr/indexer"), json!([]));
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

#[test]
fn two_items_with_one_name_are_a_conflict() {
    let radarr = settings::arr("radarr", "latest");
    let twin = radarr.state().item("indexer", "Lab");
    radarr.state().add("indexer", twin);
    let lab = Lab::new(&[service("radarr", "radarr", &radarr.app)]);
    let run = lab.run("export", &[]);
    assert_eq!(run.kind(), "conflict");
    assert!(run.err.contains("Lab"));
    assert!(lab.tree().is_empty());
}

#[test]
fn a_wrong_choice_of_service_is_a_usage_error() {
    let flaresolverr = "[services.flaresolverr]\nurl = \"http://192.0.2.1:8191\"\n".to_owned();
    let lab = Lab::new(&[flaresolverr]);
    for command in ["export", "diff"] {
        assert_eq!(
            lab.run(command, &["--service", "flaresolverr"]).kind(),
            "usage"
        );
        assert_eq!(
            lab.run(command, &["--service", "nobody"]).kind(),
            "not_configured"
        );
        assert_eq!(lab.run(command, &[]).kind(), "not_configured");
    }
    assert_eq!(lab.home.run(&["config", "export"]).kind(), "usage");
}
