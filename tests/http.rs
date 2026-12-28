//! How the HTTP client behaves when an app is wrong, slow, hostile or gone.

mod support;

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

use mediactl::core::error::{Error, ErrorKind, Result};
use mediactl::core::http::{HttpClient, HttpSettings, Method, TrustRoots};
use mediactl::core::redact::Redactor;
use mediactl::core::secret::Secret;
use serde_json::{Value, json};
use support::{FakeApp, Reply};

fn settings(url: &str) -> HttpSettings<'_> {
    HttpSettings {
        name: "radarr",
        url,
        proxy: None,
        timeout: Duration::from_millis(400),
        roots: None,
        retry_reads: true,
        redactor: Redactor::new(),
    }
}

fn client(url: &str) -> HttpClient {
    HttpClient::new(settings(url)).unwrap()
}

fn tls_client(url: &str, ca_file: Option<&str>) -> HttpClient {
    let mut roots = TrustRoots::system();
    if let Some(name) = ca_file {
        let path = format!("{}/tests/support/tls/{name}", env!("CARGO_MANIFEST_DIR"));
        roots = roots.with_file(Path::new(&path)).unwrap();
    }
    HttpClient::new(HttpSettings {
        roots: Some(roots),
        timeout: Duration::from_secs(5),
        ..settings(url)
    })
    .unwrap()
}

fn read_error(reply: Reply) -> (Error, usize) {
    let app = FakeApp::start(move |_| reply.clone());
    let error = client(&app.url).read("x").json::<Value>().unwrap_err();
    (error, app.seen().len())
}

fn write_error(reply: Reply) -> (Error, usize) {
    let app = FakeApp::start(move |_| reply.clone());
    let error = client(&app.url)
        .write(Method::POST, "x")
        .json_body(&json!({"a": 1}))
        .state_command("mediactl queue")
        .send()
        .err()
        .unwrap();
    (error, app.seen().len())
}

#[test]
fn a_request_is_sent_as_it_was_built() {
    let app = FakeApp::start(|_| Reply::json(&json!({"ok": true})));
    let key = Secret::new("key-0123456789", &Redactor::new());
    let http = client(&format!("{}/base", app.url))
        .with_secret_header("X-Api-Key", &key)
        .unwrap();
    http.read("/a")
        .query("q", "x &y")
        .query("n", 1)
        .json::<Value>()
        .unwrap();
    http.write(Method::DELETE, "b")
        .json_body(&json!([1]))
        .send()
        .unwrap();
    http.write(Method::PUT, "c")
        .form_body(&[("p", "a+b")])
        .send()
        .unwrap();
    assert_eq!(
        app.lines(),
        [
            "GET /base/a?q=x+%26y&n=1",
            "DELETE /base/b [1]",
            "PUT /base/c p=a%2Bb"
        ]
    );
    let first = &app.seen()[0];
    assert_eq!(first.header("x-api-key"), Some("key-0123456789"));
    assert_eq!(first.header("accept"), Some("application/json"));
}

#[test]
fn each_status_has_its_kind() {
    for (status, kind) in [
        (400, ErrorKind::Rejected),
        (422, ErrorKind::Rejected),
        (401, ErrorKind::Auth),
        (403, ErrorKind::Auth),
        (404, ErrorKind::NotFound),
        (405, ErrorKind::BadResponse),
        (409, ErrorKind::Conflict),
        (429, ErrorKind::Unreachable),
        (500, ErrorKind::BadResponse),
    ] {
        let (error, count) = read_error(Reply::text(status, "its own words"));
        assert_eq!((error.kind, count), (kind, 1), "{status}");
        let (error, count) = write_error(Reply::text(status, "its own words"));
        assert_eq!((error.kind, count), (kind, 1), "{status}");
    }
    let (error, _) = write_error(Reply::text(
        400,
        r#"[{"errorMessage":"Folder is missing"}]"#,
    ));
    assert!(error.message.contains("Folder is missing"));
}

#[test]
fn a_read_is_tried_three_times_and_a_write_once() {
    for reply in [
        Reply::text(502, ""),
        Reply::text(503, ""),
        Reply::text(504, ""),
        Reply::dropped(),
    ] {
        let (error, count) = read_error(reply.clone());
        assert_eq!(
            (error.kind, count),
            (ErrorKind::Unreachable, 3),
            "{reply:?}"
        );
        let (error, count) = write_error(reply.clone());
        assert_eq!(
            (error.kind, count),
            (ErrorKind::UnknownOutcome, 1),
            "{reply:?}"
        );
        assert!(error.hint.unwrap().contains("mediactl queue"));
    }
}

