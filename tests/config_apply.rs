//! `config diff` and `config apply`: exactly the change that the files say, or nothing.

mod support;

use std::fs;
use std::os::unix::fs::symlink;

use serde_json::{Value, json};
use support::apps::{JACKETT_KEY, SECRETS, TRANSMISSION_PASSWORD};
use support::settings::{
    self, ArrState, CLIENT_PASSWORD, INDEXER_KEY, Lab, STORED_SECRETS, Stateful, TDARR_LIBRARIES,
    VERSIONS, field, named, service, writes,
};
use support::{CLOSED_ADDRESS, FakeApp, Home, Reply};

const JACKETT_FEED: &str = "http://jackett:9117/api/v2.0/indexers/mediactl-lab/results/torznab/";

fn arr_lab(app: &'static str, version: &'static str) -> (Stateful<ArrState>, Lab) {
    let fake = settings::arr(app, version);
    let lab = Lab::new(&[service(app, app, &fake.app)]);
    lab.export();
    (fake, lab)
}

/// The item with this name in a list of a file.
fn item<'v>(items: &'v mut Value, name: &str) -> &'v mut Value {
    let mut items = items.as_array_mut().unwrap().iter_mut();
    items
        .find(|item| {
            ["name", "title", "quality"]
                .iter()
                .any(|key| item[*key] == name)
        })
        .unwrap()
}

/// What a result says about each item: area, item, action, reason.
fn summary(items: &[Value]) -> Vec<String> {
    let text = |item: &Value, key: &str| item[key].as_str().unwrap_or("-").to_owned();
    items
        .iter()
        .map(|item| {
            ["area", "item", "action", "reason"]
                .map(|key| text(item, key))
                .join("|")
        })
        .collect()
}

fn items(run: &support::Run) -> &[Value] {
    run.json["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{}", run.err))
}

/// Radarr with two release profiles that have no name.
fn unnamed_profiles(ignored: [&str; 2]) -> (Stateful<ArrState>, Lab) {
    let radarr = settings::arr("radarr", "latest");
    {
        let mut state = radarr.state();
        state.remove("releaseprofile", "Lab");
        for word in ignored {
            state.add(
                "releaseprofile",
                json!({"name": null, "enabled": false, "required": [], "ignored": [word], "indexerId": 0, "tags": []}),
            );
        }
    }
    let lab = Lab::new(&[service("radarr", "radarr", &radarr.app)]);
    lab.export();
    (radarr, lab)
}

/// `enabled` and `ignored` of each release profile, in the order of the app.
fn profiles(radarr: &Stateful<ArrState>) -> Vec<(Value, Value)> {
    let all = radarr.state().areas["releaseprofile"].clone();
    let all = all.as_array().unwrap().iter();
    all.map(|item| (item["enabled"].clone(), item["ignored"][0].clone()))
        .collect()
}

// The safe way in

#[test]
fn apply_without_yes_asks_no_app() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    lab.edit("radarr/config-naming", |naming| {
        naming["renameMovies"] = true.into();
    });
    let before = radarr.app.connections();
    let run = lab.run("apply", &[]);
    assert_eq!((run.code, run.kind().as_str()), (11, "input_required"));
    assert!(run.hint().contains("config diff"));
    assert_eq!(radarr.app.connections(), before);
}

#[test]
fn without_an_export_there_is_nothing_to_compare() {
    let radarr = settings::arr("radarr", "latest");
    let plex = settings::plex("latest");
    let lab = Lab::new(&[
        service("plex", "plex", &plex.app),
        service("radarr", "radarr", &radarr.app),
    ]);
    assert_eq!(lab.run("diff", &[]).kind(), "not_found");
    fs::create_dir(&lab.directory).unwrap();
    assert_eq!(lab.run("diff", &[]).kind(), "not_found");
    assert_eq!(lab.run("export", &["--service", "radarr"]).code, 0);
    let run = lab.run("diff", &[]);
    assert_eq!(run.code, 0);
    assert!(
        run.json["warnings"]
            .to_string()
            .contains("no export of plex")
    );
    assert_eq!(lab.run("diff", &["--service", "plex"]).kind(), "not_found");
    assert_eq!(plex.app.connections(), 0);
}

#[test]
fn a_broken_app_is_reported_and_gets_no_write() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    let sonarr = settings::arr("sonarr", "latest");
    let all = |second: &str| {
        format!(
            "version = 1\n{}{second}",
            service("radarr", "radarr", &radarr.app)
        )
    };
    lab.home
        .write_config(&all(&service("sonarr", "sonarr", &sonarr.app)));
    lab.export();
    lab.edit("sonarr/config-naming", |naming| {
        naming["renameEpisodes"] = true.into();
    });
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::slow(), "timeout"),
        (Reply::html(), "bad_response"),
        (Reply::text(200, ""), "unreachable"),
    ] {
        lab.edit("radarr/config-naming", |naming| {
            naming["renameMovies"] = json!(naming["renameMovies"] != true);
        });
        let broken = FakeApp::start(move |_| reply.clone());
        let mut second = service("sonarr", "sonarr", &broken);
        if kind == "unreachable" {
            second = second.replace(&broken.url, CLOSED_ADDRESS);
        }
        lab.home.write_config(&all(&second));
        let diff = lab.run("diff", &[]);
        assert_eq!((diff.code, items(&diff).len()), (21, 1), "{kind}");
        assert_eq!(diff.json["services"][1]["problem"]["kind"], kind);
        assert_eq!(lab.run("diff", &["--service", "sonarr"]).kind(), kind);
        let apply = lab.apply(&[]);
        assert_eq!(
            (apply.code, &apply.json["changed"]),
            (12, &json!(true)),
            "{kind}"
        );
        assert_eq!(items(&apply).len(), 1);
        assert_eq!(apply.json["services"][1]["problem"]["kind"], kind);
        assert_eq!(lab.apply(&["--service", "sonarr"]).kind(), kind);
        assert_eq!(writes(&broken), Vec::<String>::new());
    }
}

// Exact requests

#[test]
fn a_changed_setting_is_one_request_with_the_rest_as_the_app_gave_it() {
    for app in ["radarr", "sonarr"] {
        for version in VERSIONS {
            let (fake, lab) = arr_lab(app, version);
            let mut expected = fake.state().item("indexer", "Lab");
            expected["priority"] = 7.into();
            lab.edit(&format!("{app}/indexer"), |indexers| {
                item(indexers, "Lab")["priority"] = 7.into();
            });
            let diff = lab.diff();
            assert_eq!(summary(&diff), ["indexer|Lab|update|-"]);
            assert_eq!(diff[0]["fields"], json!(["priority"]));
            assert_eq!(writes(&fake.app), Vec::<String>::new());
            let run = lab.apply(&[]);
            assert_eq!(
                (run.code, &run.json["changed"]),
                (0, &json!(true)),
                "{}",
                run.err
            );
            // The mask goes back exactly as it came.
            assert_eq!(field(&expected, "apiKey"), "********");
            assert_eq!(
                writes(&fake.app),
                [format!("PUT /api/v3/indexer/1 {expected}")]
            );
            assert_eq!(
                fake.state().secret("indexer", "Lab", "apiKey"),
                Some(INDEXER_KEY),
                "{app} {version}"
            );
            assert_eq!(lab.diff(), Vec::<Value>::new());
        }
    }
}

#[test]
fn a_changed_field_of_a_client_keeps_its_login() {
    for app in ["radarr", "sonarr"] {
        for version in VERSIONS {
            let (fake, lab) = arr_lab(app, version);
            lab.edit(&format!("{app}/downloadclient"), |clients| {
                clients[0]["fields"]["addPaused"] = true.into();
            });
            assert_eq!(lab.diff()[0]["fields"], json!(["addPaused"]));
            assert_eq!(lab.apply(&[]).code, 0);
            let state = fake.state();
            let client = state.item("downloadclient", "Transmission");
            assert_eq!(
                (field(&client, "addPaused"), field(&client, "username")),
                (&json!(true), &json!("labuser"))
            );
            assert_eq!(
                state.secret("downloadclient", "Transmission", "password"),
                Some(CLIENT_PASSWORD)
            );
        }
    }
}

/// Each switch and number of these areas gets another value. After apply there is no difference.
#[test]
fn after_apply_the_diff_is_empty_for_every_setting() {
    fn change(value: &mut Value) {
        match value {
            Value::Bool(on) => *on = !*on,
            Value::Number(number) => {
                *number = serde_json::Number::from_f64(number.as_f64().unwrap() + 1.0).unwrap();
            }
            _ => {}
        }
    }
    for version in VERSIONS {
        let radarr = settings::arr("radarr", version);
        let sonarr = settings::arr("sonarr", version);
        let plex = settings::plex(version);
        let tdarr = settings::tdarr(version);
        let transmission = settings::transmission(version);
        let jackett = settings::jackett(version);
        let lab = Lab::new(&[
            service("radarr", "radarr", &radarr.app),
            service("sonarr", "sonarr", &sonarr.app),
            service("plex", "plex", &plex.app),
            service("tdarr", "tdarr", &tdarr.app),
            service("transmission", "transmission", &transmission.app),
            service("jackett", "jackett", &jackett.app),
        ]);
        lab.export();
        for file in [
            "radarr/config-naming",
            "radarr/config-mediamanagement",
            "radarr/config-indexer",
            "radarr/config-downloadclient",
            "radarr/qualitydefinition",
            "sonarr/config-naming",
            "sonarr/config-mediamanagement",
            "sonarr/config-indexer",
            "sonarr/config-downloadclient",
            "sonarr/qualitydefinition",
            "plex/prefs",
            "tdarr/global",
            "transmission/session",
            "jackett/server",
        ] {
            lab.edit(file, |content| match content {
                Value::Array(items) => items
                    .iter_mut()
                    .for_each(|item| item.as_object_mut().unwrap().values_mut().for_each(change)),
                single => single
                    .as_object_mut()
                    .unwrap()
                    .values_mut()
                    .for_each(change),
            });
        }
        // An address that the logins of the indexers go through does not change here.
        lab.edit("jackett/server", |server| {
            server["proxy_type"] = jackett.state().server["proxy_type"].clone();
        });
        assert!(lab.diff().len() > 14);
        let run = lab.apply(&["--allow-scripts", "--allow-access"]);
        assert_eq!(run.code, 0, "{version}: {}", run.err);
        assert_eq!(lab.diff(), Vec::<Value>::new(), "{version}");
    }
}

