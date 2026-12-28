//! Jackett has two sides. The search API takes the API key. The management API ignores the key and wants the cookie of
//! the admin login.

pub mod logs;

use serde::Deserialize;
use serde_json::json;

use super::{Adapter, Fingerprint, KeyFile, RawAnswer, RawCall, Report, facts, is_session_token};
use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{HttpClient, Method, Request, Response};
use crate::core::output::app_words;
use crate::core::redact::Redactor;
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
        reject_torznab_error(self.http.name(), &xml, self.http.redactor())?;
        Ok(xml)
    }

    fn count_indexers(&self) -> Result<usize> {
        let xml = self.torznab(&[("t", "indexers"), ("configured", "true")])?;
        let count = roxmltree::Document::parse(&xml).ok().and_then(|document| {
            let root = document.root_element();
            let indexers = root.children().filter(|node| node.has_tag_name("indexer"));
            // Any other document is not an answer of Jackett, and proves nothing about the key.
            root.has_tag_name("indexers").then(|| indexers.count())
        });
        count.ok_or_else(|| {
            Error::new(
                ErrorKind::BadResponse,
                format!(
                    "{} did not answer with a list of indexers",
                    self.http.name()
                ),
            )
            .with_hint("Check that the url belongs to Jackett.")
        })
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
        let mut cookies = visit(&http, runtime, service)?;
        if !cookies.has_login() {
            let password = runtime.required_secret(service, Field::AdminPassword)?;
            // A login changes nothing in the app, so it is a read.
            let mut request = http
                .read_with(Method::POST, "/UI/Dashboard")
                .form_body(&[("password", password.expose())])
                .accept_status(&[302]);
            if let Some(header) = cookies.header() {
                request = request.secret_header("Cookie", &header);
            }
            cookies.take(&request.send()?, runtime, &service.name)?;
        }
        Self::with_cookies(http, &cookies)?.ok_or_else(|| {
            Error::new(
                ErrorKind::Auth,
                format!("{} rejected the admin password", service.name),
            )
            .with_hint(format!(
                "Store it again: mediactl secret set {}.admin_password",
                service.name
            ))
        })
    }

    /// Gets in when Jackett has no admin password, and else gives `None`. It never sends a password.
    fn enter_open(runtime: &Runtime, service: &Service) -> Result<Option<Self>> {
        let http = runtime.http(service)?;
        let cookies = visit(&http, runtime, service)?;
        Self::with_cookies(http, &cookies)
    }

    fn with_cookies(http: HttpClient, cookies: &Cookies) -> Result<Option<Self>> {
        let header = cookies.header().filter(|_| cookies.has_login());
        header
            .map(|header| {
                Ok(Self {
                    http: http.with_secret_header("Cookie", &header)?,
                })
            })
            .transpose()
    }

    fn version(&self) -> Result<Option<String>> {
        let config: ServerConfig = self.read("/api/v2.0/server/config").json()?;
        Ok(config.app_version)
    }

    pub fn read(&self, path: &str) -> Request<'_> {
        self.http.read(path)
    }

    pub fn write(&self, method: Method, path: &str) -> Request<'_> {
        self.http.write(method, path)
    }
}

/// Opens the login page. It logs everybody in when Jackett has no admin password.
fn visit(http: &HttpClient, runtime: &Runtime, service: &Service) -> Result<Cookies> {
    let mut cookies = Cookies::default();
    // The first visit only tests that the client keeps cookies.
    for page in ["/UI/Login", "/UI/Login?cookiesChecked=1"] {
        let mut request = http.read(page).accept_status(&[302]);
        if let Some(header) = cookies.header() {
            request = request.secret_header("Cookie", &header);
        }
        cookies.take(&request.send()?, runtime, &service.name)?;
        if cookies.has_login() {
            break;
        }
    }
    Ok(cookies)
}

/// The version without a login, or why it is not known. The search works without it, so this is no problem of Jackett.
fn open_version(
    runtime: &Runtime,
    service: &Service,
) -> std::result::Result<Option<String>, String> {
    match JackettAdmin::enter_open(runtime, service) {
        Ok(Some(admin)) => admin.version(),
        Ok(None) => {
            return Err(format!(
                "Jackett tells it only after a login with the admin password, and this command sends none. See: mediactl doctor --service {}",
                service.name
            ));
        }
        Err(error) => Err(error),
    }
    .map_err(|error| error.message)
}

#[derive(Default)]
struct Cookies(Vec<(String, Secret)>);

impl Cookies {
    fn take(&mut self, response: &Response, runtime: &Runtime, service: &str) -> Result<()> {
        for header in response.headers.get_all("set-cookie") {
            let pair = header
                .to_str()
                .ok()
                .and_then(|text| text.split(';').next()?.split_once('='));
            let Some((name, value)) = pair else { continue };
            let (name, value) = (name.trim(), value.trim());
            let value = if is_session_token(value) {
                Secret::new(value, &runtime.redactor)
            } else if name == LOGIN_COOKIE && !value.is_empty() {
                return Err(Error::new(
                    ErrorKind::BadResponse,
                    format!("{service} gave a login cookie that is not valid"),
                )
                .with_hint("Check that the url belongs to Jackett."));
            } else {
                // Such as `TestCookie=1`. It gives access to nothing.
                Secret::visible(value)
            };
            self.0.retain(|(known, _)| known != name);
            if !value.expose().is_empty() {
                self.0.push((name.to_owned(), value));
            }
        }
        Ok(())
    }

