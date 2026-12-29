//! What `api --read-only` lets through: calls that are known to change nothing. Everything else is refused, whatever its
//! method is, because a GET can start a scan, and a POST can be the only way to read.
//!
//! The lists come from the source of the apps, in the oldest and the newest version that mediactl is tested with. Plex
//! and Tdarr are closed, so theirs have only calls that were seen to change nothing. Left out on purpose:
//!
//! - what makes the app ask a tracker or an indexer: `release` of Radarr and Sonarr, a search in Jackett
//! - what is made of secrets: `config/host`, `notification`, `importlist`, a backup, the config of Jackett and its
//!   indexers, `:/prefs`, the global settings and the variables of Tdarr

use serde_json::Value;

use crate::core::app::App;
use crate::core::error::{Error, Result};
use crate::core::http::Method;

/// One call that changes nothing.
struct Read {
    /// `{id}` is a number, and `{name}` is one plain word.
    path: &'static str,
    query: Query,
    /// Looks at the body of a POST that reads. Without it the call is a GET that has no body.
    body: Option<fn(&Value) -> bool>,
}

enum Query {
    /// The app reads nothing from it that could change something.
    Any,
    /// Only these names. Plex starts work for others, such as `checkFiles`.
    Only(&'static [&'static str]),
    /// Exactly one `t`, with one of these values: it says what the search API of Jackett does.
    Torznab(&'static [&'static str]),
}

const fn get(path: &'static str) -> Read {
    Read {
        path,
        query: Query::Any,
        body: None,
    }
}

const fn plex(path: &'static str) -> Read {
    Read {
        path,
        query: Query::Only(&[
            "X-Plex-Container-Size",
            "X-Plex-Container-Start",
            "accountID",
            "librarySectionID",
            "metadataItemID",
            "sort",
            "title",
            "type",
            "unwatched",
            "viewedAt<",
            "viewedAt>",
            "year",
        ]),
        body: None,
    }
}

const fn post(path: &'static str, body: fn(&Value) -> bool) -> Read {
    Read {
        path,
        query: Query::Only(&[]),
        body: Some(body),
    }
}

/// Below `/api/v3/`, in both apps.
const ARR: &[Read] = &[
    get("autotagging"),
    get("blocklist"),
    get("calendar"),
    get("command"),
    get("command/{id}"),
    get("config/downloadclient"),
    get("config/indexer"),
    get("config/mediamanagement"),
    get("config/naming"),
    get("config/ui"),
    get("customfilter"),
    get("customformat"),
    get("customformat/{id}"),
    get("customformat/schema"),
    get("delayprofile"),
    get("diskspace"),
    get("downloadclient"),
    get("downloadclient/{id}"),
    get("health"),
    get("history"),
    get("history/since"),
    get("indexer"),
    get("indexer/{id}"),
    get("language"),
    get("log"),
    get("log/file"),
    get("parse"),
    get("qualitydefinition"),
    get("qualityprofile"),
    get("qualityprofile/{id}"),
    get("qualityprofile/schema"),
    get("queue"),
    get("queue/details"),
    get("queue/status"),
    get("releaseprofile"),
    get("remotepathmapping"),
    get("rename"),
    get("rootfolder"),
    get("system/status"),
    get("system/task"),
    get("tag"),
    get("tag/detail"),
    get("wanted/cutoff"),
    get("wanted/missing"),
];
const RADARR: &[Read] = &[
    get("alttitle"),
    get("collection"),
    get("credit"),
    get("exclusions"),
    get("extrafile"),
    get("history/movie"),
    get("movie"),
    get("movie/{id}"),
    get("movie/lookup"),
    get("moviefile"),
    get("moviefile/{id}"),
];
const SONARR: &[Read] = &[
    get("episode"),
    get("episode/{id}"),
    get("episodefile"),
    get("episodefile/{id}"),
    get("history/series"),
    get("importlistexclusion"),
    get("series"),
    get("series/{id}"),
    get("series/lookup"),
];

const JACKETT: &[Read] = &[
    get("api/v2.0/indexers"),
    get("api/v2.0/server/logs"),
    Read {
        path: "api/v2.0/indexers/{name}/results/torznab",
        query: Query::Torznab(&["caps", "indexers"]),
        body: None,
    },
    Read {
        path: "api/v2.0/indexers/{name}/results/torznab/api",
        query: Query::Torznab(&["caps", "indexers"]),
        body: None,
    },
];

