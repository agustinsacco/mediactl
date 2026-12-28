//! `FlareSolverr`. It has no credential, and only `/` and `/health` are of use here.

use serde::Deserialize;

use super::{Adapter, Fingerprint, RawAnswer, RawCall, Report};
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::HttpClient;
use crate::core::runtime::Runtime;

pub struct Flaresolverr;

#[derive(Deserialize)]
struct Hello {
    msg: Option<String>,
    version: Option<String>,
}

fn hello(http: &HttpClient) -> Result<Option<Fingerprint>> {
    let hello: Hello = http.read("/").json()?;
    let known = hello
        .msg
        .is_some_and(|text| text.starts_with("FlareSolverr"));
    Ok(known.then_some(Fingerprint {
        version: hello.version,
        ..Fingerprint::default()
    }))
}

impl Adapter for Flaresolverr {
    fn app(&self) -> App {
        App::Flaresolverr
    }

    fn port(&self) -> u16 {
        8191
    }

    fn images(&self) -> &'static [&'static str] {
        &["flaresolverr"]
    }

    fn has_api_logs(&self) -> bool {
        false
    }

    fn oldest_supported(&self) -> &'static str {
        "3.3"
    }

    fn fingerprint(&self, http: &HttpClient) -> Result<Option<Fingerprint>> {
        hello(http)
    }

    fn check(&self, runtime: &Runtime, service: &Service) -> Result<Option<String>> {
        match hello(&runtime.http(service)?)? {
            Some(found) => Ok(found.version),
            None => Err(Error::new(
                ErrorKind::BadResponse,
                format!("{} is not a FlareSolverr server", service.name),
            )),
        }
    }

    fn report(&self, runtime: &Runtime, service: &Service) -> Result<Report> {
        Ok(Report {
            version: self.check(runtime, service)?,
            ..Report::default()
        })
    }

    fn call(&self, runtime: &Runtime, service: &Service, call: RawCall) -> Result<RawAnswer> {
        let http = runtime.http(service)?;
        call.send(http.write(call.method(), call.path.as_str()))
    }
}