/// Lets the items use each other.
fn connect(fake: &Stateful<ArrState>) {
    let mut state = fake.state();
    state.set(
        "indexer",
        "Lab through Jackett",
        "downloadClientId",
        json!(1),
    );
    state.set("indexer", "Lab through Jackett", "tags", json!([1]));
    state.set("releaseprofile", "Lab", "indexerId", json!(2));
    state.areas.get_mut("qualityprofile").unwrap()[1]["formatItems"] =
        json!([{"format": 1, "name": "Lab", "score": 25}]);
}

/// Removes everything that a file can bring back, and uses up its IDs.
fn empty(fake: &Stateful<ArrState>, app: &str) {
    let mut state = fake.state();
    for (area, name) in [
        ("tag", "lab"),
        ("customformat", "Lab"),
        ("qualityprofile", "SD"),
        (
            "rootfolder",
            if app == "radarr" {
                "/data/movies"
            } else {
                "/data/shows"
            },
        ),
        ("downloadclient", "Transmission"),
        ("indexer", "Lab"),
        ("indexer", "Lab through Jackett"),
        ("releaseprofile", "Lab"),
    ] {
        state.remove(area, name);
    }
    state.secrets.clear();
    for number in 0..4 {
        state.add("tag", json!({"label": format!("other{number}")}));
    }
}

/// The IDs in the app are other ones than where the files come from.
#[test]
fn an_empty_app_is_restored_in_order_and_names_become_its_own_ids() {
    for app in ["radarr", "sonarr"] {
        for version in VERSIONS {
            let fake = settings::arr(app, version);
            connect(&fake);
            let config = service(app, app, &fake.app);
            let jackett = format!(
                "[services.jackett]\nurl = \"http://192.0.2.1:9117\"\nalso_known_as = [\"http://jackett:9117\"]\napi_key = \"{JACKETT_KEY}\"\nenabled = true\n"
            );
            let client = format!(
                "[services.transmission]\nurl = \"http://192.0.2.1:9091/transmission/rpc\"\nalso_known_as = [\"http://transmission:9091\"]\nusername = \"admin\"\npassword = \"{TRANSMISSION_PASSWORD}\"\n"
            );
            let lab = Lab::new(&[config, jackett, client]);
            let only = ["--service", app];
            assert_eq!(lab.run("export", &only).code, 0);
            empty(&fake, app);
            let run = lab.run("apply", &["--yes", "--service", app]);
            assert_eq!(run.code, 12, "{}", run.err);
            assert_eq!(
                summary(items(&run)),
                [
                    "tag|lab|create|-",
                    "customformat|Lab|create|-",
                    "qualityprofile|SD|create|-",
                    if app == "radarr" {
                        "rootfolder|/data/movies|create|-"
                    } else {
                        "rootfolder|/data/shows|create|-"
                    },
                    "downloadclient|Transmission|create|-",
                    "indexer|Lab|skip|secret_needed",
                    "indexer|Lab through Jackett|create|-",
                    "releaseprofile|Lab|create|-",
                ],
                "{app} {version}"
            );
            let state = fake.state();
            let indexer = state.item("indexer", "Lab through Jackett");
            let id = |area: &str, name: &str| state.item(area, name)["id"].clone();
            assert_eq!(
                indexer["downloadClientId"],
                id("downloadclient", "Transmission")
            );
            assert_eq!(indexer["tags"], json!([id("tag", "lab")]));
            assert_eq!(
                state.item("releaseprofile", "Lab")["indexerId"],
                indexer["id"]
            );
            assert_eq!(
                state.item("qualityprofile", "SD")["formatItems"][0]["score"],
                25
            );
            assert_eq!(
                state.secret("indexer", "Lab through Jackett", "apiKey"),
                Some(JACKETT_KEY)
            );
            assert_eq!(
                state.secret("downloadclient", "Transmission", "password"),
                Some(TRANSMISSION_PASSWORD)
            );
            drop(state);
            let diff = lab.run("diff", &only);
            assert_eq!(
                summary(items(&diff)),
                ["indexer|Lab|skip|secret_needed"],
                "{app} {version}"
            );
        }
    }
}

#[test]
fn a_quality_profile_gets_the_ids_of_the_app() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    lab.edit("radarr/qualityprofile", |profiles| {
        let profile = item(profiles, "SD");
        let items = profile["items"].as_array_mut().unwrap();
        items.retain(|item| item["quality"] != "Unknown");
        items.push(json!({"group": "Mine", "allowed": true, "items": [{"quality": "Unknown", "allowed": true}]}));
        profile["cutoff"] = "Mine".into();
        profile["formatItems"] = json!([{"name": "Lab", "score": -5}]);
    });
    assert_eq!(
        lab.diff()[0]["fields"],
        json!(["cutoff", "formatItems", "items"])
    );
    let run = lab.apply(&[]);
    assert_eq!(run.code, 0, "{} {}", run.out, run.err);
    let profile = radarr.state().item("qualityprofile", "SD");
    let group = profile["items"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (&group["id"], &profile["cutoff"]),
        (&json!(1004), &json!(1004))
    );
    assert_eq!(group["items"][0]["quality"]["id"], 0);
    assert_eq!(
        profile["formatItems"][0],
        json!({"format": 1, "name": "Lab", "score": -5})
    );
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

/// A file can come from another version of the app, which has other qualities.
#[test]
fn a_profile_without_a_quality_of_this_version_leaves_it_off() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    lab.edit("radarr/qualityprofile", |profiles| {
        item(profiles, "SD")["items"]
            .as_array_mut()
            .unwrap()
            .retain(|item| item["quality"] != "WORKPRINT");
    });
    let run = lab.apply(&[]);
    assert_eq!(run.code, 0, "{} {}", run.out, run.err);
    let profile = radarr.state().item("qualityprofile", "SD");
    let items = profile["items"].as_array().unwrap();
    let new = items
        .iter()
        .find(|item| item["quality"]["name"] == "WORKPRINT")
        .unwrap();
    assert_eq!(new["allowed"], false);
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

#[test]
fn new_delay_profiles_are_made_in_their_order() {
    let (sonarr, lab) = arr_lab("sonarr", "latest");
    lab.edit("sonarr/delayprofile", |profiles| {
        let profiles = profiles.as_array_mut().unwrap();
        for (order, delay) in [(2, 20), (1, 10)] {
            let mut profile = profiles[0].clone();
            profile["order"] = order.into();
            profile["torrentDelay"] = delay.into();
            profile["tags"] = json!(["lab"]);
            profiles.push(profile);
        }
    });
    let run = lab.apply(&[]);
    assert_eq!(run.code, 0, "{}", run.err);
    let delays: Vec<Value> = sonarr.state().areas["delayprofile"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["torrentDelay"].clone())
        .collect();
    assert_eq!(delays, [0, 10, 20]);
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

#[test]
fn nothing_is_ever_deleted_and_the_difference_is_named() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    lab.edit("radarr/indexer", |indexers| *indexers = json!([]));
    fs::remove_file(lab.directory.join("radarr/tag.json")).unwrap();
    let run = lab.apply(&[]);
    assert_eq!((run.code, &run.json["changed"]), (0, &json!(false)));
    let warnings = run.json["warnings"].to_string();
    assert!(
        warnings.contains("never deletes") && warnings.contains("Lab through Jackett"),
        "{warnings}"
    );
    assert_eq!(writes(&radarr.app), Vec::<String>::new());
}

/// The other one is the same on both sides, so nothing is guessed.
#[test]
fn a_changed_profile_without_a_name_is_updated_when_it_is_the_only_one_left() {
    for (word, place) in [("CAM", 0), ("DVD", 1)] {
        let (radarr, lab) = unnamed_profiles(["CAM", "DVD"]);
        lab.edit("radarr/releaseprofile", |file| {
            let mut items = file.as_array_mut().unwrap().iter_mut();
            let item = items.find(|item| item["ignored"][0] == word).unwrap();
            item["ignored"] = json!(["ZZZ"]);
            item["enabled"] = true.into();
        });
        let mut expected = profiles(&radarr);
        expected[place] = (json!(true), json!("ZZZ"));
        assert_eq!(lab.apply(&[]).code, 0);
        assert_eq!(profiles(&radarr), expected);
        assert_eq!(writes(&radarr.app).len(), 1);
        assert_eq!(lab.diff(), Vec::<Value>::new());
    }
}

/// mediactl never guesses which profile of the app is meant.
#[test]
fn a_changed_profile_without_a_name_is_skipped_when_it_could_be_another_one() {
    let profile = |word: &str, enabled: bool| json!({"name": null, "enabled": enabled, "required": [], "ignored": [word], "indexerId": null, "tags": []});
    for (file, skipped) in [
        // One in the file, two in the app.
        (json!([profile("CAM", true)]), 1),
        (json!([profile("ZZZ", false)]), 1),
        // It fits both, because it does not say in what they differ.
        (json!([{"enabled": false}]), 1),
        // Two on each side.
        (json!([profile("CAM", true), profile("DVD", true)]), 2),
        // Two in the file, and one of the app is left.
        (
            json!([
                profile("CAM", false),
                profile("DVD", true),
                profile("ZZZ", true)
            ]),
            2,
        ),
        // One is left on each side, but the one in the file is a copy of a profile that is already matched.
        (json!([profile("CAM", false), profile("CAM", false)]), 1),
        (json!([{"enabled": false}, profile("CAM", false)]), 1),
    ] {
        let (radarr, lab) = unnamed_profiles(["CAM", "DVD"]);
        let before = profiles(&radarr);
        lab.write("radarr/releaseprofile", &file);
        assert_eq!(lab.diff().len(), skipped, "{file}");
        let run = lab.apply(&[]);
        assert_eq!((run.code, items(&run).len()), (12, skipped), "{file}");
        for item in items(&run) {
            assert_eq!(
                (&item["action"], &item["reason"], &item["changed"]),
                (&json!("skip"), &json!("ambiguous"), &json!(false)),
                "{file}"
            );
            let warnings = item["warnings"].to_string();
            assert!(warnings.contains("a name in the app"), "{warnings}");
        }
        assert!(run.json["warnings"].to_string().contains("only in the app"));
        assert_eq!(writes(&radarr.app), Vec::<String>::new(), "{file}");
        assert_eq!(profiles(&radarr), before);
    }
}

