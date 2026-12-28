//! Everything mediactl knows about each app. One app is one file, and typed calls for one area go in a file below it.

pub mod arr;
pub mod flaresolverr;
pub mod jackett;
pub mod plex;
pub mod tdarr;
pub mod transmission;

use serde_json::{Map, Value};

use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::http::{HttpClient, Method, Request, Response};
use crate::core::runtime::Runtime;

/// A file in which the app itself keeps its key. mediactl points at it, so a key that changes keeps working.
#[derive(Debug, Clone, Copy)]
pub struct KeyFile {
    pub field: Field,
    /// Below the config directory of the app.
    pub relative: &'static [&'static str],
    /// Where common installs keep it. `~/` is the home directory.
    pub absolute: &'static [&'static str],
    /// The first group is the secret.
    pub pattern: &'static str,
    /// The first group is the port of the app. `None` when the file does not tell it.
    pub port_pattern: Option<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fingerprint {
    /// `None` when the app tells it only with a credential.
    pub version: Option<String>,
    /// The app can run without a login, and this one refused a call without it.
    pub needs_login: bool,
}

/// What `status` shows of an app that answered.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub version: Option<String>,
    /// Why the version is not known, when there is more to say than that the app did not tell it.
    pub version_note: Option<String>,
    pub facts: Map<String, Value>,
    pub warnings: Vec<String>,
}

/// One call of `mediactl api`.
#[derive(Debug, Clone)]
pub struct RawCall {
    pub method: Option<Method>,
    pub path: String,
    pub body: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct RawAnswer {
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

pub trait Adapter: Sync {
    fn app(&self) -> App;

    fn port(&self) -> u16;

    /// The path that belongs to the default address, for example the RPC path.
    fn path(&self) -> &'static str {
        ""
    }

    /// The last part of the names of its container images.
    fn images(&self) -> &'static [&'static str];

    fn key_files(&self) -> &'static [KeyFile] {
        &[]
    }

    /// Whether the app gives its log over HTTP. If not, `init` sets a log source that it finds.
    fn has_api_logs(&self) -> bool {
        true
    }

    /// `doctor` warns below this version.
    fn oldest_supported(&self) -> &'static str;

    /// Recognizes the app without a credential. `None` for any other app.
    fn fingerprint(&self, http: &HttpClient) -> Result<Option<Fingerprint>>;

    /// Proves that the address and the credentials work. Returns the version.
    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>>;

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report>;

    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer>;
}

pub fn adapter(app: App) -> &'static dyn Adapter {
    match app {
        App::Radarr => &arr::RADARR,
        App::Sonarr => &arr::SONARR,
        App::Transmission => &transmission::Transmission,
        App::Jackett => &jackett::Jackett,
        App::Flaresolverr => &flaresolverr::Flaresolverr,
        App::Plex => &plex::Plex,
        App::Tdarr => &tdarr::Tdarr,
    }
}

impl RawCall {
    fn method(&self) -> Method {
        let default = if self.body.is_some() {
            Method::POST
        } else {
            Method::GET
        };
        self.method.clone().unwrap_or(default)
    }

    /// Always a write, so it is sent at most once: even a GET can start something.
    fn send(&self, request: Request<'_>) -> Result<RawAnswer> {
        let request = match &self.body {
            Some(body) => request.json_body(body),
            None => request,
        };
        Ok(request.send()?.into())
    }
}

impl From<Response> for RawAnswer {
    fn from(response: Response) -> Self {
        Self {
            content_type: response.header("content-type").map(str::to_owned),
            body: response.body,
        }
    }
}

/// Whether an app can have made this text as a session ID or a cookie. Those are registered as secrets, so an app that
/// sends an ordinary text in their place could hide that text in the results of other services.
fn is_session_token(text: &str) -> bool {
    text.len() >= 16
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_+=%~".contains(&byte))
}

fn facts<const N: usize>(items: [(&str, Value); N]) -> Map<String, Value> {
    items
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

/// Whether `version` is below `oldest`. Text that is not a version is not.
pub fn is_older(version: &str, oldest: &str) -> bool {
    let parts = |text: &str| -> Vec<u32> {
        text.trim_start_matches('v')
            .split(|character: char| !character.is_ascii_digit())
            .map_while(|part| part.parse().ok())
            .collect()
    };
    let (version, oldest) = (parts(version), parts(oldest));
    !version.is_empty() && version < oldest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_text_is_no_session_token() {
        for text in [
            "5.14.0.9383",
            "1.41.0.8992-8463ad060",
            "The queue has a warning",
            "short-token",
            "/downloads/complete/movies",
        ] {
            assert!(!is_session_token(text), "{text}");
        }
        assert!(is_session_token("CfDJ8Nx-0_aZ%2B4k7Q"));
        assert!(is_session_token(&"aB3".repeat(16)));
    }

    #[test]
    fn versions_compare_by_number() {
        assert!(is_older("4.9.1", "5.0"));
        assert!(is_older("v0.9.200", "0.21"));
        assert!(!is_older("10.0", "5.0"));
        assert!(!is_older("5.0.0.1", "5.0"));
        assert!(!is_older("1.41.0.8992-8463ad060", "1.32"));
        assert!(!is_older("unknown", "5.0"));
    }

    #[test]
    fn each_app_has_its_own_adapter() {
        for app in App::ALL {
            let adapter = adapter(app);
            assert_eq!(adapter.app(), app);
            for file in adapter.key_files() {
                assert!(app.secret_field(file.field).is_some());
                for pattern in std::iter::once(file.pattern).chain(file.port_pattern) {
                    regex::Regex::new(pattern).unwrap();
                }
            }
        }
    }
}
