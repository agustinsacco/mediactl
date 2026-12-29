//! Radarr and Sonarr. They share one codebase and the same v3 API.

pub mod commands;
pub mod files;
pub mod history;
pub mod indexers;
pub mod library;
pub mod logs;
pub mod manual_import;
pub mod queue;
pub mod release_cache;
pub mod releases;

use serde::Deserialize;
use serde_json::json;

use super::{Adapter, Fingerprint, KeyFile, RawAnswer, RawCall, Report, facts};
use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{HttpClient, Method, Request, Response};
use crate::core::output::{app_words, without_links};
use crate::core::redact::Redactor;
use crate::core::runtime::Runtime;

const KEY_PATTERN: &str = "<ApiKey>([^<]+)</ApiKey>";
const PORT_PATTERN: &str = "<Port>([0-9]+)</Port>";

pub static RADARR: Arr = Arr {
    app: App::Radarr,
    port: 7878,
    images: &["radarr"],
    oldest: "5.0",
    key_files: &[KeyFile {
        field: Field::ApiKey,
        relative: &["config.xml"],
        absolute: &["~/.config/Radarr/config.xml", "/var/lib/radarr/config.xml"],
        pattern: KEY_PATTERN,
        port_pattern: Some(PORT_PATTERN),
    }],
};

pub static SONARR: Arr = Arr {
    app: App::Sonarr,
    port: 8989,
    images: &["sonarr"],
    oldest: "4.0",
    key_files: &[KeyFile {
        field: Field::ApiKey,
        relative: &["config.xml"],
        absolute: &["~/.config/Sonarr/config.xml", "/var/lib/sonarr/config.xml"],
        pattern: KEY_PATTERN,
        port_pattern: Some(PORT_PATTERN),
    }],
};

pub struct Arr {
    app: App,
    port: u16,
    images: &'static [&'static str],
    oldest: &'static str,
    key_files: &'static [KeyFile],
}

/// Talks to the v3 API. Paths are below `/api/v3/`.
pub struct ArrClient {
    http: HttpClient,
}

impl ArrClient {
    pub fn new(runtime: &Runtime, service: &Service) -> Result<Self> {
        let key = runtime.required_secret(service, Field::ApiKey)?;
        let http = runtime
            .http(service)?
            .with_secret_header("X-Api-Key", &key)?;
        Ok(Self { http })
    }

    /// What the app itself says is wrong, in its words.
    pub fn health_problems(&self) -> Result<Vec<String>> {
        let health: Vec<Health> = self.read("health").json()?;
        let is_problem = |item: &Health| !matches!(item.r#type.as_str(), "ok" | "notice");
        Ok(health
            .into_iter()
            .filter(is_problem)
            .map(|item| without_links(&item.message, self.redactor()))
            .collect())
    }

    /// The name of the service, for messages.
    pub fn name(&self) -> &str {
        self.http.name()
    }

    /// For the words of the app, which can repeat a secret.
    pub fn redactor(&self) -> &Redactor {
        self.http.redactor()
    }

    pub fn read(&self, path: &str) -> Request<'_> {
        self.http.read(v3(path))
    }

    pub fn write(&self, method: Method, path: &str) -> Request<'_> {
        self.http.write(method, v3(path))
    }
}

/// For a change whose answer says nothing: it is empty or JSON. The page of a login proxy is not, and then nothing
/// happened.
pub fn confirm(answer: &Response) -> Result<()> {
    if answer.body.is_empty() {
        return Ok(());
    }
    answer.json::<serde_json::Value>().map(|_| ())
}