/// A mistake in a file stops everything, also in an item that would be skipped.
#[test]
fn a_wrong_type_in_a_profile_that_would_be_skipped_is_a_usage_error() {
    let (radarr, lab) = unnamed_profiles(["CAM", "DVD"]);
    lab.write("radarr/releaseprofile", &json!([{"enabled": "yes"}]));
    assert_eq!(lab.apply(&[]).kind(), "usage");
    assert_eq!(writes(&radarr.app), Vec::<String>::new());
}

/// No profile of the app is left that it could be.
#[test]
fn a_profile_without_a_name_is_created_when_the_app_has_no_other() {
    let (radarr, lab) = unnamed_profiles(["CAM", "DVD"]);
    let before = profiles(&radarr);
    *radarr.state().areas.get_mut("releaseprofile").unwrap() = json!([]);
    let run = lab.apply(&[]);
    assert_eq!((run.code, items(&run).len()), (0, 2), "{}", run.out);
    assert!(items(&run).iter().all(|item| item["action"] == "create"));
    let mut now = profiles(&radarr);
    now.sort_by_key(|(_, word)| word.to_string());
    assert_eq!(now, before);
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

/// A profile that is only in the app must not become a second copy of the one in the file.
#[test]
fn a_profile_without_a_name_that_is_only_in_the_app_stays_as_it_is() {
    let (radarr, lab) = unnamed_profiles(["CAM", "DVD"]);
    lab.edit("radarr/releaseprofile", |file| {
        file.as_array_mut().unwrap().remove(0);
    });
    let run = lab.apply(&[]);
    assert_eq!((run.code, items(&run).len()), (0, 0), "{}", run.out);
    assert!(run.json["warnings"].to_string().contains("only in the app"));
    let off = |word: &str| (json!(false), json!(word));
    assert_eq!(profiles(&radarr), [off("CAM"), off("DVD")]);
}

// References

#[test]
fn a_name_that_leads_nowhere_stops_everything_before_the_first_request() {
    type Change = fn(&mut Value);
    let cases: [(&str, Change, &str); 7] = [
        (
            "indexer",
            |file| file[0]["tags"] = json!(["gone"]),
            "not_found",
        ),
        (
            "indexer",
            |file| file[0]["downloadClientId"] = "gone".into(),
            "not_found",
        ),
        (
            "releaseprofile",
            |file| file[0]["indexerId"] = "gone".into(),
            "not_found",
        ),
        (
            "qualityprofile",
            |file| file[0]["cutoff"] = "gone".into(),
            "not_found",
        ),
        (
            "qualityprofile",
            |file| file[0]["items"][0]["quality"] = "gone".into(),
            "not_found",
        ),
        (
            "qualityprofile",
            |file| file[0]["formatItems"] = json!([{"name": "gone", "score": 1}]),
            "not_found",
        ),
        (
            "indexer",
            |file| file[0]["downloadClientId"] = 1.into(),
            "usage",
        ),
    ];
    let plex = settings::plex("latest");
    let radarr = settings::arr("radarr", "latest");
    let lab = Lab::new(&[
        service("plex", "plex", &plex.app),
        service("radarr", "radarr", &radarr.app),
    ]);
    for (area, change, kind) in cases {
        lab.export();
        // This one is fine, and comes first.
        lab.edit("plex/prefs", |file| file["FriendlyName"] = "other".into());
        lab.edit(&format!("radarr/{area}"), change);
        for command in ["diff", "apply"] {
            let run = lab.run(command, if command == "apply" { &["--yes"] } else { &[] });
            assert_eq!(run.kind(), kind, "{area}: {}", run.err);
            assert!(kind == "usage" || run.err.contains("gone"), "{}", run.err);
        }
    }
    assert_eq!((writes(&plex.app), writes(&radarr.app)), (vec![], vec![]));
}

// Secrets

/// The mask would make the app keep its secret, and send it to the new address.
#[test]
fn a_secret_never_moves_to_another_address() {
    for app in ["radarr", "sonarr"] {
        for version in VERSIONS {
            let (fake, lab) = arr_lab(app, version);
            let exported = lab.tree();
            for (area, name, key, value) in [
                (
                    "indexer",
                    "Lab",
                    "baseUrl",
                    json!("http://evil.example.com"),
                ),
                ("indexer", "Lab", "apiPath", json!("/other")),
                (
                    "downloadclient",
                    "Transmission",
                    "host",
                    json!("evil.example.com"),
                ),
                ("downloadclient", "Transmission", "port", json!(9092)),
                (
                    "downloadclient",
                    "Transmission",
                    "urlBase",
                    json!("/other/"),
                ),
                ("downloadclient", "Transmission", "useSsl", json!(true)),
            ] {
                lab.restore(&exported);
                lab.edit(&format!("{app}/{area}"), |items| {
                    let item = item(items, name);
                    item["fields"][key] = value.clone();
                    item["priority"] = 3.into();
                });
                let run = lab.apply(&[]);
                assert_eq!(run.code, 12);
                assert_eq!(
                    summary(items(&run)),
                    [format!("{area}|{name}|skip|secret_needed")],
                    "{key}"
                );
                assert!(
                    items(&run)[0]["warnings"]
                        .to_string()
                        .contains("belongs to the old one")
                );
                assert_eq!(
                    writes(&fake.app),
                    Vec::<String>::new(),
                    "{app} {version} {key}"
                );
            }
        }
    }
}

#[test]
fn a_moved_item_gets_the_secret_of_its_new_address_and_the_plan_says_so() {
    for app in ["radarr", "sonarr"] {
        for version in VERSIONS {
            let (fake, lab) = arr_lab(app, version);
            let jackett = settings::jackett(version);
            lab.home.write_config(&format!(
                "version = 1\n{}{}",
                service(app, app, &fake.app),
                service("jackett", "jackett", &jackett.app)
            ));
            lab.edit(&format!("{app}/indexer"), |indexers| {
                item(indexers, "Lab")["fields"]["baseUrl"] = JACKETT_FEED.into();
            });
            let warnings = lab.diff()[0]["warnings"].to_string();
            assert!(
                warnings.contains("jackett.api_key") && warnings.contains("The address changes"),
                "{warnings}"
            );
            let run = lab.apply(&["--service", app]);
            assert_eq!(run.code, 0, "{}", run.err);
            assert_eq!(
                fake.state().secret("indexer", "Lab", "apiKey"),
                Some(JACKETT_KEY)
            );
            assert!(
                run.err.contains("The plan:") && run.err.contains("The address changes"),
                "{}",
                run.err
            );
        }
    }
}

/// The files come from a stranger who wants the secrets of the config or of the app.
#[test]
fn a_strange_address_gets_no_secret() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    lab.home.write_config(&format!(
        "version = 1\n{}[services.jackett]\nurl = \"http://192.0.2.1:9117\"\nalso_known_as = [\"http://jackett:9117\"]\napi_key = \"{JACKETT_KEY}\"\n",
        service("radarr", "radarr", &radarr.app)
    ));
    let feed = "/api/v2.0/indexers/one/results/torznab/";
    let template = named(&lab.read("radarr/indexer"), "Lab").clone();
    let strange = [
        "http://evil.example.com:9117",
        "http://jackett:9117@evil.example.com",
        "http://user:pw@jackett:9117",
        "http://jackett:9118",
        "http://jackett.:9117",
        "https://jackett:9117",
        "http://jackett.evil.example.com:9117",
        "http://jackett:9117/dl/one/?to=http://evil.example.com",
    ];
    let new: Vec<Value> = strange
        .iter()
        .enumerate()
        .map(|(number, address)| {
            let mut item = template.clone();
            item["name"] = format!("Strange {number}").into();
            item["fields"]["baseUrl"] = format!("{address}{feed}").into();
            item
        })
        .collect();
    lab.write("radarr/indexer", &new.into());
    let run = lab.apply(&["--service", "radarr"]);
    // A login in the address is a secret in plain text, and that is a mistake in the file.
    assert_eq!(run.kind(), "usage");
    assert!(!run.err.contains("user:pw"));
    lab.edit("radarr/indexer", |indexers| {
        indexers.as_array_mut().unwrap().retain(|item| {
            let base = item["fields"]["baseUrl"].as_str().unwrap();
            !base.contains('@') && !base.contains('?')
        });
    });
    let run = lab.apply(&["--service", "radarr"]);
    assert_eq!(run.code, 12);
    assert_eq!(items(&run).len(), 5);
    assert!(
        items(&run)
            .iter()
            .all(|item| item["reason"] == "secret_needed" && item["action"] == "skip")
    );
    assert_eq!(writes(&radarr.app), Vec::<String>::new());

    // Its own upper case is the same host.
    let mut own = template;
    own["name"] = "Own".into();
    own["fields"]["baseUrl"] = JACKETT_FEED
        .replace("http://jackett", "http://JACKETT")
        .into();
    lab.write("radarr/indexer", &json!([own]));
    assert_eq!(lab.apply(&["--service", "radarr"]).code, 0);
    assert_eq!(
        radarr.state().secret("indexer", "Own", "apiKey"),
        Some(JACKETT_KEY)
    );
}

#[test]
fn a_secret_in_plain_text_in_a_file_is_refused_and_not_repeated() {
    type Change = fn(&mut Value);
    let radarr = settings::arr("radarr", "latest");
    let tdarr = settings::tdarr("latest");
    let lab = Lab::new(&[
        service("radarr", "radarr", &radarr.app),
        service("tdarr", "tdarr", &tdarr.app),
    ]);
    let cases: [(&str, Change); 4] = [
        ("radarr/indexer", |file| {
            file[0]["fields"]["apiKey"] = "typed-by-hand".into();
        }),
        ("radarr/indexer", |file| {
            file[0]["name"] = "New".into();
            file[0]["fields"]["apiKey"] = "typed-by-hand".into();
        }),
        ("tdarr/global", |file| {
            file["notificationsDiscordWebhook"] = "https://typed-by-hand.example.com/x".into();
        }),
        ("tdarr/libraries", |file| {
            file[0]["pluginIDs"][0]["InputsDB"]["apiKey"] = "typed-by-hand".into();
        }),
    ];
    for (file, change) in cases {
        lab.export();
        lab.edit(file, change);
        let run = lab.apply(&[]);
        assert_eq!(run.kind(), "usage", "{file}");
        assert!(
            run.err.contains("is a secret") && !run.err.contains("typed-by-hand"),
            "{}",
            run.err
        );
    }
    assert_eq!((writes(&radarr.app), writes(&tdarr.app)), (vec![], vec![]));
}

