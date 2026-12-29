//! Finds media apps without a credential and without a network scan: default ports, containers, and cluster services.

mod docker;
mod kubernetes;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::unistd::{AccessFlags, access};
use regex::Regex;
use serde_json::{Value, json};
use url::Url;

use crate::adapters::{Adapter, Fingerprint, KeyFile, adapter};
use crate::core::app::{App, Field};
use crate::core::child::{self, ChildSpec, DISCOVERY_TIMEOUT};
use crate::core::error::Result;
use crate::core::files;
use crate::core::http::{HttpClient, HttpSettings};
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::secret::{Encoding, SecretRef, SecretSource};

const FINGERPRINT_TIMEOUT: Duration = Duration::from_secs(3);
/// `docker inspect` and `kubectl get` of a large installation.
const MAX_LISTING_BYTES: usize = 32 << 20;

type Lister = fn(&Runtime) -> Result<Vec<Candidate>>;

/// Something that may be a media app. A fingerprint decides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub app: App,
    /// The first one that answers wins.
    pub addresses: Vec<String>,
    pub source: Source,
    /// The directory on this machine in which the app keeps its config.
    pub config_dir: Option<PathBuf>,
    /// The name of the image or the service says what it is, so it is reported even when it does not answer.
    pub is_named: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Port(u16),
    Docker(String),
    Kubernetes {
        namespace: String,
        name: String,
        /// The file that `kubectl` needed. `None` when it found the cluster by itself.
        kubeconfig: Option<PathBuf>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// A name for the config: `radarr`, then `radarr-2`.
    pub name: String,
    pub app: App,
    pub url: Option<String>,
    pub reachable: bool,
    pub version: Option<String>,
    /// The app refused a call without a login, so its optional credentials are needed.
    pub needs_login: bool,
    pub source: Source,
    /// Other addresses of the same app.
    pub also_at: Vec<String>,
    pub local_keys: Vec<LocalKey>,
}

/// A key file of the app on this machine. Only its port is read here, never its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalKey {
    pub field: Field,
    pub reference: SecretRef,
    pub path: PathBuf,
    /// False when this user can't read the file.
    pub readable: bool,
}

impl Source {
    /// Two entries of one kind with the same app and port are two apps.
    const fn kind(&self) -> &'static str {
        match self {
            Self::Port(_) => "port",
            Self::Docker(_) => "docker",
            Self::Kubernetes { .. } => "kubernetes",
        }
    }

    /// A `logs` value for the config.
    #[must_use]
    pub fn logs(&self) -> Option<Value> {
        match self {
            Self::Port(_) => None,
            Self::Docker(name) => Some(json!({ "docker": name })),
            // kubectl finds the pods of a service itself.
            Self::Kubernetes {
                namespace,
                name,
                kubeconfig,
            } => {
                let mut source =
                    json!({ "namespace": namespace, "target": format!("service/{name}") });
                if let Some(path) = kubeconfig {
                    source["kubeconfig"] = json!(path);
                }
                Some(json!({ "kubernetes": source }))
            }
        }
    }
}

impl std::fmt::Display for Source {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Port(port) => write!(formatter, "port {port}"),
            Self::Docker(name) => write!(formatter, "docker {name}"),
            Self::Kubernetes {
                namespace, name, ..
            } => {
                write!(formatter, "kubernetes {namespace}/{name}")
            }
        }
    }
}

/// Looks on this machine and on `hosts`. Sends no credential.
pub fn discover(runtime: &Runtime, hosts: &[String]) -> Result<Vec<Found>> {
    let sources: [Lister; 2] = [docker::candidates, kubernetes::candidates];
    let mut candidates = Vec::new();
    for listed in in_parallel(&sources, |source| source(runtime)) {
        candidates.extend(listed?);
    }
    candidates.extend(
        runtime
            .local_hosts
            .iter()
            .chain(hosts)
            .flat_map(|host| default_ports(host)),
    );
    let checked = in_parallel(&candidates, |candidate| Checked::new(runtime, candidate));
    Ok(name_all(merge(checked), runtime.env.home().ok().as_deref()))
}

fn default_ports(host: &str) -> impl Iterator<Item = Candidate> {
    App::ALL.into_iter().map(move |app| {
        let port = adapter(app).port();
        Candidate {
            app,
            addresses: vec![address(app, host, port)],
            source: Source::Port(port),
            config_dir: None,
            is_named: false,
        }
    })
}

fn address(app: App, host: &str, port: u16) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    format!("http://{host}:{port}{}", adapter(app).path())
}

/// Whether the app answers at this address. Any failure is a no.
pub fn identify(runtime: &Runtime, app: App, url: &str) -> Option<Fingerprint> {
    let needs_tls = url.starts_with("https:");
    let http = HttpClient::new(HttpSettings {
        name: app.as_str(),
        url,
        proxy: None,
        timeout: FINGERPRINT_TIMEOUT,
        roots: needs_tls.then(|| runtime.system_roots().clone()),
        retry_reads: false,
        redactor: runtime.redactor.clone(),
    });
    adapter(app).fingerprint(&http.ok()?).ok()?
}

