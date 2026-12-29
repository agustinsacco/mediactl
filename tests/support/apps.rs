//! A working fake of each app, with the answers that the real ones give.

use std::sync::Mutex;

use serde_json::{Value, json};

use super::home::service_config;
use super::server::{FakeApp, Reply, Seen};

pub const RADARR_KEY: &str = "radarr-key-0123456789abcdef";
pub const JACKETT_KEY: &str = "jackett-key-0123456789abcdef";
pub const ADMIN_PASSWORD: &str = "jackett admin & password";
pub const PLEX_TOKEN: &str = "plex-token-0123456789";
pub const TDARR_KEY: &str = "tdarr-key-0123456789";
pub const TRANSMISSION_PASSWORD: &str = "transmission-pass/word";

/// No output may ever hold one of these.
pub const SECRETS: &[&str] = &[
    RADARR_KEY,
    JACKETT_KEY,
    ADMIN_PASSWORD,
    PLEX_TOKEN,
    TDARR_KEY,
    TRANSMISSION_PASSWORD,
    "cookie-0123456789",
];

pub fn transmission_config(url: &str, password: &str) -> String {
    let login = format!("username = \"admin\"\npassword = \"{password}\"");
    service_config("transmission", &format!("{url}/transmission/rpc"), &login)
}

pub fn arr(app: &'static str) -> FakeApp {
    FakeApp::start(move |request| arr_reply(app, request))
}

pub fn arr_reply(app: &str, request: &Seen) -> Reply {
    let title = format!("{}{}", app[..1].to_uppercase(), &app[1..]);
    if request.path() == "/login" {
        return Reply::text(200, &format!("<html><title>Login - {title}</title></html>"))
            .header("Content-Type", "text/html");
    }
    if request.header("x-api-key") != Some(RADARR_KEY) {
        return Reply::json(&json!({"error": "Unauthorized"})).status(401);
    }
    match (
        request.method.as_str(),
        request.path().trim_start_matches("/api/v3/"),
    ) {
        ("GET", "system/status") => {
            Reply::json(&json!({"version": "5.14.0.9383", "appName": title}))
        }
        ("GET", "health") => {
            Reply::json(&json!([{"type": "warning", "message": "Indexer is slow"}]))
        }
        ("GET", "queue/status") => {
            Reply::json(&json!({"totalCount": 5, "errors": false, "warnings": false}))
        }
        // Five items of the app, and three downloads: one of them has three episodes.
        ("GET", "queue") => Reply::json(&json!({"totalRecords": 5, "records": [
            {"id": 1, "seriesId": 1, "episodeId": 1, "downloadId": "PACK"},
            {"id": 2, "seriesId": 1, "episodeId": 2, "downloadId": "PACK"},
            {"id": 3, "seriesId": 1, "episodeId": 3, "downloadId": "PACK"},
            {"id": 4, "downloadId": "ONE"},
            {"id": 5, "downloadId": "TWO"}
        ]})),
        ("GET", "rootfolder") => Reply::json(
            &json!([{"path": "/movies", "accessible": true, "freeSpace": 2_500_000_000_000_u64}]),
        ),
        ("GET", "config/host") => Reply::json(
            &json!({"port": 7878, "apiKey": RADARR_KEY, "note": format!("use {RADARR_KEY}")}),
        ),
        ("POST", "command") => {
            Reply::json(&json!({"id": 1, "name": request.json()["name"]})).status(201)
        }
        _ => Reply::json(&json!({"message": "NotFound"})).status(404),
    }
}

/// An old Transmission without a login that has these torrents.
pub fn transmission_with(torrents: Value) -> FakeApp {
    FakeApp::start(move |request| {
        let session = "session-0000000000000001";
        if request.header("x-transmission-session-id") != Some(session) {
            return Reply::text(409, "").header("X-Transmission-Session-Id", session);
        }
        assert_eq!(request.json()["method"], "torrent-get");
        Reply::json(&json!({"result": "success", "arguments": {"torrents": torrents}}))
    })
}

/// `is_json_rpc`: version 4.1 or later. The session ID changes after `calls_per_session` calls.
pub fn transmission(is_json_rpc: bool, calls_per_session: usize) -> FakeApp {
    // Which session is valid, and how many calls it has left.
    let state = Mutex::new((1, calls_per_session));
    let login = "Basic YWRtaW46dHJhbnNtaXNzaW9uLXBhc3Mvd29yZA==";
    FakeApp::start(move |request| {
        if request.header("authorization") != Some(login) {
            return Reply::text(401, "<h1>401: Unauthorized</h1>")
                .header("WWW-Authenticate", "Basic realm=\"Transmission\"");
        }
        let mut state = state.lock().unwrap();
        if state.1 == 0 {
            *state = (state.0 + 1, calls_per_session);
        }
        let session = format!("session-000000000000000{}", state.0);
        if request.header("x-transmission-session-id") != Some(&session) {
            let refused = Reply::text(409, "<h1>409: Conflict</h1>")
                .header("X-Transmission-Session-Id", &session);
            return if is_json_rpc {
                refused.header("X-Transmission-Rpc-Version", "6.0.1")
            } else {
                refused
            };
        }
        state.1 -= 1;
        transmission_answer(is_json_rpc, &request.json())
    })
}