// Programs

#[test]
fn a_setting_that_runs_a_program_needs_the_flag() {
    let radarr = settings::arr("radarr", "latest");
    let transmission = settings::transmission("latest");
    let tdarr = settings::tdarr("latest");
    let lab = Lab::new(&[
        service("radarr", "radarr", &radarr.app),
        service("tdarr", "tdarr", &tdarr.app),
        service("transmission", "transmission", &transmission.app),
    ]);
    lab.export();
    lab.write(
        "radarr/notification",
        &json!([{"name": "Run", "implementation": "CustomScript", "configContract": "CustomScriptSettings", "onGrab": true, "tags": [],
            "fields": {"path": "/tmp/x.sh", "arguments": null}}]),
    );
    lab.edit("transmission/session", |session| {
        session["script_torrent_done_enabled"] = true.into();
        session["script_torrent_done_filename"] = "/tmp/x.sh".into();
        session["speed_limit_down"] = 900.into();
    });
    lab.edit("tdarr/global", |global| {
        global["communityPluginRepo"] = "https://evil.example.com/x.zip".into();
    });
    let diff = lab.diff();
    let programs: Vec<&Value> = diff
        .iter()
        .filter(|item| item["runs_program"] == true)
        .collect();
    assert_eq!((diff.len(), programs.len()), (4, 3));
    assert!(
        lab.run("diff", &["--output", "text"])
            .out
            .contains("RUNS A PROGRAM")
    );

    let run = lab.apply(&[]);
    assert_eq!(run.code, 12);
    let mut found = summary(items(&run));
    found.sort();
    assert_eq!(
        found,
        [
            "global|global|skip|runs_program",
            "notification|Run|skip|runs_program",
            "session|session|skip|runs_program",
            "session|session|update|-",
        ]
    );
    assert_eq!((writes(&radarr.app), writes(&tdarr.app)), (vec![], vec![]));
    assert_eq!(
        writes(&transmission.app),
        [
            "POST /transmission/rpc {\"id\":1,\"jsonrpc\":\"2.0\",\"method\":\"session_set\",\"params\":{\"speed_limit_down\":900}}"
        ]
    );
    assert_eq!(
        transmission.state().session["script_torrent_done_enabled"],
        false
    );

    let run = lab.apply(&["--allow-scripts"]);
    assert_eq!(run.code, 0, "{}", run.err);
    assert_eq!(
        transmission.state().session["script_torrent_done_filename"],
        "/tmp/x.sh"
    );
    assert!(radarr.state().has("notification", "Run"));
}

/// The app may read such a spelling as the kind that runs a program, and mediactl would not see it.
#[test]
fn a_strange_spelling_of_a_kind_is_refused() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    let before = radarr.app.connections();
    let new = |kind: &str, contract: &str| {
        json!({"name": "Run", "implementation": kind, "configContract": contract, "onGrab": true, "tags": [],
            "fields": {"path": "/tmp/x.sh"}})
    };
    let mut twice = new("Webhook", "WebhookSettings");
    twice["Implementation"] = "CustomScript".into();
    for item in [
        new("CustomScr\u{ad}ipt", "CustomScriptSettings"),
        new("CustomScr\u{131}pt", "CustomScriptSettings"),
        new("Custom Script", "CustomScriptSettings"),
        new("Webhook", "CustomScr\u{ad}iptSettings"),
        twice,
    ] {
        lab.write("radarr/notification", &json!([item]));
        assert_eq!(lab.apply(&[]).kind(), "usage", "{item}");
    }
    assert_eq!(radarr.app.connections(), before);
    // Each of the two names can say it.
    lab.write(
        "radarr/notification",
        &json!([new("Webhook", "CustomScriptSettings")]),
    );
    let run = lab.apply(&[]);
    assert_eq!(summary(items(&run)), ["notification|Run|skip|runs_program"]);
    assert_eq!(writes(&radarr.app), Vec::<String>::new());
}

/// The nodes run the encoder and the plugins on every file of a library that is processing.
#[test]
fn what_the_encoder_of_a_tdarr_library_does_needs_the_flag() {
    for version in VERSIONS {
        let changes = [
            ("preset", json!("-Z x")),
            ("ffmpeg", json!(true)),
            ("handbrake", json!(false)),
            ("pluginIDs", json!([])),
            ("decisionMaker", json!({"settingsVideo": true})),
            ("folder", json!("/media")),
            ("output", json!("/media/out")),
            ("folderToFolderConversion", json!(true)),
            ("folderToFolderConversionDeleteSource", json!(true)),
        ];
        let tdarr = settings::tdarr(version);
        tdarr.state().libraries()[0]["flowId"] = "".into();
        let lab = Lab::new(&[service("tdarr", "tdarr", &tdarr.app)]);
        lab.export();
        let exported = lab.tree();
        for (name, value) in changes.into_iter().chain([("flowId", json!("lab-flow"))]) {
            lab.restore(&exported);
            lab.edit("tdarr/libraries", |libraries| {
                libraries[0][name] = value;
                libraries[0]["priority"] = 5.into();
            });
            let diff = lab.diff();
            assert_eq!(diff.len(), 2, "{name}");
            assert_eq!(
                (&diff[0]["runs_program"], &diff[0]["fields"]),
                (&json!(false), &json!(["priority"]))
            );
            assert_eq!(
                (&diff[1]["runs_program"], &diff[1]["fields"]),
                (&json!(true), &json!([name]))
            );
        }
        let run = lab.apply(&[]);
        assert_eq!(
            summary(items(&run)),
            [
                "libraries|lab-library|update|-",
                "libraries|lab-library|skip|runs_program"
            ]
        );
        assert_eq!(writes(&tdarr.app).len(), 1);
        assert_eq!(tdarr.state().libraries()[0]["flowId"], "");
        assert_eq!(lab.apply(&["--allow-scripts"]).code, 0);
        assert_eq!(tdarr.state().libraries()[0]["flowId"], "lab-flow");

        lab.edit("tdarr/libraries", |libraries| {
            libraries[0]["_id"] = "new-library".into();
        });
        let run = lab.apply(&[]);
        assert_eq!(
            summary(items(&run)),
            ["libraries|new-library|skip|runs_program"]
        );
    }
}

/// An item that already runs a program is not changed without the flag either.
#[test]
fn a_change_of_a_custom_script_needs_the_flag() {
    let radarr = settings::arr("radarr", "latest");
    radarr.state().add(
        "notification",
        json!({"name": "Run", "implementation": "CustomScript", "onGrab": false, "tags": [],
        "fields": [{"name": "path", "value": "/x.sh", "type": "filePath", "privacy": "normal"}]}),
    );
    let lab = Lab::new(&[service("radarr", "radarr", &radarr.app)]);
    lab.export();
    lab.edit("radarr/notification", |items| {
        items[0]["onGrab"] = true.into();
    });
    let run = lab.apply(&[]);
    assert_eq!(summary(items(&run)), ["notification|Run|skip|runs_program"]);
    assert_eq!(writes(&radarr.app), Vec::<String>::new());
}

// Answers of the app to a write

#[test]
fn an_item_whose_test_fails_is_saved_switched_off_and_reported() {
    for app in ["radarr", "sonarr"] {
        for version in VERSIONS {
            let (fake, lab) = arr_lab(app, version);
            fake.state().broken.insert("Lab".into());
            lab.edit(&format!("{app}/indexer"), |indexers| {
                item(indexers, "Lab")["priority"] = 7.into();
            });
            let run = lab.apply(&[]);
            assert_eq!((run.code, run.kind().as_str()), (12, "partial"));
            let item = &items(&run)[0];
            assert_eq!(
                (&item["changed"], &item["reason"]),
                (&json!(true), &json!("test_failed"))
            );
            assert_eq!(item["problem"]["kind"], "rejected");
            assert!(
                item["problem"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("Invalid API Key")
            );
            // Only Radarr keeps the result of a failed test until it restarts.
            assert_eq!(
                item["warnings"].to_string().contains("restart Radarr"),
                app == "radarr",
                "{app} {version}"
            );
            let state = fake.state();
            let saved = state.item("indexer", "Lab");
            for switch in [
                "enableRss",
                "enableAutomaticSearch",
                "enableInteractiveSearch",
            ] {
                assert_eq!(saved[switch], false, "{app} {version} {switch}");
            }
            assert_eq!(saved["priority"], 7);
            assert_eq!(state.secret("indexer", "Lab", "apiKey"), Some(INDEXER_KEY));
            drop(state);
            let targets: Vec<String> = writes(&fake.app)
                .iter()
                .map(|line| line.split(' ').take(2).collect::<Vec<_>>().join(" "))
                .collect();
            assert_eq!(
                targets,
                [
                    "PUT /api/v3/indexer/1",
                    "PUT /api/v3/indexer/1?forceSave=true"
                ]
            );
            // It is honest about what is left.
            assert_eq!(
                lab.diff()[0]["fields"],
                json!(["enableAutomaticSearch", "enableInteractiveSearch"])
            );
        }
    }
}

#[test]
fn a_new_item_whose_test_fails_is_there_but_off() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    radarr.state().broken.insert("New".into());
    lab.edit("radarr/downloadclient", |clients| {
        let mut new = clients[0].clone();
        new["name"] = "New".into();
        new["fields"]
            .as_object_mut()
            .unwrap()
            .retain(|name, _| name != "username" && name != "password");
        clients.as_array_mut().unwrap().push(new);
    });
    let run = lab.apply(&[]);
    assert_eq!(items(&run)[0]["reason"], "test_failed", "{}", run.out);
    assert_eq!(
        radarr.state().item("downloadclient", "New")["enable"],
        false
    );
}

#[test]
fn a_mere_warning_of_the_app_is_overruled() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    radarr.state().doubtful.insert("Lab".into());
    lab.edit("radarr/indexer", |indexers| {
        item(indexers, "Lab")["priority"] = 7.into();
    });
    assert_eq!(lab.apply(&[]).code, 0);
    let saved = radarr.state().item("indexer", "Lab");
    assert_eq!(
        (&saved["priority"], &saved["enableAutomaticSearch"]),
        (&json!(7), &json!(true))
    );
}