const FLARESOLVERR: &[Read] = &[
    get(""),
    get("health"),
    post("v1", |body| {
        *body == serde_json::json!({ "cmd": "sessions.list" })
    }),
];

const PLEX: &[Read] = &[
    plex(""),
    plex("accounts"),
    plex("activities"),
    plex("butler"),
    plex("identity"),
    plex("library/metadata/{id}"),
    plex("library/metadata/{id}/children"),
    plex("library/onDeck"),
    plex("library/recentlyAdded"),
    plex("library/sections"),
    plex("library/sections/{id}/all"),
    plex("status/sessions"),
    plex("status/sessions/history/all"),
    plex("transcode/sessions"),
];

/// Below `/api/v2/`.
const TDARR: &[Read] = &[
    get("get-nodes"),
    get("get-server-log"),
    get("status"),
    post("client/jobs", |_| true),
    post("client/status-tables", |_| true),
    post("cruddb", only_reads_a_collection),
    post("get-time-now", |_| true),
    post("stats/get-pies", |_| true),
];

/// RPC methods. The server marks each of them with `has_side_effects = false`.
const TRANSMISSION: &[&str] = &[
    "free_space",
    "group_get",
    "session_get",
    "session_stats",
    "torrent_get",
];

/// `{"data": {"collection": "FileJSONDB", "mode": "getAll"}}`. The other modes write.
fn only_reads_a_collection(body: &Value) -> bool {
    const COLLECTIONS: &[&str] = &[
        "FileJSONDB",
        "FlowsJSONDB",
        "LibrarySettingsJSONDB",
        "StagedJSONDB",
        "StatisticsJSONDB",
    ];
    let only_known = |fields: &Value, known: &[&str]| {
        let mut names = fields.as_object().into_iter().flat_map(|it| it.keys());
        fields.is_object() && names.all(|name| known.contains(&name.as_str()))
    };
    let data = &body["data"];
    let is_one_of =
        |name: &str, known: &[&str]| data[name].as_str().is_some_and(|it| known.contains(&it));
    only_known(body, &["data"])
        && only_known(data, &["collection", "docID", "mode"])
        && is_one_of("collection", COLLECTIONS)
        && is_one_of("mode", &["getAll", "getById"])
        && (data["docID"].is_null() || data["docID"].is_string())
}

/// The lists of an app, and what may stand before each path.
fn reads(app: App) -> (&'static str, Vec<&'static Read>) {
    let (prefix, lists): (_, &[&'static [Read]]) = match app {
        App::Radarr => ("api/v3/", &[ARR, RADARR]),
        App::Sonarr => ("api/v3/", &[ARR, SONARR]),
        App::Tdarr => ("api/v2/", &[TDARR]),
        App::Jackett => ("", &[JACKETT]),
        App::Plex => ("", &[PLEX]),
        App::Flaresolverr => ("", &[FLARESOLVERR]),
        App::Transmission => ("", &[]),
    };
    (prefix, lists.iter().copied().flatten().collect())
}

/// Refuses a call that is not on the list. Returns the body, which it reads only for a call that may have one.
pub fn require(
    app: App,
    method: Option<&Method>,
    path: &str,
    read_body: Option<impl FnOnce() -> Result<Value>>,
) -> Result<Option<Value>> {
    let is = |wanted: Method| method.is_none_or(|method| *method == wanted);
    if app == App::Transmission {
        // The path is the RPC method, and no argument of these can change something.
        if method.is_none() && TRANSMISSION.contains(&path.replace('-', "_").as_str()) {
            return read_body.map(|read| read()).transpose();
        }
        return Err(refusal(app));
    }
    let known = find(app, path).ok_or_else(|| refusal(app))?;
    match (known.body, read_body) {
        (None, None) if is(Method::GET) => Ok(None),
        (Some(only_reads), Some(read)) if is(Method::POST) => {
            let body = read()?;
            only_reads(&body)
                .then_some(Some(body))
                .ok_or_else(|| refusal(app))
        }
        _ => Err(refusal(app)),
    }
}

fn refusal(app: App) -> Error {
    Error::usage(format!(
        "--read-only refused this call: it is not on the list of calls that change nothing in {}. Nothing was sent",
        app.title()
    ))
    .with_hint(format!("The list: {}", list(app)))
}

fn find(app: App, path: &str) -> Option<&'static Read> {
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let (prefix, reads) = reads(app);
    let relative = path.strip_prefix('/').unwrap_or(path);
    let relative = relative.strip_prefix(prefix).unwrap_or(relative);
    reads
        .into_iter()
        .find(|read| fits(read.path, relative) && read.query.allows(query))
}

