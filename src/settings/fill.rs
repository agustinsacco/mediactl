//! The one rule that puts a secret of the config into an app: the item's address is the address of a configured
//! service, and the field is that service's own secret. A field name alone never selects a secret.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};
use url::Url;

use crate::adapters::adapter;
use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::runtime::Runtime;
use crate::core::secret::Secret;

/// The only path of Jackett that an indexer gives the API key to.
static JACKETT_FEED: LazyLock<Regex> = LazyLock::new(|| {
    // Invariant: the pattern is a constant, and a test uses it.
    Regex::new(r"^/api/v2\.0/indexers/[A-Za-z0-9_-]+/results/torznab(/api)?$")
        .expect("a constant pattern compiles")
});

pub struct Filled {
    /// `<service>.<field>`
    pub from: String,
    pub secret: Secret,
}

/// Finds the secret for `field` of an item with these final settings. `None` when the rule gives none.
pub fn fill(
    runtime: &Runtime,
    area: &str,
    implementation: &str,
    settings: &Map<String, Value>,
    field: &str,
) -> Result<Option<Filled>> {
    let Some((app, secret_field)) = own_secret(area, implementation, field) else {
        return Ok(None);
    };
    let Some(address) = item_address(app, settings) else {
        return Ok(None);
    };
    let service = runtime
        .config()?
        .services()
        .find(|service| service.app == app && is_address_of(service, &address));
    let Some(service) = service else {
        return Ok(None);
    };
    let secret = runtime.secret(service, secret_field)?;
    Ok(secret.map(|secret| Filled {
        from: format!("{}.{secret_field}", service.name),
        secret,
    }))
}