struct Checked {
    candidate: Candidate,
    url: Option<String>,
    fingerprint: Option<Fingerprint>,
    also_at: Vec<String>,
}

impl Checked {
    fn new(runtime: &Runtime, candidate: &Candidate) -> Self {
        let answer = candidate.addresses.iter().find_map(|url| {
            identify(runtime, candidate.app, url).map(|fingerprint| (url.clone(), fingerprint))
        });
        let (url, fingerprint) = match answer {
            Some((url, fingerprint)) => (Some(url), Some(fingerprint)),
            None => (candidate.addresses.first().cloned(), None),
        };
        Self {
            candidate: candidate.clone(),
            url,
            fingerprint,
            also_at: Vec::new(),
        }
    }

    fn port(&self) -> Option<u16> {
        Url::parse(self.url.as_deref()?)
            .ok()?
            .port_or_known_default()
    }

    fn may_be(&self, other: &Self) -> bool {
        self.candidate.app == other.candidate.app && self.port() == other.port()
    }

    fn is_same_kind(&self, other: &Self) -> bool {
        self.candidate.source.kind() == other.candidate.source.kind()
    }
}

/// One app often answers on several addresses. The loopback address, a published port and a cluster address with the
/// same app and port are one app, unless one source lists that app and port more than once.
fn merge(all: Vec<Checked>) -> Vec<Checked> {
    let (reachable, silent): (Vec<_>, Vec<_>) =
        all.into_iter().partition(|item| item.fingerprint.is_some());
    let is_unique = |item: &Checked| {
        let twins = reachable
            .iter()
            .filter(|other| item.may_be(other) && item.is_same_kind(other));
        twins.filter(|other| other.url != item.url).count() == 0
    };
    let unique: Vec<bool> = reachable.iter().map(is_unique).collect();
    let mut merged: Vec<Checked> = Vec::new();
    for (item, unique) in reachable.into_iter().zip(unique) {
        let same_url = merged
            .iter_mut()
            .position(|known| known.candidate.app == item.candidate.app && known.url == item.url);
        let same_app = || {
            merged
                .iter()
                .position(|known| unique && known.may_be(&item) && !known.is_same_kind(&item))
        };
        if let Some(index) = same_url {
            merged[index].candidate.config_dir = merged[index]
                .candidate
                .config_dir
                .take()
                .or(item.candidate.config_dir);
        } else if let Some(index) = same_app() {
            merged[index].also_at.extend(item.url);
        } else {
            merged.push(item);
        }
    }
    merged.extend(silent.into_iter().filter(|item| item.candidate.is_named));
    merged
}

fn name_all(items: Vec<Checked>, home: Option<&Path>) -> Vec<Found> {
    let mut found: Vec<Found> = Vec::new();
    for item in items {
        let app = item.candidate.app;
        let name = match found.iter().filter(|other| other.app == app).count() {
            0 => app.to_string(),
            count => format!("{app}-{}", count + 1),
        };
        let is_local = item.url.as_deref().is_some_and(is_loopback);
        let local_keys = local_keys(
            adapter(app),
            item.url.as_deref(),
            item.candidate.config_dir.as_deref(),
            home.filter(|_| is_local),
        );
        found.push(Found {
            name,
            app,
            url: item.url,
            reachable: item.fingerprint.is_some(),
            needs_login: item
                .fingerprint
                .as_ref()
                .is_some_and(|fingerprint| fingerprint.needs_login),
            version: item.fingerprint.and_then(|fingerprint| fingerprint.version),
            local_keys,
            source: item.candidate.source,
            also_at: item.also_at,
        });
    }
    found
}

