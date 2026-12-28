//! The only place that builds an HTTP client.
//!
//! A request stays on the configured origin and below its path prefix, follows no redirect, uses no proxy from the
//! environment, and has a time limit and a size limit. The adapter says whether it is a read or a write.

use std::borrow::Cow;
use std::cell::Cell;
use std::fmt::Debug;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use jiff::Timestamp;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use ureq::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig, TlsProvider, parse_pem};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};
use ureq::{Agent, Body};
use url::Url;

pub use ureq::http::Method;

use super::error::{Error, ErrorKind, Result};
use super::output;
use super::secret::Secret;

pub const DEFAULT_BODY_LIMIT: u64 = 64 << 20;
const ERROR_BODY_LIMIT: u64 = 64 << 10;
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];

/// The certificates that a server can be checked against.
#[derive(Clone)]
pub struct TrustRoots(Arc<Vec<Certificate<'static>>>);

impl TrustRoots {
    /// The system store. The bundled Mozilla roots only stand in for an empty one, so a certificate authority that
    /// the admin removed stays removed.
    #[must_use]
    pub fn system() -> Self {
        let found = rustls_native_certs::load_native_certs().certs;
        let roots: Vec<_> = if found.is_empty() {
            webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .map(|root| Certificate::from_der(root).to_owned())
                .collect()
        } else {
            found
                .iter()
                .map(|root| Certificate::from_der(root).to_owned())
                .collect()
        };
        Self(Arc::new(roots))
    }

    /// Adds the certificates of the config's `ca_file`.
    pub fn with_file(&self, path: &Path) -> Result<Self> {
        let problem =
            |text: &str| Error::not_configured(format!("ca_file {} {text}", path.display()));
        let pem = std::fs::read(path)
            .map_err(|error| problem(&format!("can't be read ({})", error.kind())))?;
        let mut roots = self.0.as_ref().clone();
        let before = roots.len();
        for item in parse_pem(&pem) {
            if let PemItem::Certificate(root) = item.map_err(|_| problem("is not valid PEM"))? {
                roots.push(root);
            }
        }
        if roots.len() == before {
            return Err(problem("holds no certificate"));
        }
        Ok(Self(Arc::new(roots)))
    }
}

pub struct HttpSettings<'a> {
    /// The service name, for messages.
    pub name: &'a str,
    pub url: &'a str,
    pub proxy: Option<&'a str>,
    pub timeout: Duration,
    /// Needed for https only.
    pub roots: Option<TrustRoots>,
    /// Discovery turns this off.
    pub retry_reads: bool,
}

/// Talks to one app. Cheap to clone.
#[derive(Clone)]
pub struct HttpClient {
    agent: Agent,
    name: Arc<str>,
    base: Url,
    headers: HeaderMap,
    timeout: Duration,
    retry_reads: bool,
}

impl HttpClient {
    pub fn new(settings: HttpSettings<'_>) -> Result<Self> {
        let base = Url::parse(settings.url)
            .map_err(|_| Error::usage("The address of the service is not a URL"))?;
        let proxy = settings
            .proxy
            .map(ureq::Proxy::new)
            .transpose()
            .map_err(|_| Error::not_configured(format!("{}: proxy is not valid", settings.name)))?;
        let roots = settings
            .roots
            .map_or_else(Default::default, |roots| roots.0);
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .root_certs(RootCerts::Specific(roots))
            .unversioned_rustls_crypto_provider(crypto_provider())
            .build();
        let config = Agent::config_builder()
            .proxy(proxy)
            .tls_config(tls)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .http_status_as_error(false)
            // A connection that the app closed while it was idle would make a write fail after it was sent.
            .max_idle_connections(0)
            .user_agent(concat!("mediactl/", env!("CARGO_PKG_VERSION")))
            .accept("application/json")
            .build();
        Ok(Self {
            agent: Agent::with_parts(
                config,
                DefaultConnector::default().chain(SentTracker),
                DefaultResolver::default(),
            ),
            name: settings.name.into(),
            base,
            headers: HeaderMap::new(),
            timeout: settings.timeout,
            retry_reads: settings.retry_reads,
        })
    }

    /// Sends this header with every request.
    pub fn with_secret_header(mut self, name: &str, value: &Secret) -> Result<Self> {
        let (name, value) = secret_header(name, value)?;
        self.headers.insert(name, value);
        Ok(self)
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// A GET that changes nothing.
    pub fn read(&self, path: impl Into<String>) -> Request<'_> {
        self.request(Access::Read, Method::GET, path.into())
    }

