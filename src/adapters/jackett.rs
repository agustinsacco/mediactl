//! Jackett has two sides. The search API takes the API key. The management API ignores the key and wants the cookie of
//! the admin login.

use serde::Deserialize;
use serde_json::json;

use super::{Adapter, Fingerprint, KeyFile, RawAnswer, RawCall, Report, facts};
use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{HttpClient, Method, Request, Response};
use crate::core::runtime::Runtime;
use crate::core::secret::Secret;

const TORZNAB_ALL: &str = "/api/v2.0/indexers/all/results/torznab/api";
/// The cookie that ASP.NET sets after a login.
const LOGIN_COOKIE: &str = "Jackett";

pub struct Jackett;

/// The search API.
pub struct JackettClient {
    http: HttpClient,
    key: Secret,
}

impl JackettClient {
    pub fn new(runtime: &Runtime, service: &Service) -> Result<Self> {
        Ok(Self {
            key: runtime.required_secret(service, Field::ApiKey)?,
            http: runtime.http(service)?,
        })
    }

    /// A Torznab request over all indexers. An error of Jackett is an `Err`, although its status is 200.
    pub fn torznab(&self, query: &[(&'static str, &str)]) -> Result<String> {
        let mut request = self
            .http
            .read(TORZNAB_ALL)
            .secret_query("apikey", &self.key);
        for (name, value) in query {
            request = request.query(*name, *value);
        }
        let xml = request.send()?.text().into_owned();
        reject_torznab_error(self.http.name(), &xml)?;
        Ok(xml)
    }

    fn count_indexers(&self) -> Result<usize> {
        let xml = self.torznab(&[("t", "indexers"), ("configured", "true")])?;
        let document = roxmltree::Document::parse(&xml).map_err(|_| {
            Error::new(
                ErrorKind::BadResponse,
                format!("{} did not answer with Torznab XML", self.http.name()),
            )
            .with_hint("Check that the url belongs to Jackett.")
        })?;
        Ok(document
            .descendants()
            .filter(|node| node.has_tag_name("indexer"))
            .count())
    }
}

/// The management API, after a login. Paths are below the service address.
pub struct JackettAdmin {
    http: HttpClient,
}

impl JackettAdmin {
    /// Logs in. A Jackett without an admin password lets everybody in.
    pub fn login(runtime: &Runtime, service: &Service) -> Result<Self> {
        let http = runtime.http(service)?;
        let mut cookies = Cookies::default();
        let page = http.read("/UI/Login").accept_status(&[302]).send()?;
        cookies.take(&page, runtime);
        if !cookies.has_login() {
            let password = runtime.required_secret(service, Field::AdminPassword)?;
            // A login changes nothing in the app, so it is a read.
            let answer = http
                .read_with(Method::POST, "/UI/Dashboard")
                .secret_header("Cookie", &cookies.header(runtime))
                .form_body(&[("password", password.expose())])
                .accept_status(&[302])
                .send()?;
            cookies.take(&answer, runtime);
        }
        if !cookies.has_login() {
            return Err(Error::new(
                ErrorKind::Auth,
                format!("{} rejected the admin password", service.name),
            )
            .with_hint(format!(
                "Store it again: mediactl secret set {}.admin_password",
                service.name
            )));
        }
        let http = http.with_secret_header("Cookie", &cookies.header(runtime))?;
        Ok(Self { http })
    }

    pub fn read(&self, path: &str) -> Request<'_> {
        self.http.read(path)
    }

    pub fn write(&self, method: Method, path: &str) -> Request<'_> {
        self.http.write(method, path)
    }
}

#[derive(Default)]
struct Cookies(Vec<(String, Secret)>);

impl Cookies {
    fn take(&mut self, response: &Response, runtime: &Runtime) {
        for header in response.headers.get_all("set-cookie") {
            let pair = header
                .to_str()
                .ok()
                .and_then(|text| text.split(';').next()?.split_once('='));
            let Some((name, value)) = pair else { continue };
            let name = name.trim();
            self.0.retain(|(known, _)| known != name);
            if !value.trim().is_empty() {
                self.0.push((
                    name.to_owned(),
                    Secret::new(value.trim(), &runtime.redactor),
                ));
            }
        }
    }

    fn has_login(&self) -> bool {
        self.0.iter().any(|(name, _)| name == LOGIN_COOKIE)
    }

