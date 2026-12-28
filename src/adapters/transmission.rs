//! Transmission speaks two protocols. Version 4.1 (RPC 6) uses JSON-RPC 2.0 with `snake_case`. Older ones use a protocol
//! of their own with `kebab-case` methods and mostly `camelCase` fields.

pub mod torrents;

use std::cell::RefCell;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Map, Value, json};

use super::{Adapter, Fingerprint, RawAnswer, RawCall, Report, facts, is_session_token};
use crate::core::app::{App, Field};
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{HttpClient, Method, Request, Response};
use crate::core::output::app_words;
use crate::core::runtime::Runtime;
use crate::core::secret::Secret;

const SESSION_HEADER: &str = "X-Transmission-Session-Id";
const PATH_HINT: &str =
    "The url must end with the RPC path, for example http://192.0.2.10:9091/transmission/rpc";

pub struct Transmission;

pub struct TransmissionClient {
    http: HttpClient,
    session: RefCell<Option<Session>>,
}

#[derive(Clone)]
struct Session {
    /// `None` when the server asks for no session ID.
    id: Option<Secret>,
    is_json_rpc: bool,
}

impl TransmissionClient {
    /// Finds out which protocol the server speaks, before anything else is sent.
    pub fn connect(runtime: &Runtime, service: &Service) -> Result<Self> {
        let mut http = runtime.http(service)?;
        let user = runtime.secret(service, Field::Username)?;
        let password = runtime.secret(service, Field::Password)?;
        if user.is_some() || password.is_some() {
            let part =
                |secret: &Option<Secret>| secret.as_ref().map_or("", Secret::expose).to_owned();
            let login = Secret::new(
                &format!("{}:{}", part(&user), part(&password)),
                &runtime.redactor,
            );
            let basic = Secret::new(&STANDARD.encode(login.expose()), &runtime.redactor);
            let header = Secret::new(&format!("Basic {}", basic.expose()), &runtime.redactor);
            http = http.with_secret_header("Authorization", &header)?;
        }
        // 405: a server without session IDs refuses the GET itself.
        let answer = http
            .read("")
            .accept_status(&[405, 409])
            .send()
            .map_err(explain_path)?;
        let session = Session::from_response(&answer, runtime, http.name())?;
        Ok(Self {
            http,
            session: RefCell::new(Some(session)),
        })
    }

    /// Calls a method that changes nothing. Both spellings of the name work.
    pub fn read(
        &self,
        runtime: &Runtime,
        method: &str,
        arguments: &Value,
    ) -> Result<Map<String, Value>> {
        self.call(runtime, method, arguments, &|| {
            self.http.read_with(Method::POST, "")
        })
    }

    pub fn write(
        &self,
        runtime: &Runtime,
        method: &str,
        arguments: &Value,
    ) -> Result<Map<String, Value>> {
        self.call(runtime, method, arguments, &|| {
            self.http.write(Method::POST, "")
        })
    }

    /// Whether the fields have `snake_case` names.
    pub fn is_json_rpc(&self) -> bool {
        self.session
            .borrow()
            .as_ref()
            .is_some_and(|session| session.is_json_rpc)
    }

    fn call<'c>(
        &'c self,
        runtime: &Runtime,
        method: &str,
        arguments: &Value,
        request: &dyn Fn() -> Request<'c>,
    ) -> Result<Map<String, Value>> {
        // A session ID can expire. The server then refuses the call with a new one, so it did not happen yet.
        for _ in 0..2 {
            let session = self.session.borrow().clone();
            let is_json_rpc = self.is_json_rpc();
            let body = if is_json_rpc {
                json!({ "jsonrpc": "2.0", "id": 1, "method": method.replace('-', "_"), "params": arguments })
            } else {
                json!({ "method": method.replace('_', "-"), "arguments": arguments })
            };
            let mut request = request().json_body(&body).accept_status(&[409]);
            if let Some(id) = session.and_then(|session| session.id) {
                request = request.secret_header(SESSION_HEADER, &id);
            }
            let answer = request.send()?;
            if answer.status != 409 {
                return self.read_answer(&answer);
            }
            let renewed = Session::from_response(&answer, runtime, self.http.name())?;
            self.session.replace(Some(renewed));
        }
        Err(Error::new(
            ErrorKind::BadResponse,
            format!("{} does not accept its own session ID", self.http.name()),
        ))
    }

    fn read_answer(&self, answer: &Response) -> Result<Map<String, Value>> {
        let name = self.http.name();
        let mut fields: Map<String, Value> = answer.json().map_err(explain_path)?;
        if let Some(error) = fields.get("error").filter(|error| !error.is_null()) {
            let words = error["message"].as_str().unwrap_or("RPC error");
            // JSON-RPC: -32603 is an error inside the server, the others are about the request.
            let kind = match error["code"].as_i64() {
                Some(-32603) | None => ErrorKind::BadResponse,
                Some(_) => ErrorKind::Rejected,
            };
            return Err(Error::new(kind, format!("{name}: {}", app_words(words))));
        }
        let content = match fields.remove("result") {
            Some(Value::String(text)) if text == "success" => fields.remove("arguments"),
            Some(Value::String(words)) => {
                let words = app_words(&words);
                return Err(Error::new(ErrorKind::Rejected, format!("{name}: {words}")));
            }
            Some(result) => Some(result),
            None => {
                return Err(Error::new(
                    ErrorKind::BadResponse,
                    format!("{name} gave an answer that is not from Transmission"),
                )
                .with_hint(PATH_HINT));
            }
        };
        match content {
            Some(Value::Object(fields)) => Ok(fields),
            Some(Value::Null) | None => Ok(Map::new()),
            Some(_) => Err(Error::new(
                ErrorKind::BadResponse,
                format!("{name} gave an RPC answer that mediactl does not understand"),
            )),
        }
    }
}

