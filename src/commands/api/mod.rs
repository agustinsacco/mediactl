mod read_only;

use std::fs::File;

use serde_json::{Value, json};

use super::meta::{CommandMeta, Output, Scope};
use crate::adapters::{RawCall, adapter};
use crate::core::app::App;
use crate::core::error::{Error, Result};
use crate::core::files::read_limited;
use crate::core::http::Method;
use crate::core::output::Outcome;
use crate::core::redact::MASK;
use crate::core::runtime::Runtime;

const MAX_BODY_BYTES: u64 = 16 << 20;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "api",
    description: "Call any endpoint of an app. Adds the credential and hides secrets in the answer. JSON is returned as it is, anything else as {body, content_type}. It can change something, unless --read-only is given",
    // A GET can change something too: Plex starts a library scan that way. `schema` names `--read-only` beside this.
    mutating: true,
    scope: Scope::One(&App::ALL),
    output: Output::Any,
    example: &["radarr", "movie?tmdbId=603"],
}];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The name of the service in the config
    service: String,
    /// The path below the address of the service, or a Transmission RPC method. Radarr, Sonarr and Tdarr paths start below /api/v3/ and /api/v2/
    path: String,
    /// The HTTP method. Default: GET, or POST with --data
    #[arg(short = 'X', long, value_name = "METHOD", value_parser = parse_method)]
    method: Option<Method>,
    /// The request body: JSON, @file, or - for stdin. Give a body with a secret as @file or -
    #[arg(short, long, value_name = "JSON", allow_hyphen_values = true)]
    data: Option<String>,
    /// Allow only calls that are known to change nothing. Any other call is refused before anything is sent, also a GET
    #[arg(long)]
    read_only: bool,
}

fn parse_method(text: &str) -> std::result::Result<Method, &'static str> {
    [
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::HEAD,
    ]
    .into_iter()
    .find(|method| method.as_str().eq_ignore_ascii_case(text))
    .ok_or("use GET, POST, PUT, PATCH, DELETE or HEAD")
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let service = runtime.config()?.service(&args.service)?;
    let read =
        args.data.as_deref().map(|data| {
            move || {
                // The file could be one with secrets, and nobody is asked before a call that only reads.
                if args.read_only && data.starts_with('@') {
                    return Err(Error::usage(
                        "--read-only takes no file for --data. Nothing was sent",
                    )
                    .with_hint("Write the JSON behind --data, or give it on stdin with --data -"));
                }
                read_body(data, runtime)
            }
        });
    let body = if args.read_only {
        read_only::require(service.app, args.method.as_ref(), &args.path, read)?
    } else {
        read.map(|read| read()).transpose()?
    };
    let call = RawCall {
        method: args.method.clone(),
        path: args.path.clone(),
        body,
    };
    // An app can know the secrets of others: Radarr has the key of Jackett.
    runtime.hide_all_secrets()?;
    let answer = adapter(service.app).call(runtime, service, call)?;
    if let Ok(value) = serde_json::from_slice::<Value>(&answer.body) {
        let value = runtime.redactor.remote_value(&value);
        let text = format!("{value:#}");
        return Ok(Outcome::new(value, text));
    }
    let body = String::from_utf8_lossy(&answer.body);
    let data = json!({ "body": body, "content_type": answer.content_type });
    Ok(Outcome::new(data, body))
}

/// Reads `--data`. No error repeats the body, because it can hold a secret.
fn read_body(data: &str, runtime: &Runtime) -> Result<Value> {
    let text = match data.strip_prefix('@') {
        Some(path) => read_file(path)?,
        None if data == "-" => runtime.read_stdin()?,
        None => data.to_owned(),
    };
    let body: Value = serde_json::from_str(&text)
        .map_err(|_| Error::usage("The request body is not valid JSON"))?;
    if holds_mask(&body) {
        return Err(Error::usage(format!("The request body holds {MASK}")).with_hint(
            "It would overwrite a real secret. Leave the field out, or put the real value in a file and use --data @file",
        ));
    }
    Ok(body)
}

fn read_file(path: &str) -> Result<String> {
    let problem = |reason: String| Error::usage(format!("Cannot read {path} ({reason})"));
    let file = File::open(path).map_err(|error| problem(error.kind().to_string()))?;
    let bytes = read_limited(file, MAX_BODY_BYTES)
        .map_err(|error| problem(error.kind().to_string()))?
        .ok_or_else(|| problem("the file is too large".to_owned()))?;
    String::from_utf8(bytes).map_err(|_| problem("it is not a text file".to_owned()))
}

fn holds_mask(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains(MASK),
        Value::Array(items) => items.iter().any(holds_mask),
        Value::Object(fields) => fields
            .iter()
            .any(|(key, item)| key.contains(MASK) || holds_mask(item)),
        _ => false,
    }
}
