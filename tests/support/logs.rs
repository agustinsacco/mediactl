//! Fake Radarr, Sonarr, Jackett and Tdarr that give their recorded logs.

use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

use super::apps::{ADMIN_PASSWORD, JACKETT_KEY, RADARR_KEY, TDARR_KEY};
use super::home::service_config;
use super::plex::{fixture, fixture_text};
use super::server::{FakeApp, Reply, Seen};

/// The files of the fake: name, time of the last write, text.
pub type Files = Vec<(&'static str, &'static str, String)>;

pub fn arr_config(name: &str, url: &str) -> String {
    service_config(name, url, &format!("api_key = \"{RADARR_KEY}\""))
}

pub fn arr_with_files(files: Files) -> FakeApp {
    FakeApp::start(move |request| {
        if request.header("x-api-key") != Some(RADARR_KEY) {
            return Reply::json(&json!({"error": "Unauthorized"})).status(401);
        }
        if request.path() == "/api/v3/log/file" {
            let list: Vec<Value> = files
                .iter()
                .enumerate()
                .map(|(id, (name, written, _))| {
                    json!({
                        "filename": name, "lastWriteTime": written, "id": id + 1,
                        "contentsUrl": format!("/api/v1//{name}"), "downloadUrl": format!("/logfile/{name}")
                    })
                })
                .collect();
            return Reply::json(&list.into());
        }
        let wanted = request
            .path()
            .strip_prefix("/api/v3/log/file/")
            .map(|name| name.replace("%2E", "."));
        files
            .iter()
            .find(|(name, _, _)| Some(*name) == wanted.as_deref())
            .map_or_else(
                || Reply::json(&json!({"message": "NotFound"})).status(404),
                |(_, _, text)| Reply::text(200, text),
            )
    })
}

/// The recorded log file of a real app. The recording has the last lines only, which are a part of one stack trace. The
/// first line of that entry comes from the recorded table and the recorded local time.
pub fn recorded_arr(app: &'static str, version: &str) -> FakeApp {
    let name = match app {
        "radarr" => "radarr.txt",
        _ => "sonarr.txt",
    };
    let files = fixture(app, version, "log-file-list.json");
    let written = files[0]["lastWriteTime"].as_str().unwrap().to_owned();
    let facts = fixture(app, version, "facts.json");
    let time = facts["log_times"]["newest_line_in_file"].as_str().unwrap();
    let table = fixture(app, version, "log.json");
    let entry = |index: usize, level: &str| {
        let record = &table["records"][index];
        let [logger, message] = ["logger", "message"].map(|name| record[name].as_str().unwrap());
        format!("{time}|{level}|{logger}|{message}\n")
    };
    let trace = fixture_text(app, version, "log-file-tail.txt");
    let log = format!("{}{}\n{trace}", entry(3, "Info"), entry(0, "Fatal"));
    arr_with_files(vec![(name, written.leak(), log)])
}

/// The table that `errors` reads. It pages, sorts and filters as the app does.
pub fn arr_with_table(records: Vec<Value>) -> FakeApp {
    FakeApp::start(move |request| {
        assert_eq!(request.path(), "/api/v3/log");
        assert_eq!(request.query("sortKey").as_deref(), Some("time"));
        table_page(&records, request)
    })
}

pub fn table_page(records: &[Value], request: &Seen) -> Reply {
    let number = |name: &str| -> usize { request.query(name).unwrap().parse().unwrap() };
    let (page, size) = (number("page"), number("pageSize"));
    let warnings_only = request.query("level").as_deref() == Some("warn");
    let mut found: Vec<&Value> = records
        .iter()
        .filter(|record| {
            let level = record["level"].as_str().unwrap();
            !warnings_only || ["warn", "error", "fatal"].contains(&level)
        })
        .collect();
    found.sort_by_key(|record| record["time"].as_str().unwrap().to_owned());
    if request.query("sortDirection").as_deref() == Some("descending") {
        found.reverse();
    }
    let part: Vec<&Value> = found
        .iter()
        .skip((page - 1) * size)
        .take(size)
        .copied()
        .collect();
    Reply::json(
        &json!({"page": page, "pageSize": size, "totalRecords": found.len(), "records": part}),
    )
}

pub fn jackett_config(url: &str) -> String {
    format!(
        "[services.jackett]\nurl = \"{url}\"\napi_key = \"{JACKETT_KEY}\"\nadmin_password = \"{ADMIN_PASSWORD}\"\n"
    )
}

/// The recorded log, behind the login.
pub fn jackett(version: &'static str) -> FakeApp {
    FakeApp::start(move |request| {
        let cookie = request.header("cookie").unwrap_or_default();
        match (request.method.as_str(), request.path()) {
            ("GET", "/api/v2.0/server/logs") if cookie.contains("Jackett=cookie-0123456789") => {
                Reply::json(&fixture("jackett", version, "logs.json"))
            }
            ("GET", "/UI/Login") => Reply::text(200, "<html>login</html>"),
            ("POST", "/UI/Dashboard") if request.body == b"password=jackett+admin+%26+password" => {
                Reply::redirect("/UI/Dashboard")
                    .header("Set-Cookie", "Jackett=cookie-0123456789; path=/; httponly")
            }
            _ => Reply::redirect("/UI/Login"),
        }
    })
}

pub fn tdarr_config(url: &str) -> String {
    format!("[services.tdarr]\nurl = \"{url}\"\napi_key = \"{TDARR_KEY}\"\n")
}

/// What `get-time-now` answers at this moment in India, as the lab does: the local time in milliseconds, as if it were
/// UTC.
pub fn time_in_india(now: Timestamp) -> Reply {
    let local = now + SignedDuration::from_mins(330);
    Reply::json(&local.as_millisecond().into())
}

/// A Tdarr whose clock stands still. `time_now` is its answer to `get-time-now`.
pub fn tdarr(log: String, now: Timestamp, time_now: Reply) -> FakeApp {
    let date = now.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string();
    FakeApp::start(move |request| {
        if request.header("x-api-key") != Some(TDARR_KEY) {
            return Reply::json(&json!({"status": 401, "message": "No auth token provided"}))
                .status(401);
        }
        match (request.method.as_str(), request.path()) {
            ("GET", "/api/v2/get-server-log") => Reply::text(200, &log).header("Date", &date),
            ("POST", "/api/v2/get-time-now") => time_now.clone().header("Date", &date),
            _ => Reply::text(404, ""),
        }
    })
}
