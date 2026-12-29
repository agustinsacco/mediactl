//! The schema of `config.toml`. Every key is read and checked here, whichever command uses it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use jiff::tz::TimeZone;
use regex::Regex;
use serde::Deserialize;
use url::Url;

use super::app::{App, Field};
use super::error::{Error, Result};
use super::files;
use super::secret::{SecretRef, SecretSource};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// For `[checks]` and log sources.
const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// A seeder that is online only in the evening is back within a day.
const DEFAULT_STALLED_AFTER: Duration = Duration::from_hours(24);
const MOST_SECONDS: u64 = 86_400;

static SERVICE_NAME: LazyLock<Regex> = LazyLock::new(|| {
    // Invariant: the pattern is a constant, and a test uses it.
    Regex::new("^[a-z][a-z0-9-]{0,40}$").expect("a constant pattern compiles")
});

#[must_use]
pub fn is_service_name(name: &str) -> bool {
    SERVICE_NAME.is_match(name)
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Sorted by name. Holds the disabled ones too, see `services()`.
    all_services: Vec<Service>,
    pub guard: Guard,
    pub encode_causes: Vec<EncodeCause>,
    pub logs: Logs,
    pub checks: BTreeMap<String, Check>,
}

#[derive(Debug, Clone)]
pub struct Service {
    pub name: String,
    pub app: App,
    /// Without a slash at the end.
    pub url: String,
    pub is_default: bool,
    pub enabled: bool,
    pub also_known_as: Vec<String>,
    pub secrets: BTreeMap<Field, SecretRef>,
    pub headers: BTreeMap<String, SecretRef>,
    pub proxy: Option<String>,
    pub timeout: Duration,
    pub time_zone: Option<TimeZone>,
    /// Whether `plex users` may ask plex.tv.
    pub plex_tv: bool,
    /// How long a torrent of Transmission tries without any data before it counts as stalled.
    pub stalled_after: Duration,
    pub logs: Option<LogSource>,
    pub defaults: AddDefaults,
    pub ca_file: Option<PathBuf>,
}