    /// A read that uses another method. Tdarr and Transmission read with POST.
    pub fn read_with(&self, method: Method, path: impl Into<String>) -> Request<'_> {
        self.request(Access::Read, method, path.into())
    }

    /// A request that can change something, whatever its method. It is sent at most once.
    pub fn write(&self, method: Method, path: impl Into<String>) -> Request<'_> {
        self.request(Access::Write, method, path.into())
    }

    fn request(&self, access: Access, method: Method, path: String) -> Request<'_> {
        Request {
            client: self,
            access,
            method,
            path,
            query: Vec::new(),
            headers: self.headers.clone(),
            body: None,
            accepted: Vec::new(),
            timeout: self.timeout,
            body_limit: DEFAULT_BODY_LIMIT,
            state_command: "mediactl status".into(),
            problem: None,
        }
    }

    fn origin(&self) -> String {
        self.base.origin().ascii_serialization()
    }
}

#[expect(
    deprecated,
    reason = "the design chose ring: aws-lc, which has the post-quantum key exchange, builds a C library"
)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Read,
    Write,
}

/// Percent-encodes text from outside, so that it is one segment of a path.
#[must_use]
pub fn segment(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[must_use = "a request is sent by send, json or stream"]
pub struct Request<'c> {
    client: &'c HttpClient,
    access: Access,
    method: Method,
    path: String,
    query: Vec<(Cow<'static, str>, String)>,
    headers: HeaderMap,
    body: Option<Vec<u8>>,
    accepted: Vec<u16>,
    timeout: Duration,
    body_limit: u64,
    state_command: Cow<'static, str>,
    problem: Option<Error>,
}

impl Request<'_> {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "a number or a text, without & at each call"
    )]
    pub fn query(mut self, name: impl Into<Cow<'static, str>>, value: impl ToString) -> Self {
        self.query.push((name.into(), value.to_string()));
        self
    }

    /// Only for an app that takes its key nowhere else. A URL never appears in a message.
    pub fn secret_query(self, name: &'static str, value: &Secret) -> Self {
        self.query(name, value.expose())
    }

    pub fn secret_header(mut self, name: &str, value: &Secret) -> Self {
        match secret_header(name, value) {
            Ok((name, value)) => {
                self.headers.insert(name, value);
            }
            Err(error) => self.problem = Some(error),
        }
        self
    }

    pub fn json_body(mut self, body: &impl Serialize) -> Self {
        if let Ok(bytes) = serde_json::to_vec(body) {
            self.body(bytes, "application/json")
        } else {
            self.problem = Some(Error::internal("The request can't be written as JSON"));
            self
        }
    }

    pub fn form_body(self, fields: &[(&str, &str)]) -> Self {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(fields)
            .finish();
        self.body(body.into_bytes(), "application/x-www-form-urlencoded")
    }

    pub fn body(mut self, body: Vec<u8>, content_type: &'static str) -> Self {
        self.body = Some(body);
        self.headers
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
        self
    }

    /// Status codes that the caller reads itself. The others above 299 are errors.
    pub fn accept_status(mut self, codes: &[u16]) -> Self {
        self.accepted.extend_from_slice(codes);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn body_limit(mut self, bytes: u64) -> Self {
        self.body_limit = bytes;
        self
    }

    /// For a write: the command that shows whether it happened.
    pub fn state_command(mut self, command: impl Into<Cow<'static, str>>) -> Self {
        self.state_command = command.into();
        self
    }

    /// Sends the request and reads the whole answer.
    pub fn send(self) -> Result<Response> {
        self.attempt(|request, head| {
            let mut bytes = Vec::new();
            let mut stream = request.body_stream(head);
            stream
                .read_to_end(&mut bytes)
                .map_err(|_| stream.failure())?;
            Ok(Response {
                name: request.client.name.clone(),
                status: stream.status,
                headers: stream.headers,
                body: bytes,
            })
        })
    }

    /// Sends the request and reads the answer as JSON.
    pub fn json<T: DeserializeOwned>(self) -> Result<T> {
        self.send()?.json()
    }

    /// Sends the request and gives the body as it arrives. The limits of time and size still hold.
    pub fn stream(self) -> Result<BodyStream> {
        self.attempt(|request, head| Ok(request.body_stream(head)))
    }

    fn body_stream(&self, head: Head) -> BodyStream {
        BodyStream {
            status: head.status,
            headers: head.headers,
            reader: Box::new(head.body.into_with_config().limit(self.body_limit).reader()),
            context: self.context(),
            failure: None,
        }
    }

    fn context(&self) -> FailureContext {
        FailureContext {
            name: self.client.name.clone(),
            origin: self.client.origin(),
            is_mdns: self
                .client
                .base
                .host_str()
                .is_some_and(|host| host.rsplit('.').next() == Some("local")),
            access: self.access,
            timeout: self.timeout,
            body_limit: self.body_limit,
            state_command: self.state_command.clone(),
        }
    }

    fn attempt<T>(
        mut self,
        read: impl Fn(&Self, Head) -> std::result::Result<T, Failure>,
    ) -> Result<T> {
        if let Some(problem) = self.problem.take() {
            return Err(problem);
        }
        let url = build_url(&self.client.base, &self.path, &self.query)?;
        let mut delays = RETRY_DELAYS.iter();
        loop {
            let failure = match self.once(&url).and_then(|head| read(&self, head)) {
                Ok(value) => return Ok(value),
                Err(failure) => failure,
            };
            let may_retry =
                failure.is_transient && self.access == Access::Read && self.client.retry_reads;
            match delays.next() {
                Some(delay) if may_retry => thread::sleep(*delay),
                _ => return Err(failure.error),
            }
        }
    }

    fn once(&self, url: &Url) -> std::result::Result<Head, Failure> {
        SENT.set(false);
        let response = self
            .call(url)
            .map_err(|error| self.context().failure(&error, SENT.get()))?;
        let (parts, body) = response.into_parts();
        let head = Head {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body,
        };
        if parts.status.is_success() || self.accepted.contains(&head.status) {
            Ok(head)
        } else {
            Err(self.status_failure(parts.status, head))
        }
    }

    fn call(&self, url: &Url) -> std::result::Result<ureq::http::Response<Body>, ureq::Error> {
        let agent = &self.client.agent;
        let url = url.as_str();
        let with_body = match self.method {
            Method::POST => Some(agent.post(url)),
            Method::PUT => Some(agent.put(url)),
            Method::PATCH => Some(agent.patch(url)),
            _ => None,
        };
        let without_body = match self.method {
            Method::DELETE => agent.delete(url),
            Method::HEAD => agent.head(url),
            _ => agent.get(url),
        };
        match (with_body, &self.body) {
            (Some(request), Some(body)) => self.prepare(request).send(body),
            (Some(request), None) => self.prepare(request).send_empty(),
            // Radarr and Sonarr delete several items with a body.
            (None, Some(body)) => self.prepare(without_body.force_send_body()).send(body),
            (None, None) => self.prepare(without_body).call(),
        }
    }

    fn prepare<B>(&self, mut request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        if let Some(headers) = request.headers_mut() {
            headers.extend(self.headers.clone());
        }
        request.config().timeout_global(Some(self.timeout)).build()
    }

    fn status_failure(&self, status: StatusCode, head: Head) -> Failure {
        let name = &self.client.name;
        let code = status.as_u16();
        if status.is_redirection() {
            return Failure::fatal(self.redirect_error(&head.headers));
        }
        if matches!(code, 502..=504) {
            return Failure {
                error: match self.access {
                    Access::Write => self.context().unknown_outcome(&format!("HTTP {code}")),
                    Access::Read => Error::new(
                        ErrorKind::Unreachable,
                        format!("{name} is not available (HTTP {code})"),
                    ),
                },
                is_transient: true,
            };
        }
        let mut body = Vec::new();
        // The status is the answer. The words of the app only make it clearer.
        let _ = head
            .body
            .into_reader()
            .take(ERROR_BODY_LIMIT)
            .read_to_end(&mut body);
        let words = refusal(&body)
            .map(|words| format!(": {words}"))
            .unwrap_or_default();
        let error = match code {
            400 | 422 => Error::new(ErrorKind::Rejected, format!("{name} refused the request{words}")),
            401 | 403 => Error::new(
                ErrorKind::Auth,
                format!("{name} rejected the credential (HTTP {code})"),
            )
            .with_hint("Check the key or login in the app, then store it again: mediactl secret set <service>.<field>"),
            404 => Error::new(
                ErrorKind::NotFound,
                format!("{name} has no such path or item (HTTP 404)"),
            ),
            409 => Error::new(ErrorKind::Conflict, format!("{name} reports a conflict{words}")),
            429 => Error::new(
                ErrorKind::Unreachable,
                format!("{name} gets too many requests (HTTP 429)"),
            ),
            _ => Error::new(ErrorKind::BadResponse, format!("{name} failed (HTTP {code}){words}")),
        };
        Failure::fatal(error)
    }

    fn redirect_error(&self, headers: &HeaderMap) -> Error {
        let name = &self.client.name;
        let target = headers
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| self.client.base.join(location).ok());
        // Without the query, because some apps copy the key into it.
        let (shown, path) = target.map_or(("another address".to_owned(), String::new()), |url| {
            let shown = format!("{}{}", url.origin().ascii_serialization(), url.path());
            (shown, url.path().to_ascii_lowercase())
        });
        let is_login = ["login", "signin", "sign-in", "sso", "/auth"]
            .iter()
            .any(|word| path.contains(word));
        if is_login {
            Error::new(
                ErrorKind::Auth,
                format!("{name} sent a login page ({shown})"),
            )
            .with_hint(
                "The credential is missing or wrong, or a login proxy protects this address.",
            )
        } else {
            Error::new(
                ErrorKind::BadResponse,
                format!("{name} redirected to {shown}"),
            )
            .with_hint("Set the final address as the url of the service.")
        }
    }
}