    fn has_login(&self) -> bool {
        self.0.iter().any(|(name, _)| name == LOGIN_COOKIE)
    }

    /// Its secret parts are registered already, one by one.
    fn header(&self) -> Option<Secret> {
        let pairs: Vec<String> = self
            .0
            .iter()
            .map(|(name, value)| format!("{name}={}", value.expose()))
            .collect();
        (!pairs.is_empty()).then(|| Secret::visible(&pairs.join("; ")))
    }
}

/// Jackett reports an error with HTTP 200 and `<error code="100" description="Invalid API Key" />`.
fn reject_torznab_error(name: &str, xml: &str, redactor: &Redactor) -> Result<()> {
    let Ok(document) = roxmltree::Document::parse(xml) else {
        return Ok(());
    };
    let root = document.root_element();
    if !root.has_tag_name("error") {
        return Ok(());
    }
    let code: Option<u32> = root.attribute("code").and_then(|code| code.parse().ok());
    let words = root.attribute("description").unwrap_or("no description");
    let error = |kind| Error::new(kind, format!("{name}: {}", app_words(words, redactor)));
    Err(match code {
        Some(..200) => error(ErrorKind::Auth).with_hint(format!(
            "Store the key again: mediactl secret set {name}.api_key"
        )),
        Some(200..300) => error(ErrorKind::Rejected),
        _ => error(ErrorKind::BadResponse),
    })
}

/// Everything in the API except the search results, which take the key in each of their formats.
fn is_management_path(path: &str) -> bool {
    let path = path
        .split('?')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    match parts.as_slice() {
        ["api", "v2.0", "indexers", _, "results", ..] => false,
        ["api", "v2.0", ..] => true,
        _ => false,
    }
}

/// Without an admin password in the config, a refused login means that it is needed.
pub fn management_login(runtime: &Runtime, service: &Service) -> Result<JackettAdmin> {
    let has_password = runtime.secret(service, Field::AdminPassword)?.is_some();
    JackettAdmin::login(runtime, service).map_err(|error| {
        if has_password || error.kind != ErrorKind::Auth {
            return error;
        }
        let name = &service.name;
        Error::not_configured(format!("{name} needs its admin password for this path"))
            .with_hint(format!("Run: mediactl secret set {name}.admin_password"))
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
            port_pattern: Some(r#""Port"\s*:\s*([0-9]+)"#),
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
        Ok(known.then(Fingerprint::default))
    }

    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>> {
        JackettClient::new(runtime, service)?.count_indexers()?;
        if runtime.secret(service, Field::AdminPassword)?.is_none() {
            return Ok(open_version(runtime, service).unwrap_or_default());
        }
        JackettAdmin::login(runtime, service)?.version()
    }

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report> {
        let indexers = JackettClient::new(runtime, service)?.count_indexers()?;
        let none = (indexers == 0).then(|| "no indexers are configured".to_owned());
        // `status` and `errors` run often, so they never send the password: a wrong one would be one more failed login
        // each time. `doctor` tests it.
        let version = open_version(runtime, service);
        Ok(Report {
            version_note: version.as_ref().err().cloned(),
            version: version.unwrap_or_default(),
            facts: facts([("indexers", json!(indexers))]),
            warnings: none.into_iter().collect(),
        })
    }

    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer> {
        if is_management_path(&call.path) {
            // An answer of the management API can hold the key, so the redactor must know it.
            runtime.secret(service, Field::ApiKey)?;
            let admin = management_login(runtime, service)?;
            return call.send(admin.write(call.method(), &call.path));
        }
        let client = JackettClient::new(runtime, service)?;
        let request = client
            .http
            .write(call.method(), call.path.as_str())
            .secret_query("apikey", &client.key);
        let answer = call.send(request)?;
        reject_torznab_error(
            &service.name,
            &String::from_utf8_lossy(&answer.body),
            &runtime.redactor,
        )?;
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
                reject_torznab_error("jackett", xml, &Redactor::new())
                    .err()
                    .map(|error| error.kind),
                kind,
                "{xml}"
            );
        }
    }

    #[test]
    fn only_the_search_works_without_a_login() {
        for path in [
            "api/v2.0/server/config",
            "/API/v2.0/Indexers",
            "/api/v2.0/indexers/one/config?x=/results/torznab",
        ] {
            assert!(is_management_path(path), "{path}");
        }
        for path in [
            "/api/v2.0/indexers/all/results/torznab/api?t=caps",
            "api/v2.0/indexers/one/results/torznab",
            "/api/v2.0/indexers/all/results?query=x",
            "/UI/Login",
            "/dl/one/",
        ] {
            assert!(!is_management_path(path), "{path}");
        }
    }

    proptest! {
        #[test]
        fn never_panics(xml in ".{0,80}") {
            let redactor = Redactor::new();
            let _ = reject_torznab_error("jackett", &xml, &redactor);
            let _ = reject_torznab_error("jackett", &format!("<error code=\"{xml}\"/>"), &redactor);
        }
    }
}
