//! Plex Media Server. The token travels in a header, which keeps it out of URLs and so out of proxy logs.

pub mod accounts;
pub mod activity;
pub mod history;
pub mod library;
pub mod logs;
pub mod sessions;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use super::{Adapter, Fingerprint, KeyFile, RawAnswer, RawCall, Report, facts};
use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::http::{HttpClient, Method, Request};
use crate::core::runtime::Runtime;
use sessions::Decisions;

/// Where the shares of a server are listed. `main` gives it to the Runtime as `plex_tv`.
pub const PLEX_TV: &str = "https://plex.tv";

pub struct Plex;

pub struct PlexClient {
    http: HttpClient,
}

impl PlexClient {
    pub fn new(runtime: &Runtime, service: &Service) -> Result<Self> {
        let token = runtime.required_secret(service, Field::Token)?;
        let http = runtime
            .http(service)?
            .with_secret_header("X-Plex-Token", &token)?;
        Ok(Self { http })
    }

    /// Only for a path that starts nothing. A GET on a `refresh` path is a write.
    pub fn read(&self, path: &str) -> Request<'_> {
        self.http.read(path)
    }

    pub fn write(&self, method: Method, path: &str) -> Request<'_> {
        self.http.write(method, path)
    }
}

/// Every JSON answer of Plex has this one field around it.
#[derive(Deserialize)]
struct Envelope<T> {
    #[serde(rename = "MediaContainer")]
    container: T,
}

/// Sends a request and returns what is in its `MediaContainer`.
pub fn container<T: DeserializeOwned>(request: Request<'_>) -> Result<T> {
    Ok(request.json::<Envelope<T>>()?.container)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Identity {
    machine_identifier: Option<String>,
    version: Option<String>,
}

/// The answer of `/status/sessions`. `S` is what the caller needs of each one, so a strange field somewhere else in it
/// can't stop the guard.
#[derive(Deserialize)]
struct Sessions<S> {
    #[serde(rename = "Metadata", default = "Vec::new")]
    items: Vec<S>,
}

#[derive(Deserialize)]
struct Session {
    #[serde(rename = "TranscodeSession")]
    transcode: Option<Decisions>,
}

impl Session {
    /// Audio alone or a new container costs almost nothing.
    fn transcodes_video(&self) -> bool {
        let video = self.transcode.as_ref().and_then(Decisions::video);
        video == Some(sessions::TRANSCODE)
    }
}

impl Adapter for Plex {
    fn app(&self) -> App {
        App::Plex
    }

    fn port(&self) -> u16 {
        32400
    }

    fn images(&self) -> &'static [&'static str] {
        &["plex", "pms-docker", "plexmediaserver"]
    }

    fn key_files(&self) -> &'static [KeyFile] {
        &[KeyFile {
            field: Field::Token,
            relative: &["Library/Application Support/Plex Media Server/Preferences.xml"],
            absolute: &[
                "/var/lib/plexmediaserver/Library/Application Support/Plex Media Server/Preferences.xml",
            ],
            pattern: "PlexOnlineToken=\"([^\"]+)\"",
            port_pattern: None,
        }]
    }

    fn oldest_supported(&self) -> &'static str {
        "1.32"
    }

    fn fingerprint(&self, http: &HttpClient) -> Result<Option<Fingerprint>> {
        let identity: Identity = container(http.read("/identity"))?;
        Ok(identity.machine_identifier.map(|_| Fingerprint {
            version: identity.version,
            ..Fingerprint::default()
        }))
    }

    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>> {
        let client = PlexClient::new(runtime, service)?;
        // Only the token of the owner can list sessions. The one of a guest fails here and not later.
        container::<Sessions<Session>>(client.read("/status/sessions"))?;
        Ok(container::<Identity>(client.read("/identity"))?.version)
    }

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report> {
        let client = PlexClient::new(runtime, service)?;
        let sessions = container::<Sessions<Session>>(client.read("/status/sessions"))?.items;
        let transcoding = sessions
            .iter()
            .filter(|item| item.transcodes_video())
            .count();
        Ok(Report {
            version: container::<Identity>(client.read("/identity"))?.version,
            facts: facts([
                ("streams", json!(sessions.len())),
                ("transcoding", json!(transcoding)),
            ]),
            version_note: None,
            warnings: Vec::new(),
        })
    }

    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer> {
        let client = PlexClient::new(runtime, service)?;
        call.send(client.write(call.method(), &call.path))
    }
}