struct Head {
    status: u16,
    headers: HeaderMap,
    body: Body,
}

struct Failure {
    error: Error,
    /// A read can be tried again.
    is_transient: bool,
}

impl Failure {
    fn fatal(error: Error) -> Self {
        Self {
            error,
            is_transient: false,
        }
    }
}

/// What a message about a failed request needs. A body can fail after its request is gone.
struct FailureContext {
    name: Arc<str>,
    origin: String,
    is_mdns: bool,
    access: Access,
    timeout: Duration,
    body_limit: u64,
    state_command: Cow<'static, str>,
}

impl FailureContext {
    /// `sent`: bytes of the request left this machine, so a write may have happened.
    fn failure(&self, error: &ureq::Error, sent: bool) -> Failure {
        let name = &self.name;
        if let ureq::Error::BodyExceedsLimit(_) = error {
            return Failure::fatal(Error::new(
                ErrorKind::BadResponse,
                format!(
                    "The answer of {name} is larger than {} MiB",
                    self.body_limit >> 20
                ),
            ));
        }
        if sent && self.access == Access::Write {
            let reason = match error {
                ureq::Error::Timeout(_) => format!("no answer within {}", self.shown_timeout()),
                _ => "the connection ended without an answer".to_owned(),
            };
            return Failure::fatal(self.unknown_outcome(&reason));
        }
        match error {
            ureq::Error::Timeout(_) => Failure::fatal(Error::new(
                ErrorKind::Timeout,
                format!(
                    "{name} did not answer within {} ({})",
                    self.shown_timeout(),
                    self.origin
                ),
            )),
            ureq::Error::Rustls(error) => Failure::fatal(self.tls_error(error)),
            ureq::Error::Io(error) => match tls_cause(error) {
                Some(cause) => Failure::fatal(self.tls_error(cause)),
                None => self.connection_failure(error),
            },
            ureq::Error::HostNotFound => Failure::fatal(self.unknown_host()),
            ureq::Error::ConnectProxyFailed(_) => Failure::fatal(Error::new(
                ErrorKind::Unreachable,
                format!("The proxy of {name} did not connect to it"),
            )),
            _ => Failure::fatal(Error::new(
                ErrorKind::BadResponse,
                format!("{name} did not answer with valid HTTP ({})", self.origin),
            )),
        }
    }

