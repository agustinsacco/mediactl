//! A fake app on `std::net`. It records every request exactly as it came in, and can answer in every wrong way.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{BufRead as _, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    /// The path and the query, as they were sent.
    pub target: String,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Seen {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap()
    }

    pub fn query(&self, name: &str) -> Option<String> {
        let (_, query) = self.target.split_once('?')?;
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(key, _)| key == name)?;
        Some(&found.1)
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).expect("the request body is JSON")
    }

    /// `POST /api/v3/command {"name":"RssSync"}`, for exact comparison.
    pub fn line(&self) -> String {
        let body = String::from_utf8_lossy(&self.body);
        format!("{} {} {body}", self.method, self.target)
            .trim_end()
            .to_owned()
    }
}

#[derive(Debug, Clone)]
pub enum Reply {
    Answer {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// These exact bytes instead of an HTTP answer. Empty: the connection closes without a word.
    Raw(Vec<u8>),
    /// Waits, then goes on. Longer than the time limit of the client is a slow app.
    Slow(Duration, Box<Reply>),
}

impl Reply {
    pub fn text(status: u16, body: &str) -> Self {
        Self::Answer {
            status,
            headers: vec![("Content-Type".into(), "text/plain".into())],
            body: body.into(),
        }
    }

    pub fn json(body: &Value) -> Self {
        Self::text(200, &body.to_string()).header("Content-Type", "application/json")
    }

    pub fn html() -> Self {
        Self::text(200, "<!DOCTYPE html><html><title>Welcome</title></html>")
            .header("Content-Type", "text/html")
    }

    pub fn redirect(target: &str) -> Self {
        Self::text(302, "").header("Location", target)
    }

    pub fn dropped() -> Self {
        Self::Raw(Vec::new())
    }

    pub fn slow() -> Self {
        Self::Slow(Duration::from_secs(3), Box::new(Self::dropped()))
    }

    pub fn status(mut self, code: u16) -> Self {
        if let Self::Answer { status, .. } = &mut self {
            *status = code;
        }
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let Self::Answer { headers, .. } = &mut self {
            headers.retain(|(key, _)| key != name || name == "Set-Cookie");
            headers.push((name.into(), value.into()));
        }
        self
    }

    fn write(&self, stream: &mut dyn Write) {
        match self {
            Self::Raw(bytes) => {
                let _ = stream.write_all(bytes);
            }
            Self::Slow(wait, next) => {
                thread::sleep(*wait);
                next.write(stream);
            }
            Self::Answer {
                status,
                headers,
                body,
            } => {
                let mut head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    write!(head, "{name}: {value}\r\n").unwrap();
                }
                let _ = stream.write_all(format!("{head}\r\n").as_bytes());
                let _ = stream.write_all(body);
            }
        }
        let _ = stream.flush();
    }
}

type Handler = dyn Fn(&Seen) -> Reply + Send + Sync;

/// Where nothing listens. A port that was free a moment ago is no such place: the next fake can get it.
pub const CLOSED_ADDRESS: &str = "http://127.0.0.1:1";

pub struct FakeApp {
    /// `http://127.0.0.1:<port>`
    pub url: String,
    address: SocketAddr,
    shared: Arc<Shared>,
}

struct Shared {
    handler: Box<Handler>,
    seen: Mutex<Vec<Seen>>,
    connections: AtomicUsize,
    stopped: AtomicBool,
    tls: Option<Arc<ServerConfig>>,
}

impl FakeApp {
    pub fn start(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
        Self::listen(None, Box::new(handler))
    }

    /// Answers `METHOD /path` from a table, whatever the query is. Anything else is 404.
    pub fn routes(routes: Vec<(&str, Reply)>) -> Self {
        let routes: HashMap<String, Reply> = routes
            .into_iter()
            .map(|(route, reply)| (route.to_owned(), reply))
            .collect();
        Self::start(move |request| {
            let route = format!("{} {}", request.method, request.path());
            routes
                .get(&route)
                .cloned()
                .unwrap_or_else(|| Reply::text(404, ""))
        })
    }

    /// `certificate` is `server` (for 127.0.0.1 and localhost) or `other`, both from the test authority `ca.pem`.
    pub fn start_tls(
        certificate: &str,
        handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static,
    ) -> Self {
        let file = |extension: &str| {
            format!(
                "{}/tests/support/tls/{certificate}.{extension}",
                env!("CARGO_MANIFEST_DIR")
            )
        };
        let chain = vec![CertificateDer::from_pem_file(file("pem")).unwrap()];
        let key = PrivateKeyDer::from_pem_file(file("key")).unwrap();
        #[expect(deprecated, reason = "the program uses the same provider")]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        Self::listen(Some(Arc::new(config)), Box::new(handler))
    }

    fn listen(tls: Option<Arc<ServerConfig>>, handler: Box<Handler>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let scheme = if tls.is_some() { "https" } else { "http" };
        let shared = Arc::new(Shared {
            handler,
            seen: Mutex::default(),
            connections: AtomicUsize::new(0),
            stopped: AtomicBool::new(false),
            tls,
        });
        let server = Arc::clone(&shared);
        thread::spawn(move || {
            for stream in listener.incoming() {
                if server.stopped.load(Ordering::SeqCst) {
                    return;
                }
                let server = Arc::clone(&server);
                server.connections.fetch_add(1, Ordering::SeqCst);
                thread::spawn(move || server.serve(stream.unwrap()));
            }
        });
        Self {
            url: format!("{scheme}://{address}"),
            address,
            shared,
        }
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.shared.seen.lock().unwrap().clone()
    }

    /// Every request as `METHOD target body`.
    pub fn lines(&self) -> Vec<String> {
        self.seen().iter().map(Seen::line).collect()
    }

    /// Also counts a connection that sent nothing.
    pub fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::SeqCst)
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }
}

impl Drop for FakeApp {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        // Wakes the accept loop, so the port is closed.
        let _ = TcpStream::connect(self.address);
    }
}

impl Shared {
    fn serve(&self, stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        match &self.tls {
            None => self.answer(stream),
            Some(config) => {
                let connection = ServerConnection::new(Arc::clone(config)).unwrap();
                self.answer(StreamOwned::new(connection, stream));
            }
        }
    }

    fn answer(&self, stream: impl Read + Write) {
        let mut reader = BufReader::new(stream);
        let Some(request) = read_request(&mut reader) else {
            return;
        };
        self.seen.lock().unwrap().push(request.clone());
        (self.handler)(&request).write(reader.get_mut());
    }
}

fn read_request(reader: &mut BufReader<impl Read>) -> Option<Seen> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut words = line.split_whitespace();
    let (method, target) = (words.next()?.to_owned(), words.next()?.to_owned());
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.push((name.to_lowercase(), value.trim().to_owned()));
    }
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map_or(0, |(_, value)| value.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Seen {
        method,
        target,
        headers,
        body,
    })
}
