//! A fake Plex that gives the recorded answers of a real one, and a fake plex.tv.

use std::io::{Cursor, Write as _};

use jiff::Timestamp;
use serde_json::Value;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::apps::PLEX_TOKEN;
use super::server::{FakeApp, Reply, Seen};

/// An old and a new version of each app.
pub const VERSIONS: [&str; 2] = ["oldest", "latest"];

pub fn fixture_text(app: &str, version: &str, name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/{app}/{version}/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&path).unwrap_or_else(|_| panic!("no fixture {path}"))
}

pub fn fixture(app: &str, version: &str, name: &str) -> Value {
    serde_json::from_str(&fixture_text(app, version, name)).unwrap()
}

/// A recorded time as a `Date` header has it.
pub fn http_date(time: &Value) -> String {
    let time: Timestamp = time.as_str().unwrap().parse().unwrap();
    time.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// The services of a config with one Plex.
pub fn config(url: &str) -> String {
    format!("[services.plex]\nurl = \"{url}\"\ntoken = \"{PLEX_TOKEN}\"\ntimeout_seconds = 1\n")
}

/// Gives the recorded answers.
pub fn recorded(version: &'static str) -> FakeApp {
    FakeApp::start(move |request| recorded_reply(version, request))
}

pub fn recorded_reply(version: &str, request: &Seen) -> Reply {
    let json = |name| Reply::json(&fixture("plex", version, name));
    if request.path() == "/identity" {
        return json("identity.json");
    }
    if request.header("x-plex-token") != Some(PLEX_TOKEN) {
        return unauthorized();
    }
    match (request.method.as_str(), request.path()) {
        ("GET", "/status/sessions") => json("sessions-transcode.json"),
        ("GET", "/status/sessions/history/all") => json("history.json"),
        ("GET", "/accounts") => json("accounts.json"),
        ("GET", "/library/sections") => json("sections.json"),
        ("GET", "/library/sections/1/refresh") => {
            Reply::text(200, &fixture_text("plex", version, "scan.txt"))
                .header("Content-Type", "text/html")
        }
        ("GET", "/library/metadata/1") => json("metadata.json"),
        ("GET", "/diagnostics/logs") => {
            // The recorded request had no mark.
            let lines = fixture_text("plex", version, "log-lines.txt")
                .replace("GET /diagnostics/logs (", &format!("GET {OWN_REQUEST} ("));
            let lines = with_mark(&lines, request);
            let entries = fixture("plex", version, "log-bundle-entries.json");
            let files: Vec<(&str, &str)> = entries
                .as_array()
                .unwrap()
                .iter()
                .map(|entry| entry["name"].as_str().unwrap())
                .map(|name| match name {
                    "Plex Media Server.log" => (name, lines.as_str()),
                    other => (
                        other,
                        "Dec 28, 2026 02:55:00.000 [1] ERROR - not the server\n",
                    ),
                })
                .collect();
            let now = &fixture("plex", version, "facts.json")["log_time"]["utc_now"];
            bundle(&files, &http_date(now))
        }
        _ => Reply::text(404, &fixture_text("plex", version, "unknown-path.txt"))
            .header("Content-Type", "text/html"),
    }
}

pub fn unauthorized() -> Reply {
    Reply::text(
        401,
        "<html><head><title>Unauthorized</title></head><body><h1>401 Unauthorized</h1></body></html>",
    )
    .header("Content-Type", "text/html")
}

/// In a log, it stands for the request that the fake gets.
pub const OWN_REQUEST: &str = "/diagnostics/logs?mediactl=THIS-ONE";

/// Plex logs the request for its logs before it packs them.
pub fn with_mark(log: &str, request: &Seen) -> String {
    log.replace(OWN_REQUEST, &request.target)
}

/// The answer of `/diagnostics/logs`.
pub fn bundle(files: &[(&str, &str)], date: &str) -> Reply {
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in files {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .unwrap();
        writer.write_all(text.as_bytes()).unwrap();
    }
    Reply::Answer {
        status: 200,
        headers: vec![
            ("Content-Type".into(), "application/zip".into()),
            ("Date".into(), date.into()),
        ],
        body: writer.finish().unwrap().into_inner(),
    }
}

/// A Plex whose newest log file has these lines.
pub fn with_log(log: &str, date: &'static str) -> FakeApp {
    let log = log.to_owned();
    FakeApp::start(move |request| match request.path() {
        "/diagnostics/logs" => bundle(
            &[("Plex Media Server.log", &with_mark(&log, request))],
            date,
        ),
        _ => recorded_reply("latest", request),
    })
}