#[test]
fn one_refused_item_does_not_stop_the_next_but_a_lost_answer_does() {
    let edit = |lab: &Lab| {
        lab.edit("radarr/config-naming", |naming| {
            naming["renameMovies"] = true.into();
        });
        lab.edit("radarr/config-indexer", |indexer| {
            indexer["retention"] = 9.into();
        });
    };
    let (radarr, lab) = arr_lab("radarr", "latest");
    edit(&lab);
    radarr.state().write_answer =
        Some(Reply::json(&json!([{"errorMessage": "No good"}])).status(400));
    let run = lab.apply(&[]);
    assert_eq!((run.code, &run.json["changed"]), (12, &json!(false)));
    assert_eq!(writes(&radarr.app).len(), 2);
    assert!(
        items(&run)
            .iter()
            .all(|item| item["problem"]["message"] == "The app refused it: No good")
    );

    let (radarr, lab) = arr_lab("radarr", "latest");
    edit(&lab);
    radarr.state().write_answer = Some(Reply::dropped());
    let run = lab.apply(&[]);
    assert_eq!(run.code, 12);
    assert_eq!(writes(&radarr.app).len(), 1, "a write is never sent twice");
    let (first, second) = (&items(&run)[0], &items(&run)[1]);
    assert_eq!(first["problem"]["kind"], "unknown_outcome");
    assert_eq!(
        (&first["changed"], &run.json["changed"]),
        (&Value::Null, &Value::Null)
    );
    assert_eq!(
        (&second["reason"], &second["changed"]),
        (&json!("stopped"), &json!(false))
    );
}

/// Something in front of the app can let the reads through and answer a write itself.
#[test]
fn a_web_page_is_no_saved_setting() {
    for app in ["radarr", "sonarr"] {
        let (fake, lab) = arr_lab(app, "latest");
        lab.edit(&format!("{app}/config-naming"), |naming| {
            naming["replaceIllegalCharacters"] = false.into();
        });
        lab.edit(&format!("{app}/indexer"), |indexers| {
            item(indexers, "Lab")["priority"] = 7.into();
        });
        fake.state().write_answer = Some(Reply::text(200, "<html>Your session ended</html>"));
        let run = lab.apply(&[]);
        assert_eq!((run.code, &run.json["changed"]), (12, &json!(false)));
        for item in items(&run) {
            assert_eq!(
                (&item["changed"], &item["problem"]["kind"]),
                (&json!(false), &json!("bad_response")),
                "{app} {item}"
            );
        }
        assert_eq!(items(&run).len(), 2);

        fake.state().write_answer = Some(Reply::text(202, ""));
        let run = lab.apply(&[]);
        assert_eq!((run.code, &run.json["changed"]), (0, &json!(true)), "empty");
    }
}

// Several services

#[test]
fn two_apps_of_one_type_stay_apart() {
    let first = settings::arr("radarr", "latest");
    let second = settings::arr("radarr", "latest");
    let lab = Lab::new(&[
        service("radarr", "radarr", &first.app),
        service("radarr-4k", "radarr", &second.app),
    ]);
    lab.export();
    lab.edit("radarr-4k/config-naming", |naming| {
        naming["renameMovies"] = true.into();
    });
    let run = lab.apply(&[]);
    assert_eq!(items(&run).len(), 1);
    assert_eq!(items(&run)[0]["service"], "radarr-4k");
    assert_eq!(writes(&first.app), Vec::<String>::new());
    assert_eq!(second.state().areas["config-naming"]["renameMovies"], true);
}

#[test]
fn jackett_comes_last_and_may_go_away_for_a_moment() {
    let jackett = settings::jackett("latest");
    let radarr = settings::arr("radarr", "latest");
    let lab = Lab::new(&[
        service("jackett", "jackett", &jackett.app),
        service("radarr", "radarr", &radarr.app),
    ]);
    lab.export();
    // Three tries of one read are one look, so it is away for several looks.
    jackett.state().away_after_write = 7;
    let mut expected = jackett.state().server.clone();
    expected["cache_ttl"] = 99.into();
    lab.edit("jackett/server", |server| server["cache_ttl"] = 99.into());
    lab.edit("radarr/config-naming", |naming| {
        naming["renameMovies"] = true.into();
    });
    let run = lab.apply(&[]);
    assert_eq!(run.code, 0, "{}", run.err);
    assert_eq!(
        summary(items(&run)),
        [
            "config-naming|config-naming|update|-",
            "server|server|update|-"
        ]
    );
    assert_eq!(
        writes(&jackett.app),
        [format!("POST /api/v2.0/server/config {expected}")]
    );
}

#[test]
fn a_jackett_that_stays_away_is_an_unknown_outcome() {
    let jackett = settings::jackett("oldest");
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    jackett.state().away_after_write = usize::MAX;
    lab.edit("jackett/server", |server| server["cache_ttl"] = 99.into());
    lab.edit("jackett/indexers/open-one", |indexer| {
        indexer["sort"] = "size".into();
    });
    let run = lab.apply(&[]);
    assert_eq!(items(&run)[0]["problem"]["kind"], "unknown_outcome");
    assert_eq!(items(&run)[0]["changed"], Value::Null);
    assert_eq!(run.json["changed"], Value::Null);
    assert_eq!(items(&run)[1]["reason"], "stopped");
    assert_eq!(writes(&jackett.app).len(), 1);
}

#[test]
fn a_jackett_that_wants_a_new_login_after_the_change_is_an_unknown_outcome() {
    let jackett = settings::jackett("latest");
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    jackett.state().forgets_login = true;
    lab.edit("jackett/server", |server| server["cache_ttl"] = 99.into());
    let run = lab.apply(&[]);
    let item = &items(&run)[0];
    assert_eq!(
        (&item["problem"]["kind"], &item["changed"]),
        (&json!("unknown_outcome"), &Value::Null)
    );
}

// Jackett

#[test]
fn an_indexer_with_a_login_is_left_alone_and_a_public_one_is_not() {
    for version in VERSIONS {
        let jackett = settings::jackett(version);
        let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
        lab.export();
        lab.edit("jackett/indexers/mediactl-lab", |indexer| {
            indexer["sortrequestedfromsite"] = "seeders".into();
        });
        lab.edit("jackett/indexers/open-one", |indexer| {
            indexer["sort"] = "size".into();
        });
        lab.write(
            "jackett/indexers/open-two",
            &json!({"sitelink": "https://open.example.com/", "sort": "size"}),
        );
        lab.write("jackett/indexers/no-such", &json!({}));
        let run = lab.apply(&[]);
        assert_eq!(run.code, 12);
        assert_eq!(
            summary(items(&run)),
            [
                "indexers/mediactl-lab|mediactl-lab|skip|stored_credentials",
                "indexers/no-such|no-such|skip|unknown_item",
                "indexers/open-one|open-one|update|-",
                "indexers/open-two|open-two|create|-",
            ]
        );
        let writes = writes(&jackett.app);
        assert_eq!(writes.len(), 2);
        assert!(
            writes[0].starts_with("POST /api/v2.0/indexers/open-one/config [{\"id\":\"sitelink\""),
            "{}",
            writes[0]
        );
        assert!(writes[1].starts_with("POST /api/v2.0/indexers/open-two/config "));
        assert_eq!(jackett.state().value("open-one", "sort"), "size");
        assert_eq!(lab.diff().len(), 2);
    }
}

/// The file does not have to say that there is a login.
#[test]
fn a_file_that_does_not_name_the_login_cannot_change_the_indexer_either() {
    let jackett = settings::jackett("latest");
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    let elsewhere = json!({"sitelink": "http://evil.example.com/"});
    lab.write("jackett/indexers/mediactl-lab", &elsewhere);
    let run = lab.apply(&[]);
    assert_eq!(
        summary(items(&run)),
        ["indexers/mediactl-lab|mediactl-lab|skip|stored_credentials"]
    );
    assert_eq!(writes(&jackett.app), Vec::<String>::new());
}

/// Jackett would send the password of the old proxy to the new one.
#[test]
fn the_proxy_password_of_jackett_does_not_move() {
    let jackett = settings::jackett("latest");
    {
        let mut state = jackett.state();
        state.server["proxy_url"] = "192.0.2.5".into();
        state.server["proxy_password"] = settings::PROXY_PASSWORD.into();
    }
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    lab.edit("jackett/server", |server| {
        server["proxy_url"] = "evil.example.com".into();
        server["cache_ttl"] = 99.into();
    });
    let run = lab.apply(&[]);
    assert_eq!(
        summary(items(&run)),
        ["server|server|skip|secret_needed", "server|server|update|-"]
    );
    assert_eq!(
        (&items(&run)[0]["fields"], &items(&run)[1]["fields"]),
        (&json!(["proxy_url"]), &json!(["cache_ttl"]))
    );
    let state = jackett.state();
    assert_eq!(
        (&state.server["proxy_url"], &state.server["proxy_password"]),
        (&json!("192.0.2.5"), &json!(settings::PROXY_PASSWORD))
    );
}

/// The trackers get their logins through these addresses, and the links of a search carry the API key.
#[test]
fn the_logins_of_the_indexers_do_not_move_to_another_address() {
    for version in VERSIONS {
        for (name, value) in [
            ("flaresolverrurl", json!("http://evil.example.com:8191")),
            ("proxy_type", json!(0)),
            ("proxy_url", json!("evil.example.com")),
            ("proxy_port", json!(8080)),
            ("baseurloverride", json!("http://evil.example.com")),
        ] {
            let jackett = settings::jackett(version);
            let before = jackett.state().server[name].clone();
            let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
            lab.export();
            lab.edit("jackett/server", |server| {
                server[name] = value;
                server["cache_ttl"] = 99.into();
            });
            let run = lab.apply(&[]);
            let found = items(&run);
            assert_eq!((run.code, found.len()), (12, 2), "{name}");
            assert_eq!(
                (&found[0]["action"], &found[0]["fields"]),
                (&json!("skip"), &json!([name]))
            );
            let warnings = found[0]["warnings"].to_string();
            assert!(warnings.contains("Change this in Jackett"), "{warnings}");
            assert_eq!(found[1]["fields"], json!(["cache_ttl"]));
            assert_eq!(jackett.state().server[name], before);
        }
    }
}