    fn header(&self, runtime: &Runtime) -> Secret {
        let pairs: Vec<String> = self
            .0
            .iter()
            .map(|(name, value)| format!("{name}={}", value.expose()))
            .collect();
        Secret::new(&pairs.join("; "), &runtime.redactor)
    }
}

/// Jackett reports an error with HTTP 200 and `<error code="100" description="Invalid API Key" />`.
fn reject_torznab_error(name: &str, xml: &str) -> Result<()> {
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return Ok(());
    };
    let root = document.root_element();
    if !root.has_tag_name("error") {
        return Ok(());
    }
    let code: Option<u32> = root.attribute("code").and_then(|code| code.parse().ok());
    let words = root.attribute("description").unwrap_or("no description");
    let error = |kind| Error::new(kind, format!("{name}: {words}"));
    Err(match code {
        Some(..200) => error(ErrorKind::Auth).with_hint(format!(
            "Store the key again: mediactl secret set {name}.api_key"
        )),
        Some(200..300) => error(ErrorKind::Rejected),
        _ => error(ErrorKind::BadResponse),
    })
}

#[derive(Deserialize)]
struct ServerConfig {
    app_version: Option<String>,
}

impl Adapter for Jackett {
    fn app(&self) -> App {
        App::Jackett
    }

    fn port(&self) -> u16 {
        9117
    }

    fn images(&self) -> &'static [&'static str] {
        &["jackett"]
    }

    fn key_files(&self) -> &'static [KeyFile] {
        &[KeyFile {
            field: Field::ApiKey,
            relative: &["Jackett/ServerConfig.json", "ServerConfig.json"],
            absolute: &[
                "~/.config/Jackett/ServerConfig.json",
                "/var/lib/jackett/ServerConfig.json",
            ],
            pattern: r#""APIKey"\s*:\s*"([^"]+)""#,
        }]
    }

    fn oldest_supported(&self) -> &'static str {
        "0.21"
    }

    fn fingerprint(&self, http: &HttpClient) -> Result<Option<Fingerprint>> {
        let answer = http
            .read(TORZNAB_ALL)
            .query("t", "caps")
            .accept_status(&[401, 403])
            .send()?;
        let known = roxmltree::Document::parse(&answer.text()).is_ok_and(|document| {
            let root = document.root_element();
            let words = root
                .attribute("description")
                .unwrap_or_default()
                .to_ascii_lowercase();
            root.has_tag_name("error") && words.contains("api") && words.contains("key")
        });
        Ok(known.then_some(Fingerprint { version: None }))
    }

    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>> {
        JackettClient::new(runtime, service)?.count_indexers()?;
        // The version is only in the management API.
        if runtime.secret(service, Field::AdminPassword)?.is_none() {
            return Ok(None);
        }
        let admin = JackettAdmin::login(runtime, service)?;
        let config: ServerConfig = admin.read("/api/v2.0/server/config").json()?;
        Ok(config.app_version)
    }

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report> {
        let indexers = JackettClient::new(runtime, service)?.count_indexers()?;
        let none = (indexers == 0).then(|| "no indexers are configured".to_owned());
        Ok(Report {
            version: None,
            facts: facts([("indexers", json!(indexers))]),
            warnings: none.into_iter().collect(),
        })
    }

    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer> {
        let client = JackettClient::new(runtime, service)?;
        let request = client
            .http
            .write(call.method(), call.path.as_str())
            .secret_query("apikey", &client.key);
        let answer = call.send(request)?;
        reject_torznab_error(&service.name, &String::from_utf8_lossy(&answer.body))?;
        Ok(answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn an_error_element_has_a_kind() {
        for (xml, kind) in [
            (
                r#"<error code="100" description="Invalid API Key" />"#,
                Some(ErrorKind::Auth),
            ),
            (
                r#"<?xml version="1.0"?><error code="201" description="Incorrect parameter"/>"#,
                Some(ErrorKind::Rejected),
            ),
            (
                r#"<error code="900" description="x"/>"#,
                Some(ErrorKind::BadResponse),
            ),
            ("<error/>", Some(ErrorKind::BadResponse)),
            ("<indexers><error/></indexers>", None),
            ("{}", None),
        ] {
            assert_eq!(
                reject_torznab_error("jackett", xml)
                    .err()
                    .map(|error| error.kind),
                kind,
                "{xml}"
            );
        }
    }

    proptest! {
        #[test]
        fn never_panics(xml in ".{0,80}") {
            let _ = reject_torznab_error("jackett", &xml);
            let _ = reject_torznab_error("jackett", &format!("<error code=\"{xml}\"/>"));
        }
    }
}
