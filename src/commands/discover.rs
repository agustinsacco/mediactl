use serde_json::{Value, json};

use super::meta::{CommandMeta, Field, Output, Scope, field};
use crate::core::error::Result;
use crate::core::output::{Outcome, line, list};
use crate::core::runtime::Runtime;
use crate::discovery::{self, Found, LocalKey};

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "discover",
    description: "Find media apps: default ports, Docker and Kubernetes. Needs no config, sends no credential",
    mutating: false,
    scope: Scope::None,
    output: Output::List {
        item: ITEM,
        also: &[],
    },
    example: &["--host", "192.0.2.10"],
}];

const ITEM: &[Field] = &[
    field("name", "string", "A name for the config"),
    field("type", "string", "The app"),
    field(
        "url",
        "string|null",
        "The best address. null when the container publishes no port",
    ),
    field("reachable", "boolean", "Whether the app answered"),
    field(
        "version",
        "string|null",
        "null when the app tells it only with a credential",
    ),
    field(
        "source",
        "string",
        "The port, container or cluster service that led to it",
    ),
    field("also_at", "array", "Other addresses of the same app"),
    field("needs", "array", "Secrets: field, required, where"),
    field(
        "local_keys",
        "array",
        "Files on this machine that hold a key: field, path, readable, secret_ref",
    ),
    field("logs", "object|null", "A log source for the config"),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Also try the default ports on this host. Repeat for more. There is no network scan
    #[arg(long = "host", value_name = "HOST", value_parser = parse_host)]
    hosts: Vec<String>,
}

/// A host name or an address, and nothing else that would change the URL.
fn parse_host(text: &str) -> std::result::Result<String, &'static str> {
    let bare = text.trim_start_matches('[').trim_end_matches(']');
    let is_address = bare.parse::<std::net::IpAddr>().is_ok();
    let is_name = !bare.is_empty()
        && bare
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte));
    if is_address || is_name {
        Ok(bare.to_owned())
    } else {
        Err("give a host name or an IP address, without http:// and without a port")
    }
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let found = discovery::discover(runtime, &args.hosts)?;
    let items: Vec<Value> = found.iter().map(item).collect();
    let text = if found.is_empty() {
        "Nothing found. For apps on another machine: mediactl discover --host <address>".to_owned()
    } else {
        found.iter().map(lines).collect::<Vec<_>>().join("\n")
    };
    let total = items.len();
    Ok(Outcome::new(list(items, total), text))
}

fn item(found: &Found) -> Value {
    json!({
        "name": found.name,
        "type": found.app.as_str(),
        "url": found.url,
        "reachable": found.reachable,
        "version": found.version,
        "source": found.source.to_string(),
        "also_at": found.also_at,
        "needs": needs(found),
        "local_keys": found.local_keys.iter().map(local_key).collect::<Vec<_>>(),
        "logs": found.source.logs(),
    })
}

fn needs(found: &Found) -> Vec<Value> {
    found
        .app
        .secret_fields()
        .iter()
        .map(|item| {
            let required = item.required || found.needs_login;
            json!({ "field": item.field.as_str(), "required": required, "where": item.place })
        })
        .collect()
}

fn local_key(key: &LocalKey) -> Value {
    json!({
        "field": key.field.as_str(),
        "path": key.path,
        "readable": key.readable,
        "secret_ref": key.reference.to_value(),
    })
}

fn lines(found: &Found) -> String {
    let mut facts = vec![
        found.name.clone(),
        found
            .url
            .clone()
            .unwrap_or_else(|| "no published port".to_owned()),
    ];
    facts.extend(found.version.clone());
    if !found.reachable {
        facts.push("does not answer".to_owned());
    }
    if found.needs_login {
        facts.push("needs a login".to_owned());
    }
    facts.push(format!("({})", found.source));
    let mut lines = vec![line(&facts.join("  "))];
    lines.extend(found.local_keys.iter().map(|key| {
        let note = if key.readable {
            ""
        } else {
            ", which you can't read"
        };
        line(&format!(
            "  {} is in {}{note}",
            key.field,
            key.path.display()
        ))
    }));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_only_a_host() {
        for (text, expected) in [
            ("nas", "nas"),
            ("192.0.2.1", "192.0.2.1"),
            ("[2001:db8::1]", "2001:db8::1"),
        ] {
            assert_eq!(parse_host(text).unwrap(), expected);
        }
        for text in ["", "http://nas", "nas:80", "nas/x", "a@b", "a b"] {
            assert!(parse_host(text).is_err(), "{text}");
        }
    }
}