/// The path must be written exactly like the pattern. An app can read `%2e`, `//`, a `;` or a capital letter in its own
/// way, so none of them fits.
fn fits(pattern: &str, path: &str) -> bool {
    let is_word = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    };
    let mut parts = path.split('/');
    let all_fit = pattern.split('/').all(|wanted| {
        parts.next().is_some_and(|part| match wanted {
            "{id}" => !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()),
            "{name}" => is_word(part),
            _ => part == wanted,
        })
    });
    all_fit && parts.next().is_none()
}

impl Query {
    fn allows(&self, query: &str) -> bool {
        // `#` ends the query for some, and is a part of it for others. A tab or the end of a line is removed on the way,
        // so what the app gets would not be what was checked here.
        if query.contains(|character: char| character == '#' || character.is_control()) {
            return false;
        }
        let mut pairs = url::form_urlencoded::parse(query.as_bytes());
        match self {
            Self::Any => true,
            Self::Only(names) => pairs.all(|(name, _)| names.contains(&name.as_ref())),
            Self::Torznab(values) => {
                // Jackett takes `T` and `request.t` for `t`, and the search is what it does without one.
                let (asked, others): (Vec<_>, Vec<_>) = pairs.partition(|(name, _)| name == "t");
                matches!(asked.as_slice(), [(_, value)] if values.contains(&value.as_ref()))
                    && others.iter().all(|(name, _)| name == "configured")
            }
        }
    }
}