fn v3(path: &str) -> String {
    format!("/api/v3/{path}")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SystemStatus {
    version: String,
    app_name: Option<String>,
}

#[derive(Deserialize)]
struct Health {
    r#type: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueStatus {
    #[serde(default)]
    errors: bool,
    #[serde(default)]
    warnings: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RootFolder {
    path: String,
    accessible: bool,
    free_space: Option<i64>,
}

impl Arr {
    /// Both apps answer the same calls, so a wrong address looks right until a command asks for a movie.
    fn system_status(&self, client: &ArrClient) -> Result<SystemStatus> {
        let status: SystemStatus = client.read("system/status").json()?;
        match &status.app_name {
            Some(other) if !other.eq_ignore_ascii_case(self.app.as_str()) => Err(Error::new(
                ErrorKind::BadResponse,
                format!(
                    "The address of {} belongs to {}, not to {}",
                    client.http.name(),
                    app_words(other, client.redactor()),
                    self.app.title()
                ),
            )
            .with_hint("Set the url and the key of the right app.")),
            _ => Ok(status),
        }
    }

    fn is_named_in(&self, page: &str) -> bool {
        let page = page.to_ascii_lowercase();
        page.split("<title>")
            .nth(1)
            .and_then(|rest| rest.split('<').next())
            .is_some_and(|title| title.contains(self.app.as_str()))
    }
}

impl Adapter for Arr {
    fn app(&self) -> App {
        self.app
    }

    fn port(&self) -> u16 {
        self.port
    }

    fn images(&self) -> &'static [&'static str] {
        self.images
    }

    fn key_files(&self) -> &'static [KeyFile] {
        self.key_files
    }

    fn oldest_supported(&self) -> &'static str {
        self.oldest
    }

    fn fingerprint(&self, http: &HttpClient) -> Result<Option<Fingerprint>> {
        // Without a login, /login redirects to the main page.
        let mut page = http
            .read("/login")
            .accept_status(&[301, 302, 303, 307, 308, 401])
            .send()?;
        if (300..400).contains(&page.status) {
            page = http.read("/").accept_status(&[401]).send()?;
        }
        // With basic authentication there is no page, but the header has the name.
        let realm = page
            .header("www-authenticate")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let known = self.is_named_in(&page.text()) || realm.contains(self.app.as_str());
        Ok(known.then(Fingerprint::default))
    }

    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>> {
        let client = ArrClient::new(runtime, service)?;
        Ok(Some(self.system_status(&client)?.version))
    }

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report> {
        let client = ArrClient::new(runtime, service)?;
        let system = self.system_status(&client)?;
        let health: Vec<Health> = client.read("health").json()?;
        let queue: QueueStatus = client.read("queue/status").json()?;
        let roots: Vec<RootFolder> = client.read("rootfolder").json()?;

        let mut warnings: Vec<String> = health
            .iter()
            .map(|item| {
                let message = without_links(&item.message, client.redactor());
                format!("{}: {message}", item.r#type)
            })
            .collect();
        if queue.errors {
            warnings.push("the download queue has errors".into());
        } else if queue.warnings {
            warnings.push("the download queue has warnings".into());
        }
        // The status counts episodes, so a season pack would be many. The queue command counts downloads.
        let queued = match client.queue() {
            Ok(downloads) => Some(downloads.len()),
            Err(error) => {
                warnings.push(format!(
                    "the download queue was not counted: {}",
                    error.message
                ));
                None
            }
        };
        for root in roots.iter().filter(|root| !root.accessible) {
            warnings.push(format!("the root folder {} is not accessible", root.path));
        }
        // Two folders can be on one disk, so a sum would be wrong. The fullest disk is the one that matters.
        let free = roots.iter().filter_map(|root| root.free_space).min();
        Ok(Report {
            version: Some(system.version),
            facts: facts([("queued", json!(queued)), ("free_bytes", json!(free))]),
            version_note: None,
            warnings,
        })
    }

    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer> {
        let client = ArrClient::new(runtime, service)?;
        let relative = call.path.trim_start_matches('/');
        let first = relative.split(['/', '?']).next().unwrap_or_default();
        let path = if matches!(first, "api" | "ping" | "feed") {
            call.path.clone()
        } else {
            // The path itself is checked, not only the joined one: "//host" must not become harmless.
            crate::core::http::check_path(&call.path)?;
            v3(relative)
        };
        call.send(client.http.write(call.method(), path))
    }
}