/// What `movie add` and `show add` use without a flag.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddDefaults {
    pub profile: Option<String>,
    pub root_folder: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LogSource {
    pub kind: LogSourceKind,
    /// The zone of the local times in a file, or in the output of a command. It goes before the one of the service.
    pub time_zone: Option<TimeZone>,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogSourceKind {
    /// The app's own HTTP API.
    Api,
    Docker(String),
    Kubernetes {
        namespace: String,
        target: String,
        context: Option<String>,
        kubeconfig: Option<PathBuf>,
    },
    Journald(String),
    File(PathBuf),
    Command(Vec<String>),
}

#[derive(Debug, Clone, Default)]
pub struct Logs {
    pub ignore: Vec<Regex>,
    /// Sources that belong to no app.
    pub sources: BTreeMap<String, LogSource>,
}

#[derive(Debug, Clone)]
pub struct EncodeCause {
    pub pattern: Regex,
    pub cause: String,
}

#[derive(Debug, Clone)]
pub struct Check {
    pub command: Vec<String>,
    pub timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct Guard {
    /// Service names. Without one, the only service of that type is used.
    pub tdarr: Option<String>,
    pub plex: Option<String>,
    pub node: Option<String>,
    pub quiet: Duration,
    pub interval: Duration,
    pub cancel_running: bool,
    pub cpu_command: Option<Vec<String>>,
    pub max_cpu_percent: Option<f64>,
    pub resume_cpu_percent: Option<f64>,
    pub refresh_plex: Option<Duration>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    version: u32,
    ca_file: Option<PathBuf>,
    #[serde(default)]
    services: BTreeMap<String, RawService>,
    #[serde(default)]
    guard: RawGuard,
    #[serde(default)]
    encode: RawEncode,
    #[serde(default)]
    logs: RawLogs,
    #[serde(default)]
    checks: BTreeMap<String, RawCheck>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawService {
    r#type: Option<String>,
    url: String,
    #[serde(default)]
    default: bool,
    #[serde(default = "enabled")]
    enabled: bool,
    #[serde(default)]
    also_known_as: Vec<String>,
    api_key: Option<SecretRef>,
    token: Option<SecretRef>,
    username: Option<SecretRef>,
    password: Option<SecretRef>,
    admin_password: Option<SecretRef>,
    #[serde(default)]
    headers: BTreeMap<String, SecretRef>,
    proxy: Option<String>,
    timeout_seconds: Option<u64>,
    timezone: Option<String>,
    plex_tv: Option<bool>,
    stalled_after_seconds: Option<u64>,
    logs: Option<RawLogSource>,
    defaults: Option<AddDefaults>,
}

const fn enabled() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "expected \"api\" or a table with one log source"
)]
enum RawLogSource {
    Name(String),
    Table(Box<RawLogTable>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLogTable {
    docker: Option<String>,
    kubernetes: Option<RawKubernetes>,
    journald: Option<String>,
    file: Option<PathBuf>,
    command: Option<Vec<String>>,
    timeout_seconds: Option<u64>,
    timezone: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawKubernetes {
    namespace: String,
    target: String,
    context: Option<String>,
    kubeconfig: Option<PathBuf>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawGuard {
    tdarr: Option<String>,
    plex: Option<String>,
    node: Option<String>,
    quiet_seconds: Option<u64>,
    interval_seconds: Option<u64>,
    #[serde(default)]
    cancel_running: bool,
    cpu_command: Option<Vec<String>>,
    max_cpu_percent: Option<f64>,
    resume_cpu_percent: Option<f64>,
    refresh_plex_seconds: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawEncode {
    #[serde(default)]
    causes: Vec<RawCause>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCause {
    r#match: String,
    cause: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawLogs {
    #[serde(default)]
    ignore: Vec<String>,
    #[serde(default)]
    sources: BTreeMap<String, RawLogSource>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCheck {
    command: Vec<String>,
    timeout_seconds: Option<u64>,
}

/// Checks an address from the config or a flag. The error never repeats it, because it could hold a login.
pub fn normalize_url(text: &str) -> Result<String> {
    let example = "Example: http://192.0.2.10:7878";
    let url = Url::parse(text)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .ok_or_else(|| {
            Error::usage("The address is not an http or https URL").with_hint(example)
        })?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::usage("Do not put a login in the URL")
            .with_hint("Store it with: mediactl secret set <service>.<field>"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(Error::usage("The address must not have a query").with_hint(example));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// Reads and checks the config. `None` when there is no file.
pub fn load(path: &Path) -> Result<Option<Config>> {
    let Some(file) = files::read_trusted(path)? else {
        return Ok(None);
    };
    let config = parse(&file.text, path)?;
    if config.holds_secret() {
        file.require_private()?;
    }
    Ok(Some(config))
}

/// `path` is for messages, and for the paths in the config that are relative to it.
pub fn parse(text: &str, path: &Path) -> Result<Config> {
    // The key stands last. After `api_key:` the redactor takes the next word for a secret.
    let problem = |at: &str, problem: &str| {
        Error::not_configured(format!(
            "The config {} is not valid: {problem} ({at})",
            path.display()
        ))
    };
    let raw: RawConfig = toml::from_str(text).map_err(|error| {
        let line = error
            .span()
            .and_then(|span| text.get(..span.start))
            .map_or(0, |before| before.matches('\n').count() + 1);
        problem(&format!("line {line}"), &without_values(error.message()))
    })?;
    if raw.version != 1 {
        return Err(problem("version", "only version 1 is known"));
    }
    raw.check(files::directory_of(path))
        .map_err(|(at, text)| problem(&at, &text))
}

/// The parser repeats the value that it did not like. It could be a secret in the wrong place.
fn without_values(message: &str) -> String {
    static VALUE: LazyLock<Regex> = LazyLock::new(|| {
        // Invariant: the pattern is a constant, and a test uses it.
        Regex::new(r#"(string|character|integer|float|floating point|boolean) ("(?:[^"\\]|\\.)*"|`[^`]*`)"#)
            .expect("a constant pattern compiles")
    });
    let line = message.lines().next().unwrap_or_default();
    VALUE.replace_all(line, "$1").into_owned()
}

/// The key that is wrong, and why.
type Problem = (String, String);
type Checked<T> = std::result::Result<T, Problem>;

fn wrong<T>(at: impl Into<String>, problem: impl Into<String>) -> Checked<T> {
    Err((at.into(), problem.into()))
}

impl RawConfig {
    fn check(self, directory: &Path) -> Checked<Config> {
        let ca_file = self.ca_file.map(|path| directory.join(path));
        let mut services = Vec::new();
        for (name, raw) in self.services {
            services.push(raw.check(name, directory, ca_file.as_ref())?);
        }
        for app in App::ALL {
            let defaults = services
                .iter()
                .filter(|item: &&Service| item.app == app && item.is_default);
            if defaults.count() > 1 {
                return wrong(
                    "services",
                    format!("only one {app} can have default = true"),
                );
            }
        }
        let logs = self.logs.check(directory, &services)?;
        let mut checks = BTreeMap::new();
        for (name, raw) in self.checks {
            let at = format!("checks.{name}");
            if !is_service_name(&name) {
                return wrong(at, "use a-z, 0-9 and \"-\" in the name");
            }
            let check = Check {
                command: command(&format!("{at}.command"), raw.command)?,
                timeout: seconds(
                    &format!("{at}.timeout_seconds"),
                    raw.timeout_seconds,
                    DEFAULT_COMMAND_TIMEOUT,
                )?,
            };
            checks.insert(name, check);
        }
        Ok(Config {
            guard: self.guard.check(&services)?,
            encode_causes: self.encode.check()?,
            logs,
            checks,
            all_services: services,
        })
    }
}

impl RawService {
    fn check(self, name: String, directory: &Path, ca_file: Option<&PathBuf>) -> Checked<Service> {
        let at = |key: &str| format!("services.{name}{key}");
        if !is_service_name(&name) {
            return wrong(
                at(""),
                "use a-z, 0-9 and \"-\" in the name, and start with a letter",
            );
        }
        let types = App::ALL.map(App::as_str).join(", ");
        let app = match &self.r#type {
            Some(text) => App::parse(text),
            None => App::from_service_name(&name),
        };
        let Some(app) = app else {
            return wrong(at(".type"), format!("set it to one of: {types}"));
        };
        let url =
            |key: &str, text: &str| normalize_url(text).map_err(|error| (at(key), error.message));
        let given = [
            (Field::ApiKey, self.api_key),
            (Field::Token, self.token),
            (Field::Username, self.username),
            (Field::Password, self.password),
            (Field::AdminPassword, self.admin_password),
        ];
        let secrets: BTreeMap<Field, SecretRef> = given
            .into_iter()
            .filter_map(|(field, reference)| Some((field, reference?)))
            .collect();
        for field in secrets.keys() {
            if app.secret_field(*field).is_none() {
                return wrong(
                    at(&format!(".{field}")),
                    format!("{app} has no such secret"),
                );
            }
        }
        for header in self.headers.keys() {
            check_header(header).map_err(|problem| (at(".headers"), problem))?;
        }
        if self.plex_tv.is_some() && app != App::Plex {
            return wrong(at(".plex_tv"), "only plex has it");
        }
        if self.stalled_after_seconds.is_some() && app != App::Transmission {
            return wrong(at(".stalled_after_seconds"), "only transmission has it");
        }
        if self.defaults.is_some() && !matches!(app, App::Radarr | App::Sonarr) {
            return wrong(at(".defaults"), "only radarr and sonarr have it");
        }
        if let Some(proxy) = &self.proxy {
            check_proxy(proxy).map_err(|problem| (at(".proxy"), problem))?;
        }
        let time_zone = time_zone(&at(".timezone"), self.timezone.as_deref())?;
        Ok(Service {
            app,
            url: url(".url", &self.url)?,
            is_default: self.default,
            enabled: self.enabled,
            also_known_as: self
                .also_known_as
                .iter()
                .map(|text| url(".also_known_as", text))
                .collect::<Checked<_>>()?,
            secrets,
            headers: self.headers,
            proxy: self.proxy,
            timeout: seconds(
                &at(".timeout_seconds"),
                self.timeout_seconds,
                DEFAULT_TIMEOUT,
            )?,
            time_zone,
            plex_tv: self.plex_tv.unwrap_or(true),
            stalled_after: seconds_up_to(
                30 * MOST_SECONDS,
                &at(".stalled_after_seconds"),
                self.stalled_after_seconds,
                DEFAULT_STALLED_AFTER,
            )?,
            logs: self
                .logs
                .map(|raw| raw.check(&at(".logs"), directory, true))
                .transpose()?,
            defaults: self.defaults.unwrap_or_default(),
            ca_file: ca_file.cloned(),
            name,
        })
    }
}

fn check_header(name: &str) -> std::result::Result<(), String> {
    // These belong to the HTTP client. A second one could change how the app reads the request.
    let reserved = [
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
        "expect",
        "te",
        "upgrade",
    ];
    if ureq::http::HeaderName::from_bytes(name.as_bytes()).is_err() {
        return Err("a header name has a character that is not allowed".into());
    }
    if reserved.contains(&name.to_ascii_lowercase().as_str()) {
        return Err(format!("{name} can't be set"));
    }
    Ok(())
}

fn check_proxy(text: &str) -> std::result::Result<(), String> {
    let known = ["http", "https", "socks4", "socks4a", "socks5"];
    let url = Url::parse(text)
        .ok()
        .filter(|url| known.contains(&url.scheme()) && url.has_host());
    match url {
        None => Err("use a URL such as http://192.0.2.1:3128 or socks5://192.0.2.1:1080".into()),
        Some(url) if !url.username().is_empty() || url.password().is_some() => {
            Err("a proxy with a login is not supported".into())
        }
        Some(_) => Ok(()),
    }
}

fn seconds(at: &str, value: Option<u64>, default: Duration) -> Checked<Duration> {
    seconds_up_to(MOST_SECONDS, at, value, default)
}

fn seconds_up_to(most: u64, at: &str, value: Option<u64>, default: Duration) -> Checked<Duration> {
    match value {
        None => Ok(default),
        Some(value) if (1..=most).contains(&value) => Ok(Duration::from_secs(value)),
        Some(_) => wrong(at, format!("use a number of seconds from 1 to {most}")),
    }
}

fn time_zone(at: &str, name: Option<&str>) -> Checked<Option<TimeZone>> {
    name.map(|name| {
        TimeZone::get(name).or_else(|_| wrong(at, "use a name such as Europe/Amsterdam"))
    })
    .transpose()
}

fn command(at: &str, argv: Vec<String>) -> Checked<Vec<String>> {
    if argv.first().is_none_or(String::is_empty) {
        return wrong(at, "give the program and its arguments as a list");
    }
    Ok(argv)
}

fn pattern(at: &str, text: &str) -> Checked<Regex> {
    Regex::new(text).or_else(|_| wrong(at, "this is not a valid regular expression"))
}

impl RawLogSource {
    fn check(self, at: &str, directory: &Path, has_api: bool) -> Checked<LogSource> {
        let table = match self {
            Self::Name(name) if name == "api" && has_api => {
                return Ok(LogSource {
                    kind: LogSourceKind::Api,
                    time_zone: None,
                    timeout: DEFAULT_COMMAND_TIMEOUT,
                });
            }
            Self::Name(_) => return wrong(at, "use a table such as { docker = \"name\" }"),
            Self::Table(table) => table,
        };
        // A name that starts with "-" would be an option of docker, kubectl or journalctl.
        let name = |key: &str, text: String| {
            if text.is_empty() || text.starts_with('-') || text.contains(char::is_control) {
                wrong(
                    format!("{at}.{key}"),
                    "the name is empty or starts with \"-\"",
                )
            } else {
                Ok(text)
            }
        };
        let mut kinds = Vec::new();
        if let Some(text) = table.docker {
            kinds.push(LogSourceKind::Docker(name("docker", text)?));
        }
        if let Some(raw) = table.kubernetes {
            kinds.push(LogSourceKind::Kubernetes {
                namespace: name("kubernetes.namespace", raw.namespace)?,
                target: name("kubernetes.target", raw.target)?,
                context: raw
                    .context
                    .map(|text| name("kubernetes.context", text))
                    .transpose()?,
                kubeconfig: raw.kubeconfig.map(|path| directory.join(path)),
            });
        }
        if let Some(text) = table.journald {
            kinds.push(LogSourceKind::Journald(name("journald", text)?));
        }
        if let Some(path) = table.file {
            kinds.push(LogSourceKind::File(directory.join(path)));
        }
        if let Some(argv) = table.command {
            kinds.push(LogSourceKind::Command(command(
                &format!("{at}.command"),
                argv,
            )?));
        }
        let timeout = seconds(
            &format!("{at}.timeout_seconds"),
            table.timeout_seconds,
            DEFAULT_COMMAND_TIMEOUT,
        )?;
        let at_zone = format!("{at}.timezone");
        let time_zone = time_zone(&at_zone, table.timezone.as_deref())?;
        match (kinds.pop(), kinds.is_empty()) {
            // The times that Docker, Kubernetes and journald give have their zone.
            (Some(kind), true)
                if time_zone.is_some()
                    && !matches!(kind, LogSourceKind::File(_) | LogSourceKind::Command(_)) =>
            {
                wrong(at_zone, "only file and command can have a timezone")
            }
            (Some(kind), true) => Ok(LogSource {
                kind,
                time_zone,
                timeout,
            }),
            _ => wrong(
                at,
                "give exactly one of docker, kubernetes, journald, file and command",
            ),
        }
    }
}

impl RawLogs {
    fn check(self, directory: &Path, services: &[Service]) -> Checked<Logs> {
        let mut sources = BTreeMap::new();
        for (name, raw) in self.sources {
            let at = format!("logs.sources.{name}");
            if !is_service_name(&name) {
                return wrong(at, "use a-z, 0-9 and \"-\" in the name");
            }
            // `mediactl logs <name>` takes both.
            if services.iter().any(|service| service.name == name) {
                return wrong(at, "a service already has this name");
            }
            let source = raw.check(&at, directory, false)?;
            sources.insert(name, source);
        }
        let ignore = self
            .ignore
            .iter()
            .map(|text| pattern("logs.ignore", text))
            .collect::<Checked<_>>()?;
        Ok(Logs { ignore, sources })
    }
}

impl RawEncode {
    fn check(self) -> Checked<Vec<EncodeCause>> {
        self.causes
            .into_iter()
            .map(|raw| {
                Ok(EncodeCause {
                    pattern: pattern("encode.causes.match", &raw.r#match)?,
                    cause: raw.cause,
                })
            })
            .collect()
    }
}

impl RawGuard {
    fn check(self, services: &[Service]) -> Checked<Guard> {
        for (key, name, app) in [
            ("guard.tdarr", &self.tdarr, App::Tdarr),
            ("guard.plex", &self.plex, App::Plex),
        ] {
            let known = |name: &String| {
                services
                    .iter()
                    .any(|service| service.name == *name && service.app == app)
            };
            if name.as_ref().is_some_and(|name| !known(name)) {
                return wrong(key, format!("there is no {app} service with this name"));
            }
        }
        let percent = |key: &str, value: Option<f64>| match value {
            Some(value) if !(0.0..=100.0).contains(&value) => {
                wrong(key, "use a number from 0 to 100")
            }
            _ => Ok(value),
        };
        let max = percent("guard.max_cpu_percent", self.max_cpu_percent)?;
        let resume = percent("guard.resume_cpu_percent", self.resume_cpu_percent)?;
        if let (Some(max), Some(resume)) = (max, resume)
            && resume > max
        {
            return wrong(
                "guard.resume_cpu_percent",
                "it must not be above max_cpu_percent",
            );
        }
        Ok(Guard {
            quiet: seconds(
                "guard.quiet_seconds",
                self.quiet_seconds,
                Duration::from_mins(5),
            )?,
            interval: seconds(
                "guard.interval_seconds",
                self.interval_seconds,
                Duration::from_mins(1),
            )?,
            cpu_command: self
                .cpu_command
                .map(|argv| command("guard.cpu_command", argv))
                .transpose()?,
            refresh_plex: self
                .refresh_plex_seconds
                .map(|value| seconds("guard.refresh_plex_seconds", Some(value), Duration::ZERO))
                .transpose()?,
            max_cpu_percent: max,
            resume_cpu_percent: resume,
            cancel_running: self.cancel_running,
            tdarr: self.tdarr,
            plex: self.plex,
            node: self.node,
        })
    }
}

impl Service {
    /// Whether the config itself holds a secret of this service. A user name is not one.
    fn holds_secret(&self) -> bool {
        self.secrets
            .iter()
            .filter(|(field, _)| field.is_hidden())
            .map(|(_, reference)| reference)
            .chain(self.headers.values())
            .any(|reference| matches!(reference.source, SecretSource::Literal(_)))
    }
}

impl Config {
    fn holds_secret(&self) -> bool {
        self.all_services.iter().any(Service::holds_secret)
    }

    /// The services that commands may use, sorted by name.
    pub fn services(&self) -> impl Iterator<Item = &Service> {
        self.all_services.iter().filter(|service| service.enabled)
    }

    /// Also the disabled ones, for `init` and `secret`.
    #[must_use]
    pub fn all_services(&self) -> &[Service] {
        &self.all_services
    }

    /// The service with this name, whatever its type.
    pub fn service(&self, name: &str) -> Result<&Service> {
        self.services()
            .find(|service| service.name == name)
            .ok_or_else(|| {
                let names: Vec<&str> = self.services().map(|item| item.name.as_str()).collect();
                Error::not_configured("There is no service with this name").with_hint(
                    if names.is_empty() {
                        "No services are configured. Run: mediactl init".to_owned()
                    } else {
                        format!("Configured services: {}", names.join(", "))
                    },
                )
            })
    }

    /// The scope `one(type)`: the named service, else the only one, else the one with `default = true`.
    pub fn select_one(&self, apps: &[App], name: Option<&str>) -> Result<&Service> {
        if let Some(name) = name {
            return self.named(apps, name);
        }
        let matching: Vec<&Service> = self.of(apps);
        match matching.as_slice() {
            [] => Err(none_of(apps)),
            [only] => Ok(only),
            several => several
                .iter()
                .find(|service| service.is_default)
                .copied()
                .ok_or_else(|| {
                    let names: Vec<&str> = several.iter().map(|item| item.name.as_str()).collect();
                    Error::usage(format!("There is more than one {}", titles(apps)))
                        .with_hint(format!("Add --service with one of: {}", names.join(", ")))
                }),
        }
    }

    /// The scope `many(types)`: the named services, else all of those types.
    pub fn select_many(&self, apps: &[App], names: &[String]) -> Result<Vec<&Service>> {
        let mut selected: Vec<&Service> = if names.is_empty() {
            self.of(apps)
        } else {
            names
                .iter()
                .map(|name| self.named(apps, name))
                .collect::<Result<_>>()?
        };
        selected.sort_by(|a, b| a.name.cmp(&b.name));
        selected.dedup_by(|a, b| a.name == b.name);
        if selected.is_empty() {
            return Err(none_of(apps));
        }
        Ok(selected)
    }

    fn of(&self, apps: &[App]) -> Vec<&Service> {
        self.services()
            .filter(|service| apps.contains(&service.app))
            .collect()
    }

    fn named(&self, apps: &[App], name: &str) -> Result<&Service> {
        let service = self.service(name)?;
        if apps.contains(&service.app) {
            return Ok(service);
        }
        Err(Error::usage(format!(
            "{} is {}, and this command needs {}",
            service.name,
            service.app.title(),
            titles(apps)
        )))
    }
}

fn titles(apps: &[App]) -> String {
    let titles: Vec<&str> = apps.iter().map(|app| app.title()).collect();
    titles.join(" or ")
}

fn none_of(apps: &[App]) -> Error {
    let what = if apps.len() == App::ALL.len() {
        "No services are configured".to_owned()
    } else {
        format!("{} is not configured", titles(apps))
    };
    Error::not_configured(what).with_hint("Run: mediactl init")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::ErrorKind;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    const FULL: &str = r#"
version = 1
ca_file = "ca.pem"
[services.radarr]
url = "http://192.0.2.10:7878/radarr/"
api_key = { env = "RADARR_API_KEY" }
defaults = { profile = "HD-1080p", root_folder = "/movies" }
default = true
[services.radarr-4k]
url = "http://192.0.2.10:7879"
[services.films]
type = "sonarr"
url = "http://192.0.2.10:8989"
enabled = false
[services.transmission]
url = "http://192.0.2.10:9091/transmission/rpc"
username = "admin"
logs = { docker = "transmission", timeout_seconds = 5 }
stalled_after_seconds = 172800
[services.jackett]
url = "http://192.0.2.10:9117"
also_known_as = ["http://jackett:9117/"]
logs = "api"
[services.plex]
url = "https://plex.example.com"
headers = { CF-Access-Client-Id = { env = "CF_ID" } }
timeout_seconds = 10
timezone = "Europe/Amsterdam"
proxy = "socks5://192.0.2.1:1080"
plex_tv = false
[services.tdarr]
url = "http://192.0.2.10:8265"
[guard]
tdarr = "tdarr"
plex = "plex"
node = "gpu"
max_cpu_percent = 80
resume_cpu_percent = 60.5
cpu_command = ["cpu"]
refresh_plex_seconds = 900
[[encode.causes]]
match = "out of (memory|vram)"
cause = "The GPU has no memory left"
[logs]
ignore = ["^noise"]
[logs.sources.backup]
journald = "backup.service"
[logs.sources.pod]
kubernetes = { namespace = "media", target = "deployment/plex" }
[checks.nas]
command = ["ssh", "nas", "cat /proc/mdstat"]
"#;

    fn parsed(text: &str) -> Result<Config> {
        parse(text, Path::new("/c/config.toml"))
    }

    fn with_service(body: &str) -> Result<Config> {
        parsed(&format!(
            "version = 1\n[services.radarr]\nurl = \"http://h\"\n{body}\n"
        ))
    }

    #[test]
    fn reads_every_documented_key() {
        let config = parsed(FULL).unwrap();
        let radarr = config.service("radarr").unwrap();
        assert_eq!(radarr.url, "http://192.0.2.10:7878/radarr");
        assert_eq!(radarr.defaults.profile.as_deref(), Some("HD-1080p"));
        assert_eq!(radarr.ca_file.as_deref(), Some(Path::new("/c/ca.pem")));
        assert_eq!(config.service("radarr-4k").unwrap().app, App::Radarr);
        assert_eq!(
            config.service("films").unwrap_err().kind,
            ErrorKind::NotConfigured
        );
        assert_eq!(config.all_services().len(), 7);
        let plex = config.service("plex").unwrap();
        assert_eq!(plex.timeout, Duration::from_secs(10));
        assert!(!plex.plex_tv && plex.time_zone.is_some());
        let transmission = config.service("transmission").unwrap();
        assert_eq!(transmission.stalled_after, Duration::from_hours(48));
        assert_eq!(plex.stalled_after, Duration::from_hours(24), "the default");
        let jackett = config.service("jackett").unwrap();
        assert_eq!(jackett.also_known_as, ["http://jackett:9117"]);
        assert_eq!(jackett.logs.as_ref().unwrap().kind, LogSourceKind::Api);
        assert_eq!(config.guard.quiet, Duration::from_secs(300));
        assert_eq!(config.guard.max_cpu_percent, Some(80.0));
        assert!(config.encode_causes[0].pattern.is_match("out of vram"));
        assert_eq!(config.logs.sources.len(), 2);
        assert_eq!(config.checks["nas"].timeout, Duration::from_secs(60));
    }

    #[test]
    fn a_wrong_key_or_value_is_an_error_that_names_the_place() {
        for (body, place) in [
            ("apikey = \"x\"", "apikey"),
            ("token = \"x\"", "services.radarr.token"),
            ("plex_tv = true", "services.radarr.plex_tv"),
            ("timeout_seconds = 0", "services.radarr.timeout_seconds"),
            (
                "stalled_after_seconds = 60",
                "services.radarr.stalled_after_seconds",
            ),
            (
                "[services.transmission]\nurl = \"http://h\"\nstalled_after_seconds = 2592001",
                "services.transmission.stalled_after_seconds",
            ),
            ("timezone = \"Mars/Base\"", "services.radarr.timezone"),
            ("proxy = \"http://u:p@h\"", "services.radarr.proxy"),
            ("type = \"plexx\"", "services.radarr.type"),
            ("logs = { docker = \"-v\" }", "services.radarr.logs.docker"),
            (
                "logs = { docker = \"a\", journald = \"b\" }",
                "services.radarr.logs",
            ),
            ("headers = { Host = \"x\" }", "services.radarr.headers"),
            (
                "[services.films]\nurl = \"http://h\"",
                "services.films.type",
            ),
            ("[services.Radarr]\nurl = \"http://h\"", "services.Radarr"),
            ("[services.plex]\nurl = \"ftp://h\"", "services.plex.url"),
            (
                "default = true\n[services.radarr-2]\nurl = \"http://i\"\ndefault = true",
                "services",
            ),
            ("[guard]\nplex = \"radarr\"", "guard.plex"),
            ("[guard]\nmax_cpu_percent = 101", "guard.max_cpu_percent"),
            (
                "[guard]\nmax_cpu_percent = 10\nresume_cpu_percent = 20",
                "guard.resume_cpu_percent",
            ),
            ("[checks.nas]\ncommand = []", "checks.nas.command"),
            ("[logs]\nignore = [\"(\"]", "logs.ignore"),
            ("[logs.sources.radarr]\nfile = \"x\"", "logs.sources.radarr"),
            ("[logs.sources.x]\nkind = \"x\"", "line 4"),
        ] {
            let error = with_service(body).unwrap_err();
            assert_eq!(error.kind, ErrorKind::NotConfigured, "{body}");
            assert!(error.message.contains(place), "{body}: {}", error.message);
        }
        assert!(parsed("[services]").is_err(), "version is required");
        assert!(parsed("version = 2").is_err());
    }

    #[test]
    fn an_error_never_repeats_a_value() {
        for body in [
            "api_key = 5550123",
            "api_key = { value = \"hunter2\" }",
            "timeout_seconds = \"hunter2\"",
            "enabled = 5550123",
            "url = \"hunter2",
            "api_key = hunter2",
            "headers = \"hunter2\"",
            "logs = \"hunter2\"",
        ] {
            let error = format!("{:?}", with_service(body).unwrap_err());
            assert!(
                !error.contains("hunter2") && !error.contains("5550123"),
                "{error}"
            );
        }
        for url in ["http://user:hunter2@h", "hunter2", "http://h/?key=hunter2"] {
            assert!(!format!("{:?}", normalize_url(url).unwrap_err()).contains("hunter2"));
        }
    }

    #[test]
    fn a_literal_secret_needs_a_private_file() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("config.toml");
        for (line, allowed) in [
            ("api_key = \"literal\"", false),
            ("headers = { X-A = \"literal\" }", false),
            ("api_key = { env = \"A\" }", true),
        ] {
            fs::write(
                &path,
                format!("version = 1\n[services.radarr]\nurl = \"http://h\"\n{line}"),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(load(&path).is_ok(), allowed, "{line}");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            load(&path).unwrap();
        }
    }

    #[test]
    fn selection_follows_the_design() {
        let config = parsed(FULL).unwrap();
        let one = |apps: &[App], name| config.select_one(apps, name).map(|item| item.name.clone());
        assert_eq!(
            one(&[App::Radarr], None).unwrap(),
            "radarr",
            "the default one"
        );
        assert_eq!(one(&[App::Radarr], Some("radarr-4k")).unwrap(), "radarr-4k");
        assert_eq!(one(&[App::Plex], None).unwrap(), "plex", "the only one");
        assert_eq!(
            one(&[App::Radarr], Some("plex")).unwrap_err().kind,
            ErrorKind::Usage
        );
        assert_eq!(
            one(&[App::Sonarr], None).unwrap_err().kind,
            ErrorKind::NotConfigured
        );
        let two = parsed(
            "version = 1\n[services.plex]\nurl = \"http://a\"\n[services.plex-2]\nurl = \"http://b\"",
        )
        .unwrap();
        let error = two.select_one(&[App::Plex], None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Usage);
        assert!(error.hint.unwrap().contains("plex, plex-2"));

        let many = |names: &[&str]| {
            let names: Vec<String> = names.iter().map(ToString::to_string).collect();
            config
                .select_many(&[App::Radarr, App::Sonarr], &names)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.name.clone())
                        .collect::<Vec<_>>()
                })
        };
        assert_eq!(many(&[]).unwrap(), ["radarr", "radarr-4k"]);
        assert_eq!(many(&["radarr-4k", "radarr-4k"]).unwrap(), ["radarr-4k"]);
        assert_eq!(many(&["tdarr"]).unwrap_err().kind, ErrorKind::Usage);
        assert_eq!(many(&["nope"]).unwrap_err().kind, ErrorKind::NotConfigured);
    }
}