/// The calls that are allowed, for a person or an agent that was refused.
fn list(app: App) -> String {
    if app == App::Transmission {
        return TRANSMISSION.join(", ");
    }
    let (_, reads) = reads(app);
    let calls = reads.iter().map(|read| {
        let path = if read.path.is_empty() { "/" } else { read.path };
        let query = match read.query {
            Query::Torznab(values) => format!("?t={}", values.join("|")),
            Query::Any | Query::Only(_) => String::new(),
        };
        let body = if read.body.is_some() {
            " with --data that only reads"
        } else {
            ""
        };
        format!("{path}{query}{body}")
    });
    calls.collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    fn allows(app: App, method: Option<&Method>, path: &str, body: Option<&Value>) -> bool {
        let read = body.map(|body| || Ok(body.clone()));
        require(app, method, path, read).is_ok()
    }

    fn allows_get(app: App, path: &str) -> bool {
        allows(app, None, path, None)
    }

    #[test]
    fn known_reads_are_allowed() {
        for (app, path) in [
            (App::Radarr, "movie"),
            (App::Radarr, "/movie/7"),
            (App::Radarr, "/api/v3/movie?tmdbId=603"),
            (App::Radarr, "queue?page=1&pageSize=10"),
            (App::Sonarr, "episode?seriesId=1"),
            (App::Sonarr, "log?level=warn"),
            (App::Jackett, "/api/v2.0/indexers?configured=true"),
            (App::Jackett, "api/v2.0/server/logs"),
            (
                App::Jackett,
                "api/v2.0/indexers/all/results/torznab/api?t=indexers&configured=true",
            ),
            (
                App::Jackett,
                "api/v2.0/indexers/one-to/results/torznab?t=caps",
            ),
            (App::Plex, "/"),
            (
                App::Plex,
                "/library/sections/1/all?type=1&X-Plex-Container-Size=5",
            ),
            (
                App::Plex,
                "status/sessions/history/all?sort=viewedAt:desc&viewedAt%3E=5",
            ),
            (App::Tdarr, "get-nodes"),
            (App::Tdarr, "/api/v2/status"),
            (App::Flaresolverr, "/"),
            (App::Flaresolverr, "health"),
            (App::Transmission, "session_stats"),
            (App::Transmission, "torrent-get"),
        ] {
            assert!(allows_get(app, path), "{app:?} {path}");
        }
        assert!(allows(App::Radarr, Some(&Method::GET), "movie", None));
    }

    #[test]
    fn a_get_that_is_not_on_the_list_is_refused() {
        for (app, path) in [
            // It asks every indexer.
            (App::Radarr, "release?movieId=1"),
            (App::Radarr, "indexer/test"),
            (App::Radarr, "indexer/testall"),
            (App::Radarr, "config/host"),
            (App::Radarr, "notification"),
            (App::Radarr, "system/backup"),
            (App::Radarr, "/backup/manual/radarr_backup.zip"),
            (App::Radarr, "api/v1/movie"),
            (App::Radarr, "series"),
            (App::Sonarr, "movie"),
            (App::Sonarr, "feed/v3/calendar/sonarr.ics"),
            (App::Radarr, "ping"),
            (App::Radarr, ""),
            (App::Plex, "library/sections/1/refresh"),
            (App::Plex, "library/sections/all/refresh"),
            (App::Plex, "library/sections/1/emptyTrash"),
            (App::Plex, "library/metadata/1/refresh"),
            (App::Plex, "/:/prefs"),
            (App::Plex, "/:/scrobble?key=1"),
            (App::Plex, "/:/timeline?state=stopped"),
            (App::Plex, "butler/BackupDatabase"),
            (App::Plex, "diagnostics/logs"),
            (App::Plex, "video/:/transcode/universal/stop?session=x"),
            (App::Jackett, "api/v2.0/server/config"),
            (App::Jackett, "api/v2.0/indexers/one/config"),
            (App::Jackett, "api/v2.0/indexers/one/test"),
            (App::Jackett, "api/v2.0/indexers/one"),
            (App::Jackett, "UI/Logout"),
            (App::Jackett, "dl/one/?path=x"),
            (App::Tdarr, "cruddb"),
            (App::Tdarr, "backup"),
            (App::Tdarr, "client/jobs"),
            (App::Flaresolverr, "v1"),
            (App::Transmission, "session_set"),
            (App::Transmission, "session-set"),
            (App::Transmission, "session-close"),
            (App::Transmission, "torrent-start"),
            (App::Transmission, "torrent-remove"),
            (App::Transmission, "port_test"),
            (App::Transmission, "session_get/../session_set"),
            (App::Transmission, "session_get?x"),
            (App::Transmission, "/session_get"),
            (App::Transmission, "SESSION_GET"),
            (App::Transmission, ""),
        ] {
            assert!(!allows_get(app, path), "{app:?} {path}");
        }
    }

    #[test]
    fn a_path_that_an_app_could_read_in_another_way_is_refused() {
        for path in [
            "//movie",
            "movie/",
            "movie//7",
            "/api/v3//movie",
            "/api/v3/api/v3/movie",
            "api/v3/../v3/movie",
            "movie/../command",
            "./movie",
            "movie/.",
            "%6dovie",
            "movie%2f7",
            "movie%2F..%2Fcommand",
            "movie/%2e%2e/command",
            "movie%252e",
            "movie\\7",
            "movie;x=1",
            "movie/7;x",
            "MOVIE",
            "Movie/7",
            "API/v3/movie",
            "movie ",
            " movie",
            "movie\t",
            "movie\n",
            "movie#x",
            "movie?a=1#x",
            "movie/7a",
            "movie/-7",
            "movie/\u{667}",
            "http://192.0.2.1/api/v3/movie",
        ] {
            assert!(!allows_get(App::Radarr, path), "{path:?}");
        }
        for name in ["", "..", "a.b", "a%2fb", "tag:x", "a/b"] {
            let path = format!("api/v2.0/indexers/{name}/results/torznab?t=caps");
            assert!(!allows_get(App::Jackett, &path), "{path}");
        }
    }

    #[test]
    fn a_query_that_changes_the_meaning_is_refused() {
        let torznab = "api/v2.0/indexers/all/results/torznab/api";
        for query in [
            "",
            "?",
            "?q=x",
            "?t=search",
            "?t=caps&t=search",
            "?t=search&t=caps",
            "?t=caps&T=search",
            "?T=caps",
            "?t=caps&%74=search",
            "?t=CAPS",
            "?t=caps&+t=search",
            "?t=",
            "?t=caps#&t=search",
            "?%\t74=search&q=x&t=caps",
            "?t=caps&request.t=search&request.q=x",
            "?t=caps&q=x",
        ] {
            let path = format!("{torznab}{query}");
            assert!(!allows_get(App::Jackett, &path), "{path}");
        }
        for path in [
            "library/metadata/1?checkFiles=1",
            "library/metadata/1?asyncRefreshAnalysis=1",
            "library/metadata/1?type=1&%63heckFiles=1",
            "library/sections?X-Plex-Token=x",
            "library/sections?Sort=x",
            "library/sections?type=1\n",
        ] {
            assert!(!allows_get(App::Plex, path), "{path}");
        }
        assert!(!allows(
            App::Tdarr,
            None,
            "client/jobs?mode=x",
            Some(&json!({}))
        ));
    }

    #[test]
    fn only_a_get_without_a_body_reads_unless_the_list_says_so() {
        for method in [
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::HEAD,
        ] {
            assert!(!allows(App::Radarr, Some(&method), "movie", None));
            let body = json!({});
            assert!(!allows(App::Radarr, Some(&method), "movie", Some(&body)));
        }
        assert!(!allows(App::Radarr, None, "movie", Some(&json!({}))));
        assert!(!allows(
            App::Radarr,
            Some(&Method::GET),
            "movie",
            Some(&json!({}))
        ));
        assert!(!allows(
            App::Tdarr,
            Some(&Method::PUT),
            "client/jobs",
            Some(&json!({}))
        ));
        assert!(!allows(
            App::Transmission,
            Some(&Method::GET),
            "session_get",
            None
        ));
    }

    #[test]
    fn a_body_is_read_only_for_a_call_that_may_have_one() {
        let fail = || -> Result<Value> { panic!("the body was read") };
        for (app, path) in [
            (App::Radarr, "movie"),
            (App::Radarr, "command"),
            (App::Tdarr, "update-node"),
            (App::Transmission, "session_set"),
        ] {
            assert!(require(app, None, path, Some(fail)).is_err());
        }
    }

    #[test]
    fn tdarr_only_reads_known_collections() {
        let call = |body: &Value| allows(App::Tdarr, None, "cruddb", Some(body));
        assert!(call(
            &json!({"data": {"collection": "FileJSONDB", "mode": "getAll"}})
        ));
        assert!(call(
            &json!({"data": {"collection": "StagedJSONDB", "mode": "getById", "docID": "/m/a.mkv"}})
        ));
        for body in [
            json!(null),
            json!([]),
            json!({}),
            json!({"data": null}),
            json!({"data": []}),
            json!({"data": {"collection": "FileJSONDB"}}),
            json!({"data": {"mode": "getAll"}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "removeAll"}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "removeOne", "docID": "x"}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "update", "docID": "x"}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "insert"}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "GETALL"}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "getAll "}}),
            json!({"data": {"collection": "FileJSONDB", "mode": ["getAll", "removeAll"]}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "getAll", "obj": {}}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "getAll", "docID": {"$ne": 1}}}),
            json!({"data": {"collection": "FileJSONDB", "mode": "getAll"}, "mode": "removeAll"}),
            json!({"data": {"collection": "SettingsGlobalJSONDB", "mode": "getAll"}}),
            json!({"data": {"collection": "VariablesJSONDB", "mode": "getAll"}}),
            json!({"data": {"collection": "NoSuchJSONDB", "mode": "getAll"}}),
        ] {
            assert!(!call(&body), "{body}");
        }
    }

    #[test]
    fn flaresolverr_only_lists_its_sessions() {
        let call = |body: &Value| allows(App::Flaresolverr, None, "v1", Some(body));
        assert!(call(&json!({"cmd": "sessions.list"})));
        for body in [
            json!({"cmd": "request.get", "url": "http://192.0.2.1"}),
            json!({"cmd": "sessions.create"}),
            json!({"cmd": "sessions.destroy", "session": "x"}),
            json!({"cmd": "sessions.list", "url": "http://192.0.2.1"}),
        ] {
            assert!(!call(&body), "{body}");
        }
    }

    #[test]
    fn a_refusal_names_the_app_and_the_calls_that_are_allowed() {
        for app in App::ALL {
            let error = require(
                app,
                Some(&Method::DELETE),
                "x",
                None::<fn() -> Result<Value>>,
            )
            .unwrap_err();
            assert!(error.message.contains(app.title()), "{}", error.message);
            assert!(error.hint.unwrap().len() > 30);
        }
    }

    proptest! {
        /// Whatever is allowed has a path that means the same to every app: nothing in it is encoded or empty.
        #[test]
        fn an_allowed_path_is_plain(path in r"/?(api/v3/)?(movie|queue|command|\.\.|%2e|[a-z/%;.#A-Z]{0,6})(/[0-9a-z./%]{0,5})?(\?[a-z=&#]{0,6})?") {
            if allows_get(App::Radarr, &path) {
                let bare = path.split('?').next().unwrap();
                prop_assert!(bare.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'/'));
                prop_assert!(!bare.contains("//") && !bare.ends_with('/'));
            }
        }
    }
}