/// Which secret of which app this field holds, for the connections that Radarr and Sonarr have to an app of mediactl.
fn own_secret(area: &str, implementation: &str, field: &str) -> Option<(App, Field)> {
    match (area, implementation, field) {
        ("indexer", "Torznab", "apiKey") => Some((App::Jackett, Field::ApiKey)),
        ("downloadclient", "Transmission", "username") => {
            Some((App::Transmission, Field::Username))
        }
        ("downloadclient", "Transmission", "password") => {
            Some((App::Transmission, Field::Password))
        }
        ("notification", "PlexServer", "authToken") => Some((App::Plex, Field::Token)),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Address {
    scheme: String,
    host: String,
    port: u16,
    /// Without a slash at the end.
    path: String,
}

impl Address {
    /// Refuses everything that two URL parsers could read in two ways: the app has another parser than mediactl.
    fn parse(text: &str) -> Option<Self> {
        let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || b"-._~:/[]".contains(&byte);
        if !text.bytes().all(is_plain) {
            return None;
        }
        let (_, rest) = text.split_once("://")?;
        let path = rest.split_once('/').map_or("", |(_, path)| path);
        let path = path.trim_end_matches('/');
        if !path.is_empty() && path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return None;
        }
        let url = Url::parse(text).ok()?;
        let host = url.host_str()?;
        // A number or a short form such as 127.1 is an address too, but not the one that stands there.
        let is_as_written = rest.to_ascii_lowercase().starts_with(host);
        (matches!(url.scheme(), "http" | "https") && is_as_written).then(|| Self {
            scheme: url.scheme().to_owned(),
            host: host.to_owned(),
            port: url.port_or_known_default().unwrap_or_default(),
            path: url.path().trim_end_matches('/').to_owned(),
        })
    }
}

/// The address to which the app sends the secret, put together as the app does it.
fn item_address(app: App, settings: &Map<String, Value>) -> Option<Address> {
    let text = |name: &str| match settings.get(name) {
        None | Some(Value::Null) => Some(""),
        Some(value) => value.as_str(),
    };
    if app == App::Jackett {
        let base = text("baseUrl")?.trim_end_matches('/');
        return Address::parse(&format!("{base}{}", text("apiPath")?));
    }
    let host = text("host").filter(|host| !host.is_empty() && !host.contains(['/', ':']))?;
    let port = settings.get("port")?.as_u64()?;
    let scheme = match settings.get("useSsl") {
        None | Some(Value::Null | Value::Bool(false)) => "http",
        Some(Value::Bool(true)) => "https",
        Some(_) => return None,
    };
    let base = text("urlBase")?.trim_matches('/');
    let below = if app == App::Transmission { "/rpc" } else { "" };
    let slash = if base.is_empty() { "" } else { "/" };
    Address::parse(&format!("{scheme}://{host}:{port}{slash}{base}{below}"))
}

fn is_address_of(service: &Service, item: &Address) -> bool {
    std::iter::once(&service.url)
        .chain(&service.also_known_as)
        .filter_map(|text| Address::parse(text))
        .any(|own| {
            let is_same_server =
                (&own.scheme, &own.host, own.port) == (&item.scheme, &item.host, item.port);
            // `also_known_as` can be only the server, for example http://transmission:9091.
            let base = if own.path.is_empty() {
                adapter(service.app).path()
            } else {
                &own.path
            };
            let is_own_path = match (service.app, item.path.strip_prefix(base)) {
                (App::Jackett, Some(below)) => JACKETT_FEED.is_match(below),
                (_, below) => below == Some(""),
            };
            is_same_server && is_own_path
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config;
    use serde_json::json;
    use std::path::Path;

    const CONFIG: &str = r#"
version = 1
[services.jackett]
url = "http://192.0.2.10:9117"
also_known_as = ["http://jackett:9117", "https://media.example.com/jackett"]
[services.transmission]
url = "http://192.0.2.10:9091/transmission/rpc"
also_known_as = ["http://transmission:9091"]
[services.plex]
url = "http://plex:32400"
"#;

    fn matches(app: App, settings: &Value) -> bool {
        let config = config::parse(CONFIG, Path::new("/c/config.toml")).unwrap();
        let settings = settings.as_object().unwrap();
        item_address(app, settings).is_some_and(|address| {
            config
                .services()
                .any(|service| service.app == app && is_address_of(service, &address))
        })
    }

    #[test]
    fn an_indexer_of_a_configured_jackett_matches() {
        for base in [
            "http://jackett:9117/api/v2.0/indexers/one/results/torznab/",
            "http://jackett:9117/api/v2.0/indexers/one/results/torznab",
            "http://192.0.2.10:9117/api/v2.0/indexers/one/results/torznab/",
            "https://media.example.com/jackett/api/v2.0/indexers/one/results/torznab/",
            "https://media.example.com:443/jackett/api/v2.0/indexers/one/results/torznab/",
            // A host name has no case.
            "HTTP://JACKETT:9117/api/v2.0/indexers/one/results/torznab/",
        ] {
            assert!(
                matches(App::Jackett, &json!({"baseUrl": base, "apiPath": "/api"})),
                "{base}"
            );
        }
    }

    #[test]
    fn an_address_that_only_looks_right_gets_no_key() {
        const FEED: &str = "/api/v2.0/indexers/one/results/torznab/";
        for server in [
            "http://evil.example.com:9117",
            "http://jackett:9118",
            "http://jackett",
            "https://jackett:9117",
            "ftp://jackett:9117",
            "http://jackett.:9117",
            "http://jackett.evil.example.com:9117",
            "http://jackett:9117@evil.example.com",
            "http://user@jackett:9117",
            "http://user:pw@jackett:9117",
            "http://jackett:9117\\@evil.example.com",
            "http://evil.example.com#@jackett:9117",
            "http://evil.example.com?http://jackett:9117",
            "http://jackett:9117%2f@evil.example.com",
            "http://jackett\t:9117",
            " http://jackett:9117",
            "http://j\u{430}ckett:9117",
            "http://3221225994:9117",
            "http://192.0.522:9117",
            "//jackett:9117",
            "jackett:9117",
            "",
        ] {
            let settings = json!({"baseUrl": format!("{server}{FEED}"), "apiPath": "/api"});
            assert!(!matches(App::Jackett, &settings), "{server}");
        }
        for (base, path) in [
            // The app joins both as text, so the path can move the host.
            (
                "http://jackett:9117",
                "@evil.example.com/api/v2.0/indexers/one/results/torznab",
            ),
            (
                "http://jackett:9117",
                ".evil.example.com/api/v2.0/indexers/one/results/torznab",
            ),
            // Jackett sends a visitor on to another address from here.
            (
                "http://jackett:9117/UI/Login?ReturnUrl=http://evil.example.com",
                "/api",
            ),
            ("http://jackett:9117/dl/one", "/api"),
            ("http://jackett:9117", "/api"),
            (
                "http://jackett:9117/api/v2.0/indexers/one/../../../../dl/one/results/torznab",
                "/api",
            ),
            (
                "http://jackett:9117//api/v2.0/indexers/one/results/torznab",
                "/api",
            ),
            (
                "https://media.example.com/api/v2.0/indexers/one/results/torznab",
                "/api",
            ),
            (
                "https://media.example.com/jackett2/api/v2.0/indexers/one/results/torznab",
                "/api",
            ),
        ] {
            let settings = json!({"baseUrl": base, "apiPath": path});
            assert!(!matches(App::Jackett, &settings), "{base} {path}");
        }
    }

    #[test]
    fn a_host_with_a_port_must_be_the_whole_address() {
        let client = |host: &str, port: Value, ssl: bool, base: &str| json!({"host": host, "port": port, "useSsl": ssl, "urlBase": base});
        let is_own = |settings: &Value| matches(App::Transmission, settings);
        assert!(is_own(&client(
            "transmission",
            json!(9091),
            false,
            "/transmission/"
        )));
        assert!(is_own(&client(
            "192.0.2.10",
            json!(9091),
            false,
            "transmission"
        )));
        for wrong in [
            client("evil.example.com", json!(9091), false, "/transmission/"),
            client("transmission", json!(9092), false, "/transmission/"),
            client("transmission", json!("9091"), false, "/transmission/"),
            client("transmission", json!(9091), true, "/transmission/"),
            client("transmission", json!(9091), false, "/other/"),
            client("transmission", json!(9091), false, ""),
            client("transmission.", json!(9091), false, "/transmission/"),
            client("user@transmission", json!(9091), false, "/transmission/"),
            client("transmission:9091/transmission/rpc?", json!(1), false, ""),
            client(
                "evil.example.com/transmission",
                json!(9091),
                false,
                "/transmission/",
            ),
            client(
                "transmission",
                json!(9091),
                false,
                "/x@evil.example.com/transmission/",
            ),
            client("", json!(9091), false, "/transmission/"),
            json!({"host": {"secret": true}, "port": 9091, "urlBase": "/transmission/"}),
        ] {
            assert!(!is_own(&wrong), "{wrong}");
        }
        assert!(matches(App::Plex, &json!({"host": "plex", "port": 32400})));
        assert!(!matches(
            App::Plex,
            &json!({"host": "plex", "port": 32400, "urlBase": "/x"})
        ));
    }

    #[test]
    fn the_name_of_a_field_alone_selects_nothing() {
        assert!(own_secret("indexer", "Torznab", "apiKey").is_some());
        for (area, implementation, field) in [
            ("indexer", "Newznab", "apiKey"),
            ("indexer", "Torznab", "password"),
            ("notification", "Webhook", "password"),
            ("notification", "Torznab", "apiKey"),
            ("downloadclient", "QBittorrent", "password"),
        ] {
            assert!(own_secret(area, implementation, field).is_none());
        }
    }
}