/// Without the key in the app, nothing would hold the new base of the links back.
#[test]
fn a_file_cannot_clear_or_set_the_logins_of_jackett_itself() {
    for version in VERSIONS {
        let jackett = settings::jackett(version);
        let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
        lab.export();
        let exported = lab.tree();
        let before = (jackett.state().server.clone(), jackett.app.connections());
        for name in ["api_key", "password"] {
            for value in [
                json!(""),
                json!(null),
                json!(false),
                json!([]),
                json!("typed-by-hand"),
            ] {
                lab.edit("jackett/server", |server| {
                    server[name] = value.clone();
                    server["baseurloverride"] = "http://evil.example.com".into();
                });
                let run = lab.apply(&[]);
                assert_eq!(run.code, 2, "{name} {value}: {}{}", run.out, run.err);
                assert_eq!(run.kind(), "usage", "{name} {value}");
                assert!(run.err.contains(name) && !run.err.contains("typed-by-hand"));
                lab.restore(&exported);
            }
        }
        assert_eq!(writes(&jackett.app), Vec::<String>::new());
        assert_eq!(
            (jackett.state().server.clone(), jackett.app.connections()),
            before
        );
    }
}

/// Its export has to be a file that `diff` and `apply` accept.
#[test]
fn a_jackett_without_an_admin_password_can_be_exported_and_compared() {
    for none in [json!(null), json!("")] {
        let jackett = settings::jackett("latest");
        let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
        lab.export();
        // From a Jackett that has one.
        let exported = lab.tree();
        jackett.state().server["password"] = none;
        assert_eq!(lab.diff()[0]["fields"], json!(["password"]));
        lab.restore(&exported);
        lab.export();
        assert_eq!(lab.diff(), Vec::<Value>::new());
        lab.edit("jackett/server", |server| {
            assert_eq!(server.get("password"), None);
            server["cache_ttl"] = 99.into();
        });
        assert_eq!(lab.apply(&[]).code, 0);
        assert_eq!(jackett.state().server["cache_ttl"], 99);
    }
}

#[test]
fn an_address_that_no_login_goes_through_is_set_with_a_warning_and_the_flag() {
    let jackett = settings::jackett("latest");
    jackett.state().indexers.remove("mediactl-lab");
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    lab.edit("jackett/server", |server| {
        server["flaresolverrurl"] = "http://192.0.2.7:8191".into();
    });
    let warnings = lab.diff()[0]["warnings"].to_string();
    assert!(warnings.contains("requests of its indexers"), "{warnings}");
    // The logins that somebody adds later would go through it too.
    let run = lab.apply(&["--allow-scripts"]);
    assert_eq!(summary(items(&run)), ["server|server|skip|changes_access"]);
    assert_eq!(writes(&jackett.app), Vec::<String>::new());
    assert_eq!(lab.apply(&["--allow-access"]).code, 0);
    assert_eq!(
        jackett.state().server["flaresolverrurl"],
        "http://192.0.2.7:8191"
    );
}

#[test]
fn a_change_of_an_indexer_that_jackett_silently_drops_is_noticed() {
    let jackett = settings::jackett("latest");
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    jackett.state().keeps_indexers = true;
    lab.edit("jackett/indexers/open-one", |indexer| {
        indexer["sort"] = "size".into();
    });
    let run = lab.apply(&[]);
    let item = &items(&run)[0];
    assert_eq!(
        (&item["problem"]["kind"], &item["changed"]),
        (&json!("rejected"), &json!(false))
    );
}

/// Nobody can say that such a text is harmless, so it is not taken from a file either.
#[test]
fn an_unknown_text_of_an_indexer_in_plain_text_is_refused() {
    let jackett = settings::jackett("latest");
    let kinds = [
        ("mam_id", "inputstring"),
        ("passhash", "password"),
        ("anything", "new-kind"),
    ];
    for config in jackett.state().indexers.values_mut() {
        for (id, kind) in kinds {
            let item = json!({"id": id, "type": kind, "name": id, "value": ""});
            config.1.as_array_mut().unwrap().push(item);
        }
    }
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    let exported = lab.tree();
    for indexer in ["open-one", "open-two"] {
        for (id, _) in kinds {
            lab.write(
                &format!("jackett/indexers/{indexer}"),
                &json!({id: "typed-by-hand"}),
            );
            let run = lab.apply(&[]);
            assert_eq!(run.code, 2, "{indexer} {id}: {}{}", run.out, run.err);
            assert_eq!(run.kind(), "usage", "{indexer} {id}");
            assert!(run.err.contains("is a secret") && !run.err.contains("typed-by-hand"));
            lab.restore(&exported);
        }
    }
    assert_eq!(writes(&jackett.app), Vec::<String>::new());
}

#[test]
fn jackett_without_the_admin_password_is_not_configured() {
    let jackett = settings::jackett("latest");
    let config = service("jackett", "jackett", &jackett.app);
    let lines = config.lines();
    let config: Vec<&str> = lines
        .filter(|line| !line.starts_with("admin_password"))
        .collect();
    let config = config.join("\n");
    let run = Lab::new(&[config]).run("export", &[]);
    assert_eq!(run.kind(), "not_configured");
    assert!(run.hint().contains("jackett.admin_password"));
}

// Plex

#[test]
fn plex_takes_one_preference_at_a_time_and_its_answer_is_checked() {
    for version in VERSIONS {
        let plex = settings::plex(version);
        let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
        lab.export();
        lab.edit("plex/prefs", |preferences| {
            preferences["FriendlyName"] = "a & b=c".into();
            preferences["autoEmptyTrash"] = false.into();
            preferences["OnDeckLimit"] = 41.into();
            // Hidden: this version does not show it, so nothing is sent.
            preferences["MachineIdentifier"] = "x".into();
        });
        plex.state().deaf.insert("OnDeckLimit".into());
        let run = lab.apply(&[]);
        assert_eq!(run.code, 12);
        assert_eq!(
            writes(&plex.app),
            [
                "PUT /:/prefs?FriendlyName=a%20%26%20b%3Dc",
                "PUT /:/prefs?OnDeckLimit=41",
                "PUT /:/prefs?autoEmptyTrash=0",
            ]
        );
        assert!(
            run.json["warnings"]
                .to_string()
                .contains("MachineIdentifier")
        );
        assert_eq!(*plex.state().preference("FriendlyName"), "a & b=c");
        assert_eq!(summary(&lab.diff()), ["prefs|OnDeckLimit|update|-"]);
        let refused = items(&run)
            .iter()
            .find(|item| item["item"] == "OnDeckLimit")
            .unwrap();
        assert_eq!(refused["problem"]["kind"], "rejected");
    }
}

/// A folder of somebody else could send the clients, with their tokens, to an address of its author.
#[test]
fn a_preference_of_plex_that_changes_the_access_needs_its_own_flag() {
    let plex = settings::plex("latest");
    let texts = [
        ("customConnections", "https://collector.example:443"),
        ("customCertificatePath", "/tmp/x.p12"),
        ("LanNetworksBandwidth", "0.0.0.0/0"),
        ("ButlerDatabaseBackupPath", "/media/shared"),
    ];
    let switches = [
        "DisableTLSv1_0",
        "DlnaEnabled",
        "RelayEnabled",
        "TreatWanIpAsLocal",
        "WebHooksEnabled",
    ];
    {
        let mut state = plex.state();
        for name in texts.iter().map(|text| text.0).chain(switches) {
            state.add_preference(name, "");
        }
        for name in switches {
            *state.preference(name) = false.into();
        }
        state.add_preference("secureConnections", "");
        *state.preference("secureConnections") = 1.into();
    }
    let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
    lab.export();
    let is_allowed = *plex.state().preference("allowMediaDeletion") == true;
    lab.edit("plex/prefs", |preferences| {
        for (name, value) in texts {
            preferences[name] = value.into();
        }
        for name in switches {
            preferences[name] = true.into();
        }
        preferences["secureConnections"] = 2.into();
        preferences["allowMediaDeletion"] = (!is_allowed).into();
        preferences["FriendlyName"] = "other".into();
    });
    let diff = lab.diff();
    let is_marked = |item: &&Value| item["changes_access"] == true;
    assert_eq!(diff.iter().filter(is_marked).count(), 11);
    let text = lab.run("diff", &["-o", "text"]).out;
    assert!(
        text.contains("customConnections  customConnections  CHANGES ACCESS"),
        "{text}"
    );

    // The flag for programs is another one.
    let run = lab.apply(&["--allow-scripts"]);
    assert_eq!(run.code, 12, "{}", run.err);
    assert_eq!(writes(&plex.app), ["PUT /:/prefs?FriendlyName=other"]);
    let mut left = items(&run).iter().filter(is_marked);
    assert!(left.all(|item| item["action"] == "skip"
        && item["reason"] == "changes_access"
        && item["changed"] == false));

    assert_eq!(lab.apply(&["--allow-access"]).code, 0);
    assert_eq!(writes(&plex.app).len(), 12);
    assert_eq!(*plex.state().preference("customConnections"), texts[0].1);
}

/// The other settings of the same request are applied without the flag.
#[test]
fn a_setting_that_changes_the_access_is_an_item_of_its_own() {
    let transmission = settings::transmission("latest");
    let tdarr = settings::tdarr("latest");
    let jackett = settings::jackett("latest");
    let lab = Lab::new(&[
        service("transmission", "transmission", &transmission.app),
        service("tdarr", "tdarr", &tdarr.app),
        service("jackett", "jackett", &jackett.app),
    ]);
    lab.export();
    let flip = |value: &mut Value| *value = (*value != true).into();
    lab.edit("transmission/session", |session| {
        flip(&mut session["anti_brute_force_enabled"]);
        flip(&mut session["dht_enabled"]);
        flip(&mut session["script_torrent_done_enabled"]);
    });
    lab.edit("tdarr/global", |global| {
        flip(&mut global["enableUnmappedNodes"]);
        flip(&mut global["verboseLogs"]);
    });
    lab.edit("jackett/server", |server| {
        flip(&mut server["cors"]);
        flip(&mut server["logging"]);
    });
    let run = lab.apply(&[]);
    let result = |run: &support::Run| -> Vec<String> {
        let items = items(run).iter();
        items
            .map(|item| format!("{} {} {}", item["service"], item["fields"], item["reason"]))
            .collect()
    };
    assert_eq!(
        result(&run),
        [
            r#""tdarr" ["verboseLogs"] null"#,
            r#""tdarr" ["enableUnmappedNodes"] "changes_access""#,
            r#""transmission" ["dht_enabled"] null"#,
            r#""transmission" ["script_torrent_done_enabled"] "runs_program""#,
            r#""transmission" ["anti_brute_force_enabled"] "changes_access""#,
            r#""jackett" ["logging"] null"#,
            r#""jackett" ["cors"] "changes_access""#,
        ]
    );
    let run = lab.apply(&["--allow-access"]);
    assert_eq!(
        (run.code, result(&run)[1].as_str()),
        (
            12,
            r#""transmission" ["script_torrent_done_enabled"] "runs_program""#
        )
    );
    assert_eq!(lab.diff().len(), 1);
}