    fn connection_failure(&self, error: &io::Error) -> Failure {
        let is_transient = matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof
        );
        // A failed lookup has no code of the operating system, and no kind that can be matched.
        if !is_transient && error.raw_os_error().is_none() {
            return Failure::fatal(self.unknown_host());
        }
        Failure {
            error: Error::new(
                ErrorKind::Unreachable,
                format!(
                    "Cannot connect to {} at {}: {}",
                    self.name,
                    self.origin,
                    error.kind()
                ),
            )
            .with_hint(
                "Check the url, and that the app is running and reachable from this machine.",
            ),
            is_transient,
        }
    }

    fn unknown_host(&self) -> Error {
        Error::new(
            ErrorKind::Unreachable,
            format!("Cannot find the host of {} ({})", self.name, self.origin),
        )
        .with_hint(if self.is_mdns {
            "The Linux build of mediactl can't look up .local names. Use the IP address in the url."
        } else {
            "Check the host name in the url."
        })
    }

    fn tls_error(&self, error: &rustls::Error) -> Error {
        use rustls::CertificateError::{NotValidForName, NotValidForNameContext, UnknownIssuer};
        let problem = match error {
            rustls::Error::InvalidCertificate(NotValidForName | NotValidForNameContext { .. }) => {
                "is for another name"
            }
            rustls::Error::InvalidCertificate(UnknownIssuer) => "is not trusted",
            rustls::Error::InvalidCertificate(_) => "is not valid",
            _ => {
                return Error::new(
                    ErrorKind::BadResponse,
                    format!("{} did not answer with TLS ({})", self.name, self.origin),
                )
                .with_hint("If the app has no HTTPS on this port, use http:// in the url.");
            }
        };
        Error::new(
            ErrorKind::Tls,
            format!(
                "The certificate of {} {problem} ({})",
                self.name, self.origin
            ),
        )
        .with_hint("For a private certificate authority, set ca_file in the config.")
    }

    fn unknown_outcome(&self, reason: &str) -> Error {
        Error::new(
            ErrorKind::UnknownOutcome,
            format!(
                "A change was sent to {}, but the result is not known: {reason}",
                self.name
            ),
        )
        .with_hint(format!("Look before you try again: {}", self.state_command))
    }

    fn shown_timeout(&self) -> String {
        format!("{} s", self.timeout.as_secs_f64())
    }
}