pub fn is_loopback(url: &str) -> bool {
    match Url::parse(url).ok().as_ref().and_then(Url::host) {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// Whether the app of this file listens at `url`. A file that does not tell its port, or can't be read, fits.
fn fits_port(file: &KeyFile, path: &Path, url: Option<&str>) -> bool {
    let of_file = || {
        let bytes = files::read_limited(File::open(path).ok()?, files::MAX_FILE_BYTES).ok()??;
        let pattern = Regex::new(file.port_pattern?).ok()?;
        let text = String::from_utf8_lossy(&bytes);
        pattern
            .captures(&text)?
            .get(1)?
            .as_str()
            .parse::<u16>()
            .ok()
    };
    let of_url = || Url::parse(url?).ok()?.port_or_known_default();
    of_file().is_none_or(|port| of_url() == Some(port))
}

/// Key files in the config directory of the app. Without one, and with `home`, the places of common installs, for the
/// app at `url`: nothing but the port in the file says that this app is the one that answers there.
pub fn local_keys(
    adapter: &dyn Adapter,
    url: Option<&str>,
    config_dir: Option<&Path>,
    home: Option<&Path>,
) -> Vec<LocalKey> {
    let key = |file: &KeyFile| {
        let paths: Vec<PathBuf> = match (config_dir, home) {
            (Some(directory), _) => file
                .relative
                .iter()
                .map(|path| directory.join(path))
                .collect(),
            (None, Some(home)) => file
                .absolute
                .iter()
                .map(|path| match path.strip_prefix("~/") {
                    Some(below_home) => home.join(below_home),
                    None => PathBuf::from(path),
                })
                .collect(),
            (None, None) => Vec::new(),
        };
        // The port in a container is another one than the port that Docker publishes.
        let fits = |path: &PathBuf| config_dir.is_some() || fits_port(file, path, url);
        let path = paths
            .into_iter()
            .find(|path| path.is_file() && fits(path))?;
        Some(LocalKey {
            field: file.field,
            reference: SecretRef {
                source: SecretSource::File(path.clone()),
                pattern: Some(file.pattern.to_owned()),
                encoding: Encoding::Text,
            },
            readable: access(&path, AccessFlags::R_OK).is_ok(),
            path,
        })
    };
    adapter.key_files().iter().filter_map(key).collect()
}

/// Runs a listing command. A tool that is not installed means "nothing found". One that fails is worth a note.
fn listing(runtime: &Runtime, argv: &[&str]) -> Result<Option<Vec<u8>>> {
    let answer = run_listing(runtime, argv)?;
    if matches!(answer, Listing::Failed) {
        note_failure(runtime, argv);
    }
    Ok(answer.into_bytes())
}

fn note_failure(runtime: &Runtime, argv: &[&str]) {
    runtime.note(&format!(
        "Skipped {}: it did not answer. Try: {}",
        argv[0],
        argv.join(" ")
    ));
}

enum Listing {
    /// The program is not there, for example.
    NotRun,
    Failed,
    Answer(Vec<u8>),
}

impl Listing {
    fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Self::Answer(bytes) => Some(bytes),
            Self::NotRun | Self::Failed => None,
        }
    }
}

fn run_listing(runtime: &Runtime, argv: &[&str]) -> Result<Listing> {
    let argv: Vec<String> = argv.iter().map(ToString::to_string).collect();
    let config_file = runtime.config_file()?;
    let output = child::run(&ChildSpec {
        argv: &argv,
        env: &runtime.child_env(),
        config_dir: files::directory_of(&config_file),
        timeout: DISCOVERY_TIMEOUT,
        max_output_bytes: MAX_LISTING_BYTES,
    });
    Ok(match output {
        Err(_) => Listing::NotRun,
        Ok(output) if output.succeeded() && !output.truncated => Listing::Answer(output.stdout),
        Ok(_) => Listing::Failed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(url: &str, source: Source) -> Checked {
        Checked {
            candidate: Candidate {
                app: App::Radarr,
                addresses: vec![url.to_owned()],
                source,
                config_dir: None,
                is_named: true,
            },
            url: Some(url.to_owned()),
            fingerprint: Some(Fingerprint::default()),
            also_at: Vec::new(),
        }
    }

    fn cluster(name: &str) -> Source {
        Source::Kubernetes {
            namespace: "media".into(),
            name: name.into(),
            kubeconfig: None,
        }
    }

    #[test]
    fn one_app_on_several_addresses_is_one_result() {
        let merged = merge(vec![
            hit("http://127.0.0.1:7878", Source::Docker("radarr".into())),
            hit("http://127.0.0.1:7878", Source::Port(7878)),
            hit("http://192.0.2.5:7878", cluster("radarr")),
        ]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].also_at, ["http://192.0.2.5:7878"]);
        assert_eq!(merged[0].candidate.source, Source::Docker("radarr".into()));
    }

    #[test]
    fn two_instances_are_two_results_with_two_names() {
        let merged = merge(vec![
            hit("http://127.0.0.1:7878", Source::Port(7878)),
            hit("http://192.0.2.5:7878", cluster("a")),
            hit("http://192.0.2.6:7878", cluster("b")),
        ]);
        let names: Vec<String> = name_all(merged, None)
            .into_iter()
            .map(|item| item.name)
            .collect();
        assert_eq!(names, ["radarr", "radarr-2", "radarr-3"]);
    }

    #[test]
    fn a_silent_app_is_reported_only_when_its_name_is_known() {
        let mut named = hit("http://192.0.2.5:7878", cluster("radarr"));
        named.fingerprint = None;
        let mut guess = hit("http://192.0.2.6:7878", Source::Port(7878));
        guess.fingerprint = None;
        guess.candidate.is_named = false;
        let found = name_all(merge(vec![named, guess]), None);
        assert_eq!(found.len(), 1);
        assert!(!found[0].reachable);
    }

    #[test]
    fn addresses_are_built_for_each_kind_of_host() {
        assert_eq!(
            address(App::Transmission, "2001:db8::1", 9091),
            "http://[2001:db8::1]:9091/transmission/rpc"
        );
        assert!(
            is_loopback("http://127.0.0.1:1")
                && is_loopback("http://[::1]:1")
                && is_loopback("http://localhost")
        );
        assert!(!is_loopback("http://192.0.2.1:1"));
    }
}