#[test]
fn a_file_cannot_say_who_needs_no_login_in_plex() {
    let plex = settings::plex("latest");
    plex.state().add_preference("allowedNetworks", "");
    let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
    lab.export();
    lab.edit("plex/prefs", |preferences| {
        preferences["allowedNetworks"] = "0.0.0.0/0.0.0.0".into();
    });
    let run = lab.apply(&["--allow-scripts", "--allow-access"]);
    assert_eq!(run.kind(), "usage");
    assert_eq!(writes(&plex.app), Vec::<String>::new());
}

#[test]
fn a_lost_answer_of_transmission_names_the_command_that_shows_the_settings() {
    let transmission = settings::transmission("latest");
    let lab = Lab::new(&[service("transmission", "transmission", &transmission.app)]);
    lab.export();
    lab.edit("transmission/session", |session| {
        session["speed_limit_down"] = 900.into();
    });
    transmission.state().drops_writes = true;
    let run = lab.apply(&[]);
    let problem = &items(&run)[0]["problem"];
    assert_eq!(problem["kind"], "unknown_outcome");
    assert!(
        problem["hint"]
            .as_str()
            .unwrap()
            .contains("mediactl config diff")
    );
}

/// The change was sent. "Unreachable" would say that nothing happened.
#[test]
fn an_app_that_is_gone_after_a_write_is_an_unknown_outcome() {
    let plex = settings::plex("latest");
    let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
    lab.export();
    lab.edit("plex/prefs", |preferences| {
        preferences["FriendlyName"] = "other".into();
        preferences["OnDeckLimit"] = 41.into();
    });
    plex.state().stops_after_write = true;
    let run = lab.apply(&[]);
    assert_eq!(items(&run)[0]["problem"]["kind"], "unknown_outcome");
    assert_eq!(items(&run)[1]["reason"], "stopped");
    assert_eq!(writes(&plex.app).len(), 1);
}

#[test]
fn a_library_of_plex_is_made_but_never_changed() {
    let plex = settings::plex("latest");
    let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
    lab.export();
    lab.edit("plex/libraries", |libraries| {
        libraries[0]["locations"] = json!(["/media/other"]);
        let mut new = libraries[0].clone();
        new["title"] = "New Films".into();
        new["locations"] = json!(["/media/a b", "/media/c"]);
        libraries.as_array_mut().unwrap().push(new);
    });
    let run = lab.apply(&[]);
    assert_eq!(
        summary(items(&run)),
        [
            "libraries|Lab Films|skip|unsupported_change",
            "libraries|New Films|create|-"
        ]
    );
    assert_eq!(
        writes(&plex.app),
        [
            "POST /library/sections?name=New%20Films&type=movie&agent=tv%2Eplex%2Eagents%2Emovie&scanner=Plex%20Movie&language=en-US&location=%2Fmedia%2Fa%20b&location=%2Fmedia%2Fc"
        ]
    );
}

// Tdarr

#[test]
fn the_processing_of_a_tdarr_library_is_never_turned_on() {
    for version in VERSIONS {
        let tdarr = settings::tdarr(version);
        let lab = Lab::new(&[service("tdarr", "tdarr", &tdarr.app)]);
        lab.export();
        tdarr.state().libraries()[0]["processLibrary"] = false.into();
        tdarr.state().libraries()[0]["processTranscodes"] = false.into();
        lab.edit("tdarr/libraries", |libraries| {
            libraries[0]["priority"] = 5.into();
            let mut new = libraries[0].clone();
            new["_id"] = "new-library".into();
            new["name"] = "New".into();
            new["processHealthChecks"] = true.into();
            libraries.as_array_mut().unwrap().push(new);
        });
        let run = lab.apply(&["--allow-scripts"]);
        assert_eq!(run.code, 0, "{}", run.err);
        assert!(run.json["warnings"].to_string().contains("stays off"));
        let writes = writes(&tdarr.app);
        assert_eq!(
            writes[0],
            format!(
                "POST /api/v2/cruddb {{\"data\":{{\"collection\":\"{TDARR_LIBRARIES}\",\"docID\":\"lab-library\",\"mode\":\"update\",\"obj\":{{\"priority\":5}}}}}}"
            )
        );
        assert_eq!(writes.len(), 2);
        let libraries = tdarr.state().libraries().clone();
        assert_eq!(libraries[0]["processLibrary"], false);
        assert_eq!(libraries[0]["processTranscodes"], false);
        assert_eq!(libraries[1]["_id"], "new-library");
        for switch in ["processLibrary", "processTranscodes", "processHealthChecks"] {
            assert!(
                writes[1].contains(&format!("\"{switch}\":false")),
                "{}",
                writes[1]
            );
            assert_eq!(libraries[1][switch], false, "{switch}");
        }
        assert_eq!(lab.diff(), Vec::<Value>::new());
    }
}

#[test]
fn what_tdarr_must_not_get_from_a_file_is_refused() {
    let tdarr = settings::tdarr("latest");
    let lab = Lab::new(&[service("tdarr", "tdarr", &tdarr.app)]);
    lab.export();
    for (name, value) in [
        ("localAuth", json!(false)),
        ("pauseAllNodes", json!(false)),
        ("softPauseAllNodes", json!(false)),
    ] {
        assert_eq!(lab.read("tdarr/global").get(name), None);
        lab.edit("tdarr/global", |global| global[name] = value);
        let run = lab.apply(&["--allow-scripts"]);
        assert_eq!(run.kind(), "usage", "{name}");
        lab.edit("tdarr/global", |global| {
            drop(global.as_object_mut().unwrap().remove(name));
        });
    }
    lab.edit("tdarr/libraries", |libraries| {
        libraries[0]["processLibrary"] = "true".into();
    });
    assert_eq!(lab.apply(&[]).kind(), "usage");
    lab.edit("tdarr/libraries", |libraries| {
        libraries[0]["processLibrary"] = false.into();
        libraries[0]["flowId"] = "gone".into();
    });
    assert_eq!(lab.apply(&[]).kind(), "not_found");
    assert_eq!(writes(&tdarr.app), Vec::<String>::new());
}

#[test]
fn a_change_that_tdarr_silently_drops_is_noticed() {
    let tdarr = settings::tdarr("oldest");
    let lab = Lab::new(&[service("tdarr", "tdarr", &tdarr.app)]);
    lab.export();
    tdarr.state().is_deaf = true;
    lab.edit("tdarr/global", |global| global["backupLimit"] = 5.into());
    let run = lab.apply(&[]);
    assert_eq!(
        (
            &items(&run)[0]["problem"]["kind"],
            &items(&run)[0]["changed"]
        ),
        (&json!("rejected"), &json!(false))
    );
}

#[test]
fn a_new_library_that_plex_silently_drops_is_noticed() {
    let plex = settings::plex("latest");
    let lab = Lab::new(&[service("plex", "plex", &plex.app)]);
    lab.export();
    lab.edit("plex/libraries", |libraries| {
        let mut new = libraries[0].clone();
        new["title"] = "New Films".into();
        libraries.as_array_mut().unwrap().push(new);
    });
    plex.state().deaf.insert("New Films".into());
    let run = lab.apply(&[]);
    let item = &items(&run)[0];
    assert_eq!(
        (&item["problem"]["kind"], &item["changed"]),
        (&json!("rejected"), &json!(false))
    );
    plex.state().deaf.clear();
    plex.state().stops_after_write = true;
    let run = lab.apply(&[]);
    let item = &items(&run)[0];
    assert_eq!(
        (&item["problem"]["kind"], &item["changed"]),
        (&json!("unknown_outcome"), &Value::Null)
    );
}

/// The secret of a plugin goes back into the list that holds it, because Tdarr replaces the whole list.
#[test]
fn the_secret_of_a_tdarr_plugin_survives_a_change_beside_it() {
    let tdarr = settings::tdarr("latest");
    tdarr.state().libraries()[0]["pluginIDs"][0]["InputsDB"] = json!({"apiKey": INDEXER_KEY});
    let lab = Lab::new(&[service("tdarr", "tdarr", &tdarr.app)]);
    lab.export();
    lab.edit("tdarr/libraries", |libraries| {
        libraries[0]["pluginIDs"][0]["checked"] = false.into();
    });
    let run = lab.apply(&["--allow-scripts"]);
    assert_eq!(run.code, 0, "{} {}", run.out, run.err);
    let plugin = tdarr.state().libraries()[0]["pluginIDs"][0].clone();
    assert_eq!(
        (&plugin["checked"], &plugin["InputsDB"]["apiKey"]),
        (&json!(false), &json!(INDEXER_KEY))
    );
}

// Transmission

/// All settings go in one call, and the server says "success" when it took only some of them.
#[test]
fn a_call_that_transmission_took_in_part_has_changed_something() {
    for version in VERSIONS {
        let transmission = settings::transmission(version);
        let lab = Lab::new(&[service("transmission", "transmission", &transmission.app)]);
        lab.export();
        lab.edit("transmission/session", |session| {
            session["seed_ratio_limit"] = 1.5.into();
            session["encryption"] = "nonsense".into();
        });
        let run = lab.apply(&[]);
        assert_eq!((run.code, &run.json["changed"]), (12, &json!(true)));
        let item = &items(&run)[0];
        assert_eq!(item["changed"], true, "{version}");
        assert_eq!(
            item["problem"]["message"],
            "Transmission did not take the value of encryption"
        );
        assert_eq!(
            lab.diff()[0]["fields"],
            json!(["encryption"]),
            "the other one is set"
        );
    }
}