fn tls_cause(error: &io::Error) -> Option<&rustls::Error> {
    error.get_ref()?.downcast_ref()
}

pub struct Response {
    name: Arc<str>,
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Response {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }

    /// When the app answered, by its own clock.
    #[must_use]
    pub fn date(&self) -> Option<Timestamp> {
        let date = self.header("date")?;
        jiff::fmt::rfc2822::DateTimeParser::new()
            .parse_timestamp(date)
            .ok()
    }

    #[must_use]
    pub fn text(&self) -> Cow<'_, str> {
        String::from_utf8_lossy(&self.body)
    }

    /// For an answer that is not JSON, where a login page of a proxy would else pass for the real one.
    pub fn reject_web_page(&self, expected: &str) -> Result<()> {
        if is_web_page(&self.body) {
            return Err(self.web_page_error(expected));
        }
        Ok(())
    }

    fn web_page_error(&self, expected: &str) -> Error {
        Error::new(
            ErrorKind::BadResponse,
            format!("{} answered with a web page instead of {expected}", self.name),
        )
        .with_hint(
            "The url may point at a login page or a proxy. Use the direct address of the app, or set headers for the proxy.",
        )
    }

    pub fn json<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).map_err(|error| {
            let name = &self.name;
            let bad = |text: String| Error::new(ErrorKind::BadResponse, text);
            // The parser's own message could repeat a value from the answer.
            if error.is_data() {
                bad(format!("{name} answered with JSON that mediactl does not understand"))
                    .with_hint("Check that the url belongs to this app. The version of the app may not be supported.")
            } else if is_web_page(&self.body) {
                self.web_page_error("JSON")
            } else {
                bad(format!("{name} answered with something that is not JSON"))
                    .with_hint("Check that the url and its path belong to this app.")
            }
        })
    }
}

/// The body of an answer as it arrives. After a read error, `failure` has the reason.
pub struct BodyStream {
    pub status: u16,
    pub headers: HeaderMap,
    reader: Box<dyn Read + Send>,
    context: FailureContext,
    failure: Option<ureq::Error>,
}

impl Read for BodyStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buffer).map_err(|error| {
            let kind = error.kind();
            self.failure = Some(error.into());
            kind.into()
        })
    }
}

impl BodyStream {
    /// The error behind the last failed `read`.
    #[must_use]
    pub fn error(&self) -> Error {
        self.failure().error
    }

    fn failure(&self) -> Failure {
        match &self.failure {
            Some(error) => self.context.failure(error, true),
            None => Failure::fatal(Error::internal("the answer has no error")),
        }
    }
}

fn is_web_page(body: &[u8]) -> bool {
    let start = String::from_utf8_lossy(&body[..body.len().min(200)])
        .trim_start()
        .to_ascii_lowercase();
    start.starts_with("<!doctype html") || start.starts_with("<html")
}