#[test]
fn a_read_that_works_the_second_time_works() {
    let count = std::sync::atomic::AtomicUsize::new(0);
    let app =
        FakeApp::start(
            move |_| match count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Reply::dropped(),
                _ => Reply::json(&json!(7)),
            },
        );
    assert_eq!(client(&app.url).read("x").json::<u8>().unwrap(), 7);
}

#[test]
fn a_slow_app_is_a_timeout_for_a_read_and_unknown_for_a_write() {
    // To wait for the answers would take longer than the limit below.
    let slow = || Reply::Slow(Duration::from_secs(25), Box::new(Reply::dropped()));
    let started = Instant::now();
    assert_eq!(read_error(slow()).0.kind, ErrorKind::Timeout);
    let (error, count) = write_error(slow());
    assert_eq!((error.kind, count), (ErrorKind::UnknownOutcome, 1));
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[test]
fn an_answer_that_ends_too_early_is_not_a_success() {
    let cut = || Reply::Raw(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{".to_vec());
    assert_eq!(read_error(cut()).0.kind, ErrorKind::Unreachable);
    assert_eq!(write_error(cut()).0.kind, ErrorKind::UnknownOutcome);
}

#[test]
fn a_write_that_never_left_is_unreachable_or_a_timeout() {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let refused = client(&format!("http://127.0.0.1:{port}"));
    assert_eq!(
        refused.write(Method::POST, "x").send().err().unwrap().kind,
        ErrorKind::Unreachable
    );

    // A listener that accepts, but never answers the TLS handshake.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", silent.local_addr().unwrap());
    let error = client(&url).write(Method::POST, "x").send().err().unwrap();
    assert_eq!(error.kind, ErrorKind::Timeout);
}

#[test]
fn a_redirect_is_never_followed_and_its_query_is_never_shown() {
    let other = FakeApp::start(|_| Reply::json(&json!({})));
    for (path, kind) in [
        ("/login", ErrorKind::Auth),
        ("/new", ErrorKind::BadResponse),
    ] {
        let target = format!("{}{path}?apikey=leaked", other.url);
        for error in [
            read_error(Reply::redirect(&target)).0,
            write_error(Reply::redirect(&target)).0,
        ] {
            assert_eq!(error.kind, kind);
            assert!(!format!("{error:?}").contains("leaked"));
        }
    }
    assert_eq!(other.connections(), 0);
}

#[test]
fn a_path_that_leaves_the_origin_sends_nothing() {
    let (app, other) = (
        FakeApp::start(|_| Reply::html()),
        FakeApp::start(|_| Reply::html()),
    );
    let http = client(&format!("{}/radarr", app.url));
    let absolute = format!("{}/x", other.url);
    let relative = absolute.trim_start_matches("http:");
    for path in [
        absolute.as_str(),
        relative,
        "../x",
        "%2e%2e/x",
        "a/%2E%2e/%2e./x",
        "\\\\h\\x",
        "..%5cx",
    ] {
        assert_eq!(
            http.read(path).send().err().unwrap().kind,
            ErrorKind::Usage,
            "{path}"
        );
    }
    assert_eq!(app.connections() + other.connections(), 0);
}

#[test]
fn what_is_not_json_is_explained() {
    let (error, _) = read_error(Reply::html());
    assert_eq!(error.kind, ErrorKind::BadResponse);
    assert!(error.message.contains("web page") && error.hint.unwrap().contains("login page"));
    for body in ["not json", "", "{\"a\": "] {
        assert_eq!(
            read_error(Reply::text(200, body)).0.kind,
            ErrorKind::BadResponse
        );
    }
    let app = FakeApp::start(|_| Reply::json(&json!("hunter2")));
    let error = client(&app.url).read("x").json::<u8>().unwrap_err();
    assert!(
        !format!("{error:?}").contains("hunter2"),
        "the answer could hold a secret"
    );
    assert_eq!(
        read_error(Reply::Raw(b"SSH-2.0-OpenSSH\r\n".to_vec()))
            .0
            .kind,
        ErrorKind::BadResponse
    );
}

#[test]
fn a_body_over_the_limit_is_refused() {
    let app = FakeApp::start(|_| Reply::text(200, &"x".repeat(2000)));
    let read = |limit| {
        client(&app.url)
            .read("x")
            .body_limit(limit)
            .send()
            .map(|answer| answer.body.len())
    };
    assert_eq!(read(2000).unwrap(), 2000);
    assert_eq!(read(1999).unwrap_err().kind, ErrorKind::BadResponse);
    let mut stream = client(&app.url).read("x").body_limit(10).stream().unwrap();
    assert!(stream.read_to_end(&mut Vec::new()).is_err());
    assert_eq!(stream.error().kind, ErrorKind::BadResponse);
}

#[test]
fn a_certificate_is_always_checked() {
    let app = FakeApp::start_tls("server", |_| Reply::json(&json!(1)));
    let send = |http: &HttpClient| -> Result<u8> { http.write(Method::POST, "x").json() };
    let error = send(&tls_client(&app.url, None)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Tls);
    assert!(error.message.contains("not trusted") && error.hint.unwrap().contains("ca_file"));
    assert!(
        app.seen().is_empty(),
        "nothing is sent to a server that is not trusted"
    );
    assert_eq!(send(&tls_client(&app.url, Some("ca.pem"))).unwrap(), 1);

    let other = FakeApp::start_tls("other", |_| Reply::json(&json!(1)));
    let error = send(&tls_client(&other.url, Some("ca.pem"))).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Tls);
    assert!(error.message.contains("another name"), "{}", error.message);
}

#[test]
fn https_to_a_plain_port_is_explained() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        // What a web server says to a TLS handshake.
        let _ = stream.read(&mut [0; 4096]).unwrap();
        stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .unwrap();
    });
    let error = tls_client(&url, None).read("x").send().err().unwrap();
    server.join().unwrap();
    assert_eq!(error.kind, ErrorKind::BadResponse);
    assert!(error.hint.unwrap().contains("http://"));
}

