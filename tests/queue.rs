//! `queue`: what really happens to each download.

mod support;

use serde_json::{Value, json};
use support::apps::{self, RADARR_KEY, TRANSMISSION_PASSWORD};
use support::{FakeApp, Home, Reply};

/// Unix seconds, two days before the clock of the tests.
const TWO_DAYS_AGO: i64 = 1_781_352_000;

/// A Radarr with these items in its queue. The ID comes from the place.
fn radarr(items: &[Value]) -> FakeApp {
    let records: Vec<Value> = items
        .iter()
        .enumerate()
        .map(|(place, item)| {
            let mut record = json!({
                "id": place + 1, "movieId": place + 1, "title": format!("Film.{}", place + 1), "protocol": "torrent",
                "downloadId": format!("AB{}", place + 1), "status": "downloading",
                "trackedDownloadState": "downloading", "trackedDownloadStatus": "ok", "size": 100, "sizeleft": 100
            });
            for (name, value) in item.as_object().unwrap() {
                record[name] = value.clone();
            }
            record
        })
        .collect();
    FakeApp::start(move |_| {
        Reply::json(&json!({"totalRecords": records.len(), "records": records}))
    })
}

fn config(radarr: &FakeApp, transmission: Option<&str>) -> Home {
    let client = transmission.map_or_else(String::new, |url| {
        format!(
            "[services.transmission]\nurl = \"{url}/transmission/rpc\"\ntimeout_seconds = 1\nusername = \"admin\"\npassword = \"{TRANSMISSION_PASSWORD}\"\n"
        )
    });
    Home::with_config(&format!(
        "[services.radarr]\nurl = \"{}\"\napi_key = \"{RADARR_KEY}\"\ntimeout_seconds = 1\n{client}",
        radarr.url
    ))
}