/// The app's own explanation of a refusal, from the forms that these apps use.
fn refusal(body: &[u8]) -> Option<String> {
    fn text(value: &Value) -> Vec<String> {
        match value {
            Value::String(text) => vec![text.clone()],
            // Radarr and Sonarr: a list of validation failures.
            Value::Array(items) => items.iter().flat_map(text).collect(),
            Value::Object(fields) => [
                "errorMessage",
                "message",
                "error",
                "errors",
                "title",
                "description",
            ]
            .iter()
            .find_map(|key| fields.get(*key).filter(|value| !value.is_null()))
            .map_or_else(
                || {
                    fields
                        .values()
                        .filter(|value| value.is_array())
                        .flat_map(text)
                        .collect()
                },
                text,
            ),
            _ => Vec::new(),
        }
    }
    let words = match serde_json::from_slice::<Value>(body) {
        Ok(value) => text(&value).join("; "),
        Err(_) if is_web_page(body) => return None,
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    };
    Some(output::app_words(&words)).filter(|words| !words.is_empty())
}

fn secret_header(name: &str, value: &Secret) -> Result<(HeaderName, HeaderValue)> {
    let problem = || {
        Error::not_configured(format!(
            "The value for the header {name} has a character that is not allowed"
        ))
    };
    let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| problem())?;
    let mut value = HeaderValue::from_str(value.expose())
        .or_else(|_| HeaderValue::from_bytes(value.expose().as_bytes()))
        .map_err(|_| problem())?;
    value.set_sensitive(true);
    Ok((name, value))
}

/// Joins a path to the service address. The result is always below that address.
pub fn build_url(base: &Url, path: &str, query: &[(Cow<'static, str>, String)]) -> Result<Url> {
    let (path, raw_query) = match path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path, None),
    };
    check_path(path)?;
    let prefix = base.path().trim_end_matches('/');
    let relative = path.trim_start_matches('/');
    let mut url = base.clone();
    // An empty path is the service address itself. A slash at the end would break an RPC address.
    if !relative.is_empty() || prefix.is_empty() {
        url.set_path(&format!("{prefix}/{relative}"));
    }
    url.set_query(raw_query.filter(|query| !query.is_empty()));
    if !query.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(name, value)| (name.as_ref(), value)));
    }
    let is_below = url.path() == prefix || url.path().starts_with(&format!("{prefix}/"));
    if url.origin() != base.origin() || !is_below {
        return Err(outside());
    }
    Ok(url)
}

/// Refuses a path that names another server or a directory above, also in encoded form.
pub fn check_path(path: &str) -> Result<()> {
    // A scheme starts with a letter. Paths of Plex start with a colon, for example `:/prefs`.
    let has_scheme = path.starts_with(|first: char| first.is_ascii_alphabetic())
        && path
            .split(['/', '?'])
            .next()
            .is_some_and(|first| first.contains(':'));
    if has_scheme || path.starts_with("//") {
        return Err(outside());
    }
    // The app decodes the path too, so the decoded form counts. Twice, for a proxy that decodes it first.
    let mut decoded = path.as_bytes().to_vec();
    for _ in 0..3 {
        if decoded
            .iter()
            .any(|byte| *byte == b'\\' || byte.is_ascii_control())
        {
            return Err(outside());
        }
        if decoded
            .split(|byte| *byte == b'/')
            .any(|part| part == b"..")
        {
            return Err(outside());
        }
        decoded = percent_decode(&decoded);
    }
    Ok(())
}

fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let digit = |byte: Option<&u8>| byte.and_then(|byte| char::from(*byte).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut position = 0;
    while position < bytes.len() {
        if bytes[position] == b'%'
            && let (Some(high), Some(low)) = (
                digit(bytes.get(position + 1)),
                digit(bytes.get(position + 2)),
            )
            && let Ok(byte) = u8::try_from(high * 16 + low)
        {
            out.push(byte);
            position += 3;
        } else {
            out.push(bytes[position]);
            position += 1;
        }
    }
    out
}

fn outside() -> Error {
    Error::usage("The path must stay below the address of the service")
        .with_hint("Example: mediactl api radarr system/status")
}

thread_local! {
    /// Whether the current request left this machine. ureq sends a request on the thread that calls it.
    static SENT: Cell<bool> = const { Cell::new(false) };
}

/// The last connector, so it sees the request itself and not the TLS or proxy handshake before it.
#[derive(Debug)]
struct SentTracker;