#[test]
fn a_ca_file_must_hold_a_certificate() {
    let roots = TrustRoots::system();
    for name in ["server.key", "missing.pem"] {
        let path = format!("{}/tests/support/tls/{name}", env!("CARGO_MANIFEST_DIR"));
        let error = roots.with_file(Path::new(&path)).err().unwrap();
        assert_eq!(error.kind, ErrorKind::NotConfigured);
    }
}

/// The hints have a test of their own. A slow resolver gives a timeout.
#[test]
fn an_unknown_host_is_unreachable() {
    let error = client("http://no-such-host.local:1")
        .read("x")
        .send()
        .err()
        .unwrap();
    assert!(
        matches!(error.kind, ErrorKind::Unreachable | ErrorKind::Timeout),
        "{error:?}"
    );
}

#[test]
fn a_configured_proxy_gets_the_request() {
    let proxy = FakeApp::start(|_| Reply::json(&json!(5)));
    let http = HttpClient::new(HttpSettings {
        proxy: Some(&proxy.url),
        ..settings("http://app.example.com")
    })
    .unwrap();
    assert_eq!(http.read("x").json::<u8>().unwrap(), 5);
    assert_eq!(proxy.lines(), ["GET http://app.example.com/x"]);
}

#[test]
fn a_secret_that_is_not_a_header_value_is_not_repeated() {
    let secret = Secret::new("hunter2\nX: y", &Redactor::new());
    let error = client("http://127.0.0.1:1")
        .with_secret_header("X-Api-Key", &secret)
        .err()
        .unwrap();
    assert_eq!(error.kind, ErrorKind::NotConfigured);
    assert!(!format!("{error:?}").contains("hunter2"));
}

#[test]
fn a_stream_has_the_status_and_the_headers() {
    let app = FakeApp::start(|_| {
        Reply::text(404, "a line\n").header("Date", "Mon, 15 Jun 2026 12:00:00 GMT")
    });
    let client = client(&app.url);
    let mut stream = client.read("/log").accept_status(&[404]).stream().unwrap();
    assert_eq!(stream.status, 404);
    assert_eq!(stream.headers["date"], "Mon, 15 Jun 2026 12:00:00 GMT");
    let mut body = String::new();
    std::io::Read::read_to_string(&mut stream, &mut body).unwrap();
    assert_eq!(body, "a line\n");
}