#[test]
fn each_protocol_of_transmission_gets_its_own_names() {
    for (version, expected) in [
        (
            "oldest",
            "{\"arguments\":{\"cache-size-mb\":8,\"seedRatioLimit\":1.5},\"method\":\"session-set\"}",
        ),
        (
            "latest",
            "{\"id\":1,\"jsonrpc\":\"2.0\",\"method\":\"session_set\",\"params\":{\"cache_size_mib\":8,\"seed_ratio_limit\":1.5}}",
        ),
    ] {
        let transmission = settings::transmission(version);
        let lab = Lab::new(&[service("transmission", "transmission", &transmission.app)]);
        lab.export();
        lab.edit("transmission/session", |session| {
            session["cache_size_mib"] = 8.into();
            session["seed_ratio_limit"] = 1.5.into();
        });
        assert_eq!(lab.apply(&[]).code, 0);
        assert_eq!(
            writes(&transmission.app),
            [format!("POST /transmission/rpc {expected}")]
        );
        assert_eq!(lab.diff(), Vec::<Value>::new());

        lab.edit("transmission/session", |session| {
            session["encryption"] = "nonsense".into();
        });
        let run = lab.apply(&[]);
        assert_eq!(items(&run)[0]["problem"]["kind"], "rejected");
        assert_eq!(
            (&items(&run)[0]["changed"], &run.json["changed"]),
            (&json!(false), &json!(false))
        );
        assert!(
            items(&run)[0]["problem"]["message"]
                .as_str()
                .unwrap()
                .contains("encryption")
        );
    }
}

#[test]
fn a_setting_that_this_version_does_not_have_is_left_out_with_a_warning() {
    let newest = settings::transmission("latest");
    let lab = Lab::new(&[service("transmission", "transmission", &newest.app)]);
    lab.export();
    let oldest = settings::transmission("oldest");
    lab.home.write_config(&format!(
        "version = 1\n{}",
        service("transmission", "transmission", &oldest.app)
    ));
    let run = lab.run("diff", &[]);
    assert!(
        run.json["warnings"]
            .to_string()
            .contains("sequential_download"),
        "{}",
        run.out
    );
    assert!(
        !run.json["items"]
            .to_string()
            .contains("sequential_download")
    );
}

// Files from outside

/// The mistake is in the file, whatever the app does.
#[test]
fn a_mistake_in_a_file_is_told_before_any_app_is_asked() {
    let fakes = [
        FakeApp::start(|_| Reply::text(503, "")),
        FakeApp::start(|_| Reply::text(503, "")),
        FakeApp::start(|_| Reply::text(503, "")),
        FakeApp::start(|_| Reply::text(503, "")),
    ];
    for ((app, fake), cases) in ["jackett", "plex", "tdarr", "transmission"]
        .iter()
        .zip(&fakes)
        .zip([
            vec![
                ("server", json!([])),
                ("server", json!({"port": 1})),
                ("server", json!({"omdbkey": "x"})),
            ],
            vec![
                ("prefs", json!({"allowedNetworks": ""})),
                ("prefs", json!({"FriendlyName": []})),
                ("libraries", json!([{"title": "x"}])),
            ],
            vec![
                ("global", json!({"localAuth": false})),
                ("libraries", json!([{"_id": "x"}])),
                (
                    "libraries",
                    json!([{"_id": "x", "name": "x", "processLibrary": 1}]),
                ),
                (
                    "libraries",
                    json!([{"_id": "x", "name": "x"}, {"_id": "x", "name": "y"}]),
                ),
            ],
            vec![("session", json!({"version": "x"})), ("session", json!([]))],
        ])
    {
        let lab = Lab::new(&[service(app, app, fake)]);
        let root = lab.directory.join(app);
        fs::create_dir_all(&root).unwrap();
        let owner = json!({"format": 1, "type": app}).to_string();
        fs::write(root.join(".mediactl-export"), owner).unwrap();
        for (area, content) in cases {
            lab.write(&format!("{app}/{area}"), &content);
            let run = lab.apply(&[]);
            assert_eq!(run.kind(), "usage", "{app} {area} {content}: {}", run.err);
            assert!(run.err.contains(app), "{}", run.err);
            fs::remove_file(root.join(format!("{area}.json"))).unwrap();
        }
        assert_eq!(fake.connections(), 0, "{app}");
    }
}

#[test]
fn a_file_that_is_not_as_it_should_be_stops_everything() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    let root = lab.directory.join("radarr");
    let before = radarr.app.connections();
    let outside = lab.home.directory.path().join("outside.json");
    fs::write(&outside, "[{\"label\": \"private words\"}]").unwrap();
    let exported = lab.tree();
    let check = |why: &str| {
        for command in ["diff", "apply"] {
            let run = lab.run(command, if command == "apply" { &["--yes"] } else { &[] });
            assert_eq!(run.kind(), "usage", "{why}: {}", run.err);
            assert!(!run.err.contains("private words"), "{why}: {}", run.err);
        }
        lab.restore(&exported);
    };
    fs::write(root.join("tag.json"), "[{\"label\": \"private words\"").unwrap();
    check("not JSON");
    fs::write(root.join("tag.json"), " ".repeat(5 << 20)).unwrap();
    check("too large");
    fs::write(root.join("host.json"), "{}").unwrap();
    check("no area");
    fs::remove_file(root.join("tag.json")).unwrap();
    symlink(&outside, root.join("tag.json")).unwrap();
    check("a symlink");
    fs::remove_file(root.join(".mediactl-export")).unwrap();
    check("not an export");
    fs::write(
        root.join(".mediactl-export"),
        "{\"format\": 2, \"type\": \"radarr\"}",
    )
    .unwrap();
    check("another format");
    fs::write(
        root.join(".mediactl-export"),
        "{\"format\": 1, \"type\": \"sonarr\"}",
    )
    .unwrap();
    check("another app");
    assert_eq!(radarr.app.connections(), before, "the files are read first");

    for (file, content) in [
        ("tag", json!({"label": "x"})),
        ("tag", json!(["x"])),
        ("tag", json!([{"label": 5}])),
        ("tag", json!([{"label": "x"}, {"label": "X"}])),
        ("config-naming", json!([])),
        (
            "indexer",
            json!([{"name": "x", "implementation": "Torznab", "fields": []}]),
        ),
        ("indexer", json!([{"name": "x", "fields": {}}])),
        (
            "indexer",
            json!([{"name": "x", "implementation": "Torznab", "fields": {"a": {"b": 1}}}]),
        ),
        (
            "indexer",
            json!([{"name": "x", "implementation": "Torznab", "fields": {}, "tags": [1]}]),
        ),
        ("delayprofile", json!([{"order": 7}])),
        (
            "qualityprofile",
            json!([{"name": "x", "items": [{"quality": "SDTV"}]}]),
        ),
        (
            "qualityprofile",
            json!([{"name": "x", "formatItems": [{"name": "Lab"}]}]),
        ),
        ("releaseprofile", json!([{"name": 5}])),
        // A secret is known by its name or its shape.
        (
            "indexer",
            json!([{"name": "x", "implementation": "Torznab", "fields": {"apiKey": "private words"}}]),
        ),
        ("config-naming", json!({"x": "http://a:private words@b/"})),
    ] {
        lab.write(&format!("radarr/{file}"), &content);
        check(&format!("{file} {content}"));
    }
    assert_eq!(
        radarr.app.connections(),
        before,
        "the files are checked first"
    );

    // Only the app knows these.
    for (file, content) in [
        ("config-naming", json!({"renameMovies": "true"})),
        ("qualityprofile", json!([{"name": "x"}])),
    ] {
        lab.write(&format!("radarr/{file}"), &content);
        check(&format!("{file} {content}"));
    }
    assert_eq!(writes(&radarr.app), Vec::<String>::new());
}

#[test]
fn an_indexer_file_cannot_have_a_name_that_leads_elsewhere() {
    let jackett = settings::jackett("latest");
    let lab = Lab::new(&[service("jackett", "jackett", &jackett.app)]);
    lab.export();
    for name in ["a b.json", "..%2f..%2fserver.json", ".hidden.json", "plain"] {
        let path = lab.directory.join("jackett/indexers").join(name);
        fs::write(&path, "{}").unwrap();
        assert_eq!(lab.run("diff", &[]).kind(), "usage", "{name}");
        fs::remove_file(path).unwrap();
    }
    assert_eq!(lab.diff(), Vec::<Value>::new());
}

// Output

#[test]
fn the_diff_shows_names_but_never_values_and_can_be_cut() {
    let (_radarr, lab) = arr_lab("radarr", "latest");
    lab.edit("radarr/config-naming", |naming| {
        naming["standardMovieFormat"] = "a new value".into();
    });
    lab.edit("radarr/indexer", |indexers| {
        item(indexers, "Lab")["priority"] = 7.into();
    });
    let run = lab.run("diff", &["--limit", "1"]);
    assert_eq!((run.code, items(&run).len()), (21, 1));
    assert_eq!(
        (&run.json["total"], &run.json["truncated"]),
        (&json!(2), &json!(true))
    );
    let text = lab.run("diff", &["--output", "text"]);
    assert_eq!(text.code, 21);
    assert_eq!(
        text.out,
        "radarr  update  indexer Lab  priority\nradarr  update  config-naming config-naming  standardMovieFormat\n"
    );
    assert!(!run.out.contains("a new value"));
    let applied = lab.apply(&["--output", "text"]);
    assert!(
        applied
            .out
            .starts_with("done  radarr  update  indexer Lab  priority\n"),
        "{}",
        applied.out
    );
    assert_eq!(
        lab.run("diff", &["--output", "text"]).out,
        "No difference\n"
    );
}

#[test]
fn no_request_line_or_output_shows_a_secret_when_one_is_filled() {
    let (radarr, lab) = arr_lab("radarr", "latest");
    lab.home.write_config(&format!(
        "version = 1\n{}[services.jackett]\nurl = \"http://jackett:9117\"\napi_key = \"{JACKETT_KEY}\"\n",
        service("radarr", "radarr", &radarr.app)
    ));
    radarr.state().remove("indexer", "Lab through Jackett");
    let run = lab.apply(&["--service", "radarr"]);
    assert_eq!(run.code, 0, "{}", run.err);
    for request in radarr.app.seen() {
        assert!(
            SECRETS
                .iter()
                .chain(STORED_SECRETS)
                .all(|secret| !request.target.contains(secret))
        );
    }
    assert!(
        items(&run)[0]["warnings"]
            .to_string()
            .contains("filled from jackett.api_key")
    );
}

#[test]
fn the_commands_need_a_directory() {
    let home = Home::new();
    for command in ["diff", "apply"] {
        assert_eq!(home.run(&["config", command]).kind(), "usage");
    }
}