impl<In: Transport> Connector<In> for SentTracker {
    type Out = TrackedTransport<In>;

    fn connect(
        &self,
        _details: &ConnectionDetails<'_>,
        chained: Option<In>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        SENT.set(false);
        Ok(chained.map(TrackedTransport))
    }
}

#[derive(Debug)]
struct TrackedTransport<T>(T);

impl<T: Transport> Transport for TrackedTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: NextTimeout,
    ) -> std::result::Result<(), ureq::Error> {
        SENT.set(true);
        self.0.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        self.0.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn joined(base: &str, path: &str) -> Result<String> {
        build_url(&Url::parse(base).unwrap(), path, &[]).map(|url| url.to_string())
    }

    #[test]
    fn a_path_is_below_the_address() {
        for (base, path, expected) in [
            (
                "http://h:1/radarr",
                "/api/v3/x?a=1&b=%20",
                "http://h:1/radarr/api/v3/x?a=1&b=%20",
            ),
            ("http://h:1/radarr", "api", "http://h:1/radarr/api"),
            (
                "http://h:9091/transmission/rpc",
                "",
                "http://h:9091/transmission/rpc",
            ),
            ("http://h:1", "", "http://h:1/"),
            ("http://h:1", "a b#c", "http://h:1/a%20b%23c"),
            (
                "http://h:1",
                "x?u=http://e/../y",
                "http://h:1/x?u=http://e/../y",
            ),
            ("http://[2001:db8::1]:1", "x", "http://[2001:db8::1]:1/x"),
            ("http://h:1", ":/prefs", "http://h:1/:/prefs"),
            (
                "http://h:1/plex",
                "/:/prefs?a=b:c",
                "http://h:1/plex/:/prefs?a=b:c",
            ),
            (
                "http://h:1",
                "://evil.example/x",
                "http://h:1/://evil.example/x",
            ),
        ] {
            assert_eq!(joined(base, path).unwrap(), expected);
        }
    }

    #[test]
    fn a_path_that_leaves_the_address_is_a_usage_error() {
        for path in [
            "http://evil.example/",
            "HTTP:evil",
            "//evil.example/x",
            "\\\\evil\\x",
            "/\\evil",
            "../../admin",
            "a/../../b",
            "%2e%2e/admin",
            ".%2E/admin",
            "%252e%252e/admin",
            "..%2fadmin",
            "a%5c..%5cb",
            ".\t./x",
            "x\n",
            "%0d%0aX: y",
        ] {
            assert_eq!(
                joined("http://h:1/radarr", path).unwrap_err().kind,
                ErrorKind::Usage,
                "{path}"
            );
        }
    }

    #[test]
    fn a_segment_is_one_segment() {
        assert_eq!(segment("a/b?c#d é"), "a%2Fb%3Fc%23d%20%C3%A9");
        assert!(joined("http://h", &segment("..")).is_err());
    }

    #[test]
    fn the_words_of_an_app_are_found() {
        for (body, expected) in [
            (
                r#"[{"propertyName":"Path","errorMessage":"Folder is missing"},{"errorMessage":"Two"}]"#,
                Some("Folder is missing; Two"),
            ),
            (
                r#"{"message":"Bad profile","content":"x"}"#,
                Some("Bad profile"),
            ),
            (
                r#"{"title":null,"errors":{"id":["Not a number"]}}"#,
                Some("Not a number"),
            ),
            ("plain\n text", Some("plain text")),
            ("<!DOCTYPE html><p>x", None),
            ("", None),
            ("{}", None),
        ] {
            assert_eq!(refusal(body.as_bytes()).as_deref(), expected, "{body}");
        }
    }

    proptest! {
        #[test]
        fn no_path_leaves_the_origin(path in r"[a-z./\\%:?#@25eEfF \t]{0,24}", query in ".{0,10}") {
            for base in ["http://h:1/radarr", "https://h"] {
                let base = Url::parse(base).unwrap();
                if let Ok(url) = build_url(&base, &path, &[("q".into(), query.clone())]) {
                    prop_assert_eq!(url.origin(), base.origin());
                    prop_assert!(url.path().starts_with(base.path()), "{}", url);
                    prop_assert!(url.username().is_empty() && url.password().is_none());
                }
            }
        }

        #[test]
        fn words_never_panic(body in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = refusal(&body);
            let _ = is_web_page(&body);
        }
    }
}