fn transmission_answer(is_json_rpc: bool, call: &Value) -> Reply {
    let method = call["method"].as_str().unwrap();
    let known = match (is_json_rpc, method) {
        (true, "session_get") => Some(json!({"version": "4.1.0 (abc)"})),
        (false, "session-get") => Some(json!({"version": "3.00 (bb6b5a062e)"})),
        (true, "session_stats") => Some(json!({
            "active_torrent_count": 2, "torrent_count": 9, "download_speed": 1_500_000, "upload_speed": 0
        })),
        (false, "session-stats") => Some(json!({
            "activeTorrentCount": 2, "torrentCount": 9, "downloadSpeed": 1_500_000, "uploadSpeed": 0
        })),
        (true, "torrent_start") | (false, "torrent-start") => Some(json!({})),
        _ => None,
    };
    Reply::json(&match (is_json_rpc, known) {
        (true, Some(result)) => json!({"jsonrpc": "2.0", "id": call["id"], "result": result}),
        (true, None) => {
            json!({"jsonrpc": "2.0", "id": call["id"], "error": {"code": -32601, "message": "Method not found"}})
        }
        (false, Some(result)) => json!({"result": "success", "arguments": result}),
        (false, None) => json!({"result": "method name not recognized"}),
    })
}

pub fn jackett() -> FakeApp {
    jackett_with(true)
}

/// Without an admin password it gives a session to everybody who passes the cookie check.
pub fn open_jackett() -> FakeApp {
    jackett_with(false)
}

fn jackett_with(has_password: bool) -> FakeApp {
    let xml = |body: &str| Reply::text(200, body).header("Content-Type", "application/xml");
    FakeApp::start(move |request| {
        let logged_in = request
            .header("cookie")
            .is_some_and(|text| text.contains("Jackett=cookie-0123456789"));
        match (request.method.as_str(), request.path()) {
            (_, path) if path.ends_with("/results/torznab/api") => {
                if request.query("apikey").as_deref() != Some(JACKETT_KEY) {
                    return xml(
                        "<?xml version=\"1.0\"?><error code=\"100\" description=\"Invalid API Key\" />",
                    );
                }
                match request.query("t").as_deref() {
                    Some("indexers") => {
                        xml("<indexers><indexer id=\"one\"/><indexer id=\"two\"/></indexers>")
                    }
                    _ => xml("<error code=\"202\" description=\"No such function\" />"),
                }
            }
            // The cookie check comes first, for every visitor.
            ("GET", "/UI/Login") if request.query("cookiesChecked").is_none() => {
                Reply::redirect("/UI/TestCookie").header("Set-Cookie", "TestCookie=1; path=/")
            }
            ("GET", "/UI/Login") if !has_password => Reply::redirect("/UI/Dashboard")
                .header("Set-Cookie", "Jackett=cookie-0123456789; path=/; httponly"),
            ("GET", "/UI/Login") => Reply::text(200, "<html>login</html>"),
            ("POST", "/UI/Dashboard") if request.body == b"password=jackett+admin+%26+password" => {
                Reply::redirect("/UI/Dashboard")
                    .header("Set-Cookie", "Jackett=cookie-0123456789; path=/; httponly")
            }
            ("GET", "/api/v2.0/server/config") if logged_in => {
                Reply::json(&json!({"app_version": "0.22.1000", "api_key": JACKETT_KEY}))
            }
            // Also the answer to a wrong password.
            _ => Reply::redirect("/UI/Login"),
        }
    })
}

pub fn flaresolverr() -> FakeApp {
    FakeApp::routes(vec![(
        "GET /",
        Reply::json(
            &json!({"msg": "FlareSolverr is ready!", "version": "3.3.21", "userAgent": "x"}),
        ),
    )])
}

pub fn plex() -> FakeApp {
    FakeApp::start(|request| {
        let identity =
            json!({"MediaContainer": {"machineIdentifier": "abc", "version": "1.41.0.8992"}});
        if request.path() == "/identity" {
            return Reply::json(&identity);
        }
        if request.header("x-plex-token") != Some(PLEX_TOKEN) {
            return Reply::text(401, "<html><title>Unauthorized</title></html>");
        }
        match request.path() {
            "/status/sessions" => Reply::json(&json!({"MediaContainer": {"size": 3, "Metadata": [
                {"title": "Direct"},
                {"title": "Audio only", "TranscodeSession": {"videoDecision": "copy"}},
                {"title": "Video", "TranscodeSession": {"videoDecision": "transcode"}}
            ]}})),
            _ => Reply::text(404, ""),
        }
    })
}

pub fn tdarr(needs_key: bool) -> FakeApp {
    FakeApp::start(move |request| {
        if request.path() == "/api/v2/status" {
            return Reply::json(
                &json!({"status": "good", "isProduction": true, "version": "2.35.02"}),
            );
        }
        if needs_key && request.header("x-api-key") != Some(TDARR_KEY) {
            return Reply::text(401, "Unauthorized");
        }
        match request.path() {
            "/api/v2/get-nodes" => Reply::json(&json!({
                "a1": {"nodeName": "gpu", "nodePaused": false, "workers": {"w1": {"file": "/media/a.mkv"}, "w2": {"file": "/media/b.mkv"}, "w3": {}}},
                "b2": {"nodeName": "cpu", "nodePaused": true, "workers": {}}
            })),
            _ => Reply::text(404, ""),
        }
    })
}
