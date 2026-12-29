//! Tdarr. It may run without a login, so the key is optional.

pub mod encode;
pub mod logs;

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Adapter, Fingerprint, RawAnswer, RawCall, Report, facts};
use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::http::{HttpClient, Method, Request, check_path};
use crate::core::runtime::Runtime;

pub struct Tdarr;

/// Talks to the v2 API. Paths are below `/api/v2/`.
pub struct TdarrClient {
    http: HttpClient,
}

impl TdarrClient {
    pub fn new(runtime: &Runtime, service: &Service) -> Result<Self> {
        let mut http = runtime.http(service)?;
        if let Some(key) = runtime.secret(service, Field::ApiKey)? {
            http = http.with_secret_header("x-api-key", &key)?;
        }
        Ok(Self { http })
    }

    pub fn read(&self, path: &str) -> Request<'_> {
        self.http.read(v2(path))
    }

    /// Tdarr reads its database with POST.
    pub fn read_with_body(&self, path: &str, body: &Value) -> Request<'_> {
        self.http.read_with(Method::POST, v2(path)).json_body(body)
    }

    pub fn write(&self, method: Method, path: &str) -> Request<'_> {
        self.http.write(method, v2(path))
    }
}

fn v2(path: &str) -> String {
    format!("/api/v2/{path}")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    #[serde(rename = "status")]
    health: Option<String>,
    is_production: Option<bool>,
    /// Not in version 2.17.
    version: Option<String>,
}

impl Status {
    fn is_from_tdarr(&self) -> bool {
        self.is_production.is_some() && self.health.is_some()
    }
}

impl Adapter for Tdarr {
    fn app(&self) -> App {
        App::Tdarr
    }

    fn port(&self) -> u16 {
        8265
    }

    fn images(&self) -> &'static [&'static str] {
        &["tdarr"]
    }

    fn oldest_supported(&self) -> &'static str {
        "2.17"
    }

    fn fingerprint(&self, http: &HttpClient) -> Result<Option<Fingerprint>> {
        let status: Status = http.read(v2("status")).json()?;
        if !status.is_from_tdarr() {
            return Ok(None);
        }
        // The status stays open when the login is on. The nodes do not.
        let nodes = http.read(v2("get-nodes")).accept_status(&[401]).send();
        Ok(Some(Fingerprint {
            version: status.version,
            needs_login: nodes.is_ok_and(|answer| answer.status == 401),
        }))
    }

    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>> {
        let client = TdarrClient::new(runtime, service)?;
        // The status needs no login, so it proves nothing about the key.
        client.encode_nodes()?;
        Ok(client.read("status").json::<Status>()?.version)
    }

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report> {
        let client = TdarrClient::new(runtime, service)?;
        let nodes = client.encode_nodes()?;
        let names = |is_paused: Option<bool>| -> Vec<&str> {
            let same = nodes.iter().filter(|node| node.is_paused == is_paused);
            same.map(|node| node.name.as_str()).collect()
        };
        let jobs = nodes
            .iter()
            .flat_map(|node| &node.workers)
            .filter(|worker| worker.is_active())
            .count();
        let none = nodes
            .is_empty()
            .then(|| "no nodes are connected".to_owned());
        let unknown = names(None)
            .into_iter()
            .map(|name| format!("Tdarr does not say whether the node {name} is paused"));
        let unread = nodes.iter().filter_map(|node| {
            let jobs = match node.unread_workers {
                1 => "Its job is",
                _ => "Their jobs are",
            };
            Some(format!(
                "The node {} has {}. {jobs} missing here",
                node.name,
                node.unread()?
            ))
        });
        Ok(Report {
            version: client.read("status").json::<Status>()?.version,
            facts: facts([
                ("nodes", json!(nodes.len())),
                ("active_jobs", json!(jobs)),
                ("paused_nodes", json!(names(Some(true)))),
            ]),
            version_note: None,
            warnings: none.into_iter().chain(unknown).chain(unread).collect(),
        })
    }

    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer> {
        let client = TdarrClient::new(runtime, service)?;
        let relative = call.path.trim_start_matches('/');
        let path = if relative.starts_with("api/") {
            call.path.clone()
        } else {
            check_path(&call.path)?;
            v2(relative)
        };
        call.send(client.http.write(call.method(), path))
    }
}