impl Session {
    fn from_response(answer: &Response, runtime: &Runtime, name: &str) -> Result<Self> {
        let id = answer.header(SESSION_HEADER);
        if id.is_some_and(|id| !is_session_token(id)) {
            return Err(Error::new(
                ErrorKind::BadResponse,
                format!("{name} gave a session ID that is not valid"),
            )
            .with_hint(PATH_HINT));
        }
        let version = answer
            .header("X-Transmission-Rpc-Version")
            .unwrap_or_default();
        let major: u32 = version
            .split('.')
            .next()
            .and_then(|part| part.parse().ok())
            .unwrap_or(0);
        Ok(Self {
            id: id.map(|id| Secret::new(id, &runtime.redactor)),
            is_json_rpc: major >= 6,
        })
    }
}

fn explain_path(error: Error) -> Error {
    if matches!(error.kind, ErrorKind::BadResponse | ErrorKind::NotFound) {
        error.with_hint(PATH_HINT)
    } else {
        error
    }
}

/// `rate_download` is `rateDownload`.
fn camel_case(name: &str) -> String {
    let mut words = name.split('_');
    let first = words.next().unwrap_or_default().to_owned();
    words.fold(first, |mut out, word| {
        let mut characters = word.chars();
        out.extend(characters.next().map(|first| first.to_ascii_uppercase()));
        out.push_str(characters.as_str());
        out
    })
}

/// Reads a field by its new name, `active_torrent_count`, in an answer of either protocol.
pub fn field<'v>(fields: &'v Map<String, Value>, name: &str) -> Option<&'v Value> {
    fields
        .get(name)
        .or_else(|| fields.get(&camel_case(name)))
        .or_else(|| fields.get(&name.replace('_', "-")))
}

fn version(client: &TransmissionClient, runtime: &Runtime) -> Result<Option<String>> {
    let session = client.read(runtime, "session_get", &json!({ "fields": ["version"] }))?;
    let text = field(&session, "version").and_then(Value::as_str);
    // "4.0.6 (38c164933e)"
    Ok(text
        .and_then(|text| text.split_whitespace().next())
        .map(str::to_owned))
}

impl Adapter for Transmission {
    fn app(&self) -> App {
        App::Transmission
    }

    fn port(&self) -> u16 {
        9091
    }

    fn path(&self) -> &'static str {
        "/transmission/rpc"
    }

    fn images(&self) -> &'static [&'static str] {
        &["transmission", "transmission-openvpn"]
    }

    fn has_api_logs(&self) -> bool {
        false
    }

    fn oldest_supported(&self) -> &'static str {
        "3.0"
    }

    fn fingerprint(&self, http: &HttpClient) -> Result<Option<Fingerprint>> {
        let answer = http.read("").accept_status(&[401, 405, 409]).send()?;
        let named = ["server", "www-authenticate"].iter().any(|name| {
            answer
                .header(name)
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains("transmission")
        });
        let known = named || answer.header(SESSION_HEADER).is_some();
        Ok(known.then_some(Fingerprint {
            version: None,
            needs_login: answer.status == 401,
        }))
    }

    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>> {
        version(&TransmissionClient::connect(runtime, service)?, runtime)
    }

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report> {
        let client = TransmissionClient::connect(runtime, service)?;
        let version = version(&client, runtime)?;
        let stats = client.read(runtime, "session_stats", &json!({}))?;
        let number = |name: &str| json!(field(&stats, name).and_then(Value::as_u64));
        Ok(Report {
            version,
            facts: facts([
                ("active", number("active_torrent_count")),
                ("torrents", number("torrent_count")),
                ("down_bytes_per_second", number("download_speed")),
                ("up_bytes_per_second", number("upload_speed")),
            ]),
            warnings: Vec::new(),
        })
    }

    /// The path is the RPC method, and the body holds its arguments.
    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer> {
        if call.method.is_some() {
            return Err(
                Error::usage("Transmission has RPC methods and no HTTP methods").with_hint(
                    "Leave out --method. Example: mediactl api transmission session_stats",
                ),
            );
        }
        let arguments = call.body.unwrap_or_else(|| json!({}));
        if !arguments.is_object() {
            return Err(Error::usage(
                "The arguments of an RPC method must be a JSON object",
            ));
        }
        let client = TransmissionClient::connect(runtime, service)?;
        let answer = client.write(runtime, call.path.trim_start_matches('/'), &arguments)?;
        Ok(RawAnswer {
            content_type: Some("application/json".into()),
            body: Value::Object(answer).to_string().into_bytes(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_field_is_found_in_each_spelling() {
        for name in [
            "active_torrent_count",
            "activeTorrentCount",
            "active-torrent-count",
        ] {
            let fields = Map::from_iter([(name.to_owned(), json!(2))]);
            assert_eq!(field(&fields, "active_torrent_count"), Some(&json!(2)));
        }
        assert_eq!(field(&Map::new(), "x"), None);
    }
}