/// `activity` and `activity_reason` of each item, by its ID.
fn activities(json: &Value) -> Vec<(String, Option<String>)> {
    let mut items = json["items"].as_array().unwrap().clone();
    items.sort_by_key(|item| item["id"].as_u64());
    items
        .iter()
        .map(|item| {
            assert!(
                !item["progress"].is_null() || !item["activity_reason"].is_null(),
                "no progress and no reason: {item}"
            );
            (
                item["activity"].as_str().unwrap().to_owned(),
                item["activity_reason"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

fn torrent(id: u32, status: u32, other: &Value) -> Value {
    let mut torrent = json!({
        "id": id, "hashString": format!("ab{id}"), "name": "x", "status": status, "error": 0, "peersConnected": 0,
        "metadataPercentComplete": 1, "startDate": TWO_DAYS_AGO, "activityDate": 0, "secondsDownloading": 0,
        "rateDownload": 0
    });
    for (name, value) in other.as_object().unwrap() {
        torrent[name] = value.clone();
    }
    torrent
}

/// The item, its torrent, and what to say about it.
type Case = (Value, Value, &'static str, Option<&'static str>);

fn torrent_cases() -> [Case; 11] {
    let none = json!({});
    [
        (
            json!({}),
            torrent(1, 4, &none),
            "stalled",
            Some("no data for 2d, and no peers"),
        ),
        (
            json!({"status": "queued", "size": 0, "sizeleft": 0}),
            torrent(2, 4, &json!({"metadataPercentComplete": 0})),
            "stalled",
            Some("no metadata yet after 2d, and no peers"),
        ),
        (
            json!({"status": "queued"}),
            torrent(3, 3, &none),
            "waiting",
            Some("it waits for a free slot in Transmission"),
        ),
        (
            json!({"status": "queued", "size": 0, "sizeleft": 0}),
            torrent(4, 3, &json!({"metadataPercentComplete": 0})),
            "waiting",
            Some("it waits for a free slot in Transmission, and has no metadata yet"),
        ),
        (
            json!({}),
            torrent(
                5,
                4,
                &json!({"activityDate": TWO_DAYS_AGO + 172_740, "rateDownload": 5}),
            ),
            "downloading",
            None,
        ),
        (
            json!({}),
            torrent(
                6,
                4,
                &json!({"activityDate": TWO_DAYS_AGO + 169_200, "peersConnected": 2}),
            ),
            "downloading",
            Some("no data for 1h, with 2 peers"),
        ),
        (
            json!({}),
            torrent(7, 0, &none),
            "paused",
            Some("it is stopped in Transmission"),
        ),
        (
            json!({"status": "warning", "trackedDownloadStatus": "warning"}),
            torrent(8, 0, &json!({"error": 3, "errorString": "No space left"})),
            "paused",
            Some("Transmission stopped it: No space left"),
        ),
        (
            json!({}),
            torrent(9, 2, &none),
            "waiting",
            Some("Transmission checks its files"),
        ),
        (
            json!({}),
            torrent(10, 6, &none),
            "importing",
            Some("it is downloaded, and the app has not noticed it yet"),
        ),
        (
            json!({}),
            torrent(11, 9, &none),
            "unknown",
            Some("Transmission gives a state that mediactl does not know"),
        ),
    ]
}

#[test]
fn the_activity_comes_from_transmission() {
    let cases = torrent_cases();
    let items: Vec<Value> = cases.iter().map(|case| case.0.clone()).collect();
    let torrents: Vec<Value> = cases.iter().map(|case| case.1.clone()).collect();
    let (radarr, client) = (radarr(&items), apps::transmission_with(json!(torrents)));
    let home = config(&radarr, Some(&client.url));
    let run = home.run(&["queue"]);
    let expected: Vec<(String, Option<String>)> = cases
        .iter()
        .map(|case| (case.2.to_owned(), case.3.map(str::to_owned)))
        .collect();
    assert_eq!(activities(&run.json), expected);
    assert_eq!(
        run.json["summary"],
        json!({"downloading": 2, "waiting": 3, "stalled": 2, "paused": 2, "importing": 1, "import_blocked": 0,
            "failed": 0, "unknown": 1})
    );
    assert_eq!(
        run.json["services"][1],
        json!({"service": "transmission", "type": "transmission", "problem": null})
    );

    // The summary counts the whole queue, and the limit hides no stalled item.
    let cut = home.run(&["queue", "--limit", "1", "-o", "text"]).out;
    assert_eq!(
        cut,
        "radarr  id=1  stalled  0%  eta=-  Film.1\n  ! no data for 2d, and no peers\n2 downloading, 3 waiting, 2 stalled, 2 paused, 1 importing, 1 unknown\n1 of 11. Add --limit for more\n"
    );
    assert_eq!(
        home.run(&["queue", "--limit", "1"]).json["summary"],
        run.json["summary"]
    );
}

#[test]
fn what_the_app_knows_by_itself_needs_no_transmission() {
    let blocked = json!([{"title": "Film", "messages": ["Manual Import required"]}]);
    let cases = [
        (
            json!({"status": "completed", "trackedDownloadState": "importBlocked", "statusMessages": blocked}),
            "import_blocked",
            Some("Manual Import required"),
        ),
        (
            json!({"status": "completed", "trackedDownloadState": "importPending", "trackedDownloadStatus": "warning"}),
            "import_blocked",
            Some("the app gives no reason"),
        ),
        (
            json!({"status": "completed", "trackedDownloadState": "importPending"}),
            "importing",
            Some("it is downloaded, and the app has not imported it yet"),
        ),
        (
            json!({"status": "completed", "trackedDownloadState": "importing"}),
            "importing",
            None,
        ),
        (
            json!({"status": "failed", "errorMessage": "No files"}),
            "failed",
            Some("No files"),
        ),
        (
            json!({"status": "delay", "trackedDownloadState": null, "downloadId": null}),
            "waiting",
            Some("the delay profile holds it back"),
        ),
        (
            json!({"status": "downloadClientUnavailable", "trackedDownloadState": null, "downloadId": null}),
            "waiting",
            Some("the app can't reach its download client"),
        ),
        (json!({"protocol": "usenet"}), "downloading", None),
        (
            json!({"protocol": "usenet", "status": "queued", "size": 0, "sizeleft": 0}),
            "waiting",
            Some("it waits in the download client"),
        ),
    ];
    let items: Vec<Value> = cases.iter().map(|case| case.0.clone()).collect();
    let client = apps::transmission_with(json!([]));
    let run = config(&radarr(&items), Some(&client.url)).run(&["queue"]);
    let expected: Vec<(String, Option<String>)> = cases
        .iter()
        .map(|case| (case.1.to_owned(), case.2.map(str::to_owned)))
        .collect();
    assert_eq!(activities(&run.json), expected);
    assert_eq!(
        client.connections(),
        0,
        "nothing here is a torrent on its way"
    );
    assert_eq!(run.json["services"].as_array().unwrap().len(), 1);
}

#[test]
fn an_item_that_nobody_can_check_is_never_called_stalled() {
    let items = [
        json!({}),
        json!({"status": "queued"}),
        json!({"status": "queued", "size": 0, "sizeleft": 0}),
        json!({"status": "warning", "errorMessage": "x"}),
    ];
    let other = apps::transmission_with(json!([torrent(99, 4, &json!({}))]));
    for (client, why) in [
        (None, "there is no Transmission in the config"),
        (
            Some(other.url.as_str()),
            "no Transmission in the config has this torrent",
        ),
        (Some("http://127.0.0.1:1"), "transmission could not be read"),
    ] {
        let run = config(&radarr(&items), client).run(&["queue"]);
        assert_eq!(run.code, 0);
        let found = activities(&run.json);
        let words: Vec<&str> = found.iter().map(|item| item.0.as_str()).collect();
        assert_eq!(words, ["downloading", "waiting", "unknown", "unknown"]);
        for (_, reason) in found {
            let reason = reason.unwrap();
            assert!(
                reason.ends_with(&format!("whether it is stalled is not known: {why}")),
                "{reason}"
            );
        }
    }
}

#[test]
fn a_transmission_that_fails_hides_nothing_and_gets_one_login() {
    let items = vec![json!({}); 5];
    for (reply, kind) in [
        (Reply::text(401, ""), "auth"),
        (Reply::html(), "bad_response"),
        (Reply::slow(), "timeout"),
    ] {
        let client = FakeApp::start(move |_| reply.clone());
        let radarr = radarr(&items);
        let home = config(&radarr, Some(&client.url));
        let run = home.run(&["queue"]);
        assert_eq!((run.code, &run.json["total"]), (0, &json!(5)));
        let entry = &run.json["services"][1];
        assert_eq!(
            (&entry["service"], &entry["problem"]["kind"]),
            (&json!("transmission"), &json!(kind))
        );
        if kind == "auth" {
            assert_eq!(client.seen().len(), 1, "five items, and one failed login");
        }
        let text = home.run(&["queue", "-o", "text"]).out;
        assert!(text.contains("\ntransmission  DOWN\n  ! "), "{text}");
    }
}
