//! Containers on this machine, from `docker inspect`.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::Deserialize;

use super::{Candidate, Source, address, listing};
use crate::adapters::adapter;
use crate::core::app::App;
use crate::core::error::Result;
use crate::core::runtime::Runtime;

/// `inspect` also gives the environment variables, which can hold secrets. Only these fields are read.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Container {
    name: String,
    config: Image,
    #[serde(default)]
    network_settings: NetworkSettings,
    #[serde(default)]
    host_config: HostConfig,
    #[serde(default)]
    mounts: Vec<Mount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Image {
    image: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct NetworkSettings {
    ports: Option<HashMap<String, Option<Vec<Binding>>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Binding {
    #[serde(default)]
    host_ip: String,
    host_port: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct HostConfig {
    network_mode: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Mount {
    destination: String,
    #[serde(default)]
    source: PathBuf,
}

pub fn candidates(runtime: &Runtime) -> Result<Vec<Candidate>> {
    let Some(ids) = listing(runtime, &["docker", "ps", "--quiet", "--no-trunc"])? else {
        return Ok(Vec::new());
    };
    let ids = String::from_utf8_lossy(&ids);
    let ids: Vec<&str> = ids
        .split_whitespace()
        .filter(|id| id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let argv = [&["docker", "inspect"], ids.as_slice()].concat();
    Ok(listing(runtime, &argv)?
        .map(|json| parse(&json))
        .unwrap_or_default())
}

fn parse(json: &[u8]) -> Vec<Candidate> {
    let containers: Vec<Container> = serde_json::from_slice(json).unwrap_or_default();
    containers.into_iter().filter_map(candidate).collect()
}

fn candidate(container: Container) -> Option<Candidate> {
    let app = app_of(&container.config.image)?;
    let config_dir = container
        .mounts
        .into_iter()
        .find(|mount| mount.destination == "/config" && mount.source.is_absolute())
        .map(|mount| mount.source);
    let port = adapter(app).port();
    let is_on_host = container.host_config.network_mode == "host";
    let published = container
        .network_settings
        .ports
        .unwrap_or_default()
        .remove(&format!("{port}/tcp"))
        .flatten()
        .and_then(|bindings| bindings.into_iter().next())
        .and_then(|binding| Some((binding.host_ip, binding.host_port.parse().ok()?)))
        .or_else(|| is_on_host.then(|| (String::new(), port)));
    let addresses = published.into_iter().map(|(ip, port): (String, u16)| {
        // Published on all addresses, so on this one too.
        let host = if matches!(ip.as_str(), "" | "0.0.0.0" | "::") {
            "127.0.0.1"
        } else {
            &ip
        };
        address(app, host, port)
    });
    Some(Candidate {
        app,
        addresses: addresses.collect(),
        source: Source::Docker(container.name.trim_start_matches('/').to_owned()),
        config_dir,
        is_named: true,
    })
}

/// `lscr.io/linuxserver/radarr:latest` is Radarr. `haveagitgat/tdarr_node` is not the Tdarr server.
fn app_of(image: &str) -> Option<App> {
    let name = image.rsplit('/').next()?.split([':', '@']).next()?;
    App::ALL
        .into_iter()
        .find(|app| adapter(*app).images().contains(&name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use serde_json::json;

    #[test]
    fn reads_published_ports_host_network_and_config_directories() {
        let containers = json!([
            {
                "Name": "/movies",
                "Config": {"Image": "lscr.io/linuxserver/radarr:latest", "Env": ["KEY=hush"]},
                "NetworkSettings": {"Ports": {"7878/tcp": [{"HostIp": "0.0.0.0", "HostPort": "17878"}]}},
                "Mounts": [{"Destination": "/config", "Source": "/srv/radarr"}]
            },
            {"Name": "/plex", "Config": {"Image": "plexinc/pms-docker"}, "HostConfig": {"NetworkMode": "host"}},
            {"Name": "/hidden", "Config": {"Image": "linuxserver/sonarr@sha256:0"}, "NetworkSettings": {"Ports": {"8989/tcp": null}}},
            {"Name": "/node", "Config": {"Image": "haveagitgat/tdarr_node"}},
            {"Name": "/db", "Config": {"Image": "postgres:17"}}
        ]);
        let found = parse(containers.to_string().as_bytes());
        let summary: Vec<_> = found
            .iter()
            .map(|item| {
                (
                    item.app,
                    item.source.to_string(),
                    item.addresses.first().map(String::as_str),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    App::Radarr,
                    "docker movies".into(),
                    Some("http://127.0.0.1:17878")
                ),
                (
                    App::Plex,
                    "docker plex".into(),
                    Some("http://127.0.0.1:32400")
                ),
                (App::Sonarr, "docker hidden".into(), None),
            ]
        );
        assert_eq!(found[0].config_dir, Some("/srv/radarr".into()));
    }

    proptest! {
        #[test]
        fn never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..100), image in ".{0,30}") {
            parse(&bytes);
            let _ = app_of(&image);
        }
    }
}
