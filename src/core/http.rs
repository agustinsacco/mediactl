//! The only place that builds an HTTP client.
//!
//! A request stays on the configured origin and below its path prefix, follows no redirect, uses no proxy from the
//! environment, and has a time limit and a size limit. The adapter says whether it is a read or a write.

mod address;
mod failure;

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

pub use self::address::{build_url, check_path, segment};
use self::failure::{Failure, FailureContext};
use super::error::{Error, ErrorKind, Result};
use super::output;
use super::redact::Redactor;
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
    /// Hides secrets in the words of the app before they are cut.
    pub redactor: Redactor,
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
    redactor: Redactor,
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
            redactor: settings.redactor,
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

    /// For the words of the app, which can repeat a secret.
    #[must_use]
    pub fn redactor(&self) -> &Redactor {
        &self.redactor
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
            retry_reads: self.retry_reads,
            body_limit: DEFAULT_BODY_LIMIT,
            state_command: None,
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
    retry_reads: bool,
    body_limit: u64,
    state_command: Option<Cow<'static, str>>,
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

    /// For a read that must end within its timeout. Each retry would start the time again.
    pub fn without_retries(mut self) -> Self {
        self.retry_reads = false;
        self
    }

    pub fn body_limit(mut self, bytes: u64) -> Self {
        self.body_limit = bytes;
        self
    }

    /// For a write: the command that shows whether it happened. Without one, the hint sends the user to the app.
    pub fn state_command(mut self, command: impl Into<Cow<'static, str>>) -> Self {
        self.state_command = Some(command.into());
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
            host: self.client.base.host_str().map(str::to_owned),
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
            let may_retry = failure.is_transient && self.access == Access::Read && self.retry_reads;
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
        let words = refusal(&body, &self.client.redactor)
            .map(|words| format!(": {words}"))
            .unwrap_or_default();
        let error = match code {
            400 | 422 => Error::new(ErrorKind::Rejected, format!("{name} refused the request{words}")),
            401 | 403 => Error::new(
                ErrorKind::Auth,
                format!("{name} rejected the credential (HTTP {code})"),
            )
            .with_hint(format!(
                "Check the key or login in the app, then store it again: mediactl secret set {name}.<field>. `mediactl secret list` shows the fields"
            )),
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
fn refusal(body: &[u8], redactor: &Redactor) -> Option<String> {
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
    Some(output::app_words(&words, redactor)).filter(|words| !words.is_empty())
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
            assert_eq!(
                refusal(body.as_bytes(), &Redactor::new()).as_deref(),
                expected,
                "{body}"
            );
        }
    }

    proptest! {
        #[test]
        fn words_never_panic(body in proptest::collection::vec(any::<u8>(), 0..200)) {
            let _ = refusal(&body, &Redactor::new());
            let _ = is_web_page(&body);
        }
    }
}
