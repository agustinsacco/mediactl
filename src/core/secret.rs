//! Where a secret lives, how it is read, and the private store that `secret set` writes.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::general_purpose::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use regex::Regex;
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};

use super::child::{self, ChildSpec, Exit, SECRET_TIMEOUT};
use super::error::{Error, Result};
use super::files::{self, ConfigLock, Env, MAX_FILE_BYTES, read_limited};
use super::redact::{Redactor, STRONG_SECRET_CHARS};

const MAX_OUTPUT_BYTES: usize = 4 << 20;
pub const MAX_SECRET_BYTES: usize = 64 << 10;
const REF_FORMS: &str = "Use env:NAME, file:/path or {\"command\":[\"op\",\"read\",\"...\"]}. To store a value, use: mediactl secret set";

/// A value that never prints. Making one registers it with the redactor, so it can't be used before that.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Arc<str>);

impl Secret {
    #[must_use]
    pub fn new(value: &str, redactor: &Redactor) -> Self {
        redactor.add(value);
        Self(value.into())
    }

    /// A user name. It may be shown, and it is often an ordinary word.
    #[must_use]
    pub fn visible(value: &str) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_weak(&self) -> bool {
        self.0.chars().count() < STRONG_SECRET_CHARS
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum SecretSource {
    /// The secret itself, in the config.
    Literal(String),
    Env(String),
    File(PathBuf),
    Command(Vec<String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    #[default]
    Text,
    Base64,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SecretRef {
    pub source: SecretSource,
    /// The first group of this pattern is the secret, else the whole match.
    pub pattern: Option<String>,
    pub encoding: Encoding,
}

impl fmt::Debug for SecretRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "SecretRef({})", self.kind())
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        // Through a Value, because serde's own messages would repeat the secret.
        let value = Value::deserialize(deserializer)?;
        Self::from_value(&value).map_err(serde::de::Error::custom)
    }
}

impl SecretRef {
    #[must_use]
    pub fn new(source: SecretSource) -> Self {
        Self {
            source,
            pattern: None,
            encoding: Encoding::Text,
        }
    }

    /// Reads one of the documented forms. The error never repeats the input.
    pub fn from_value(value: &Value) -> std::result::Result<Self, String> {
        match value {
            Value::String(text) if !text.is_empty() => {
                Ok(Self::new(SecretSource::Literal(text.clone())))
            }
            Value::Object(fields) => Self::from_fields(fields),
            _ => Err(
                "a secret is a text that is not empty, or a table with env, file or command".into(),
            ),
        }
    }

    fn from_fields(fields: &Map<String, Value>) -> std::result::Result<Self, String> {
        let known = ["env", "file", "command", "match", "encoding"];
        if fields.keys().any(|key| !known.contains(&key.as_str())) {
            return Err(
                "a secret table has only env, file or command, plus match and encoding".into(),
            );
        }
        let text = |key: &str| match fields.get(key) {
            None => Ok(None),
            Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
            Some(_) => Err(format!("{key} must be a text that is not empty")),
        };
        let command = match fields.get("command") {
            None => None,
            Some(value) => Some(
                serde_json::from_value::<Vec<String>>(value.clone())
                    .ok()
                    .filter(|argv| argv.first().is_some_and(|program| !program.is_empty()))
                    .ok_or("command must be a list of texts: the program and its arguments")?,
            ),
        };
        let source = match (text("env")?, text("file")?, command) {
            (Some(name), None, None) => SecretSource::Env(name),
            (None, Some(path), None) => SecretSource::File(path.into()),
            (None, None, Some(argv)) => SecretSource::Command(argv),
            _ => return Err("a secret table needs exactly one of env, file and command".into()),
        };
        let pattern = text("match")?;
        if let Some(pattern) = &pattern {
            Regex::new(pattern).map_err(|_| "match is not a valid regular expression")?;
        }
        let encoding = match text("encoding")?.as_deref() {
            None | Some("text") => Encoding::Text,
            Some("base64") => Encoding::Base64,
            Some(_) => return Err("encoding must be text or base64".into()),
        };
        Ok(Self {
            source,
            pattern,
            encoding,
        })
    }

    /// Reads the value of `--secret-ref`. It never takes the secret itself, because other users can see argv.
    pub fn from_flag(text: &str) -> Result<Self> {
        let value = if let Some(name) = text.strip_prefix("env:") {
            json!({ "env": name })
        } else if let Some(path) = text.strip_prefix("file:") {
            json!({ "file": path })
        } else {
            serde_json::from_str(text).unwrap_or_default()
        };
        if !value.is_object() {
            return Err(Error::usage("This is not a secret reference").with_hint(REF_FORMS));
        }
        Self::from_value(&value).map_err(|problem| Error::usage(problem).with_hint(REF_FORMS))
    }

    /// The table form, as it is written to the config. `None` for a literal.
    #[must_use]
    pub fn to_value(&self) -> Option<Value> {
        let mut value = match &self.source {
            SecretSource::Literal(_) => return None,
            SecretSource::Env(name) => json!({ "env": name }),
            SecretSource::File(path) => json!({ "file": path }),
            SecretSource::Command(argv) => json!({ "command": argv }),
        };
        if let Some(pattern) = &self.pattern {
            value["match"] = pattern.as_str().into();
        }
        if self.encoding == Encoding::Base64 {
            value["encoding"] = "base64".into();
        }
        Some(value)
    }

    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self.source {
            SecretSource::Literal(_) => "config",
            SecretSource::Env(_) => "env",
            SecretSource::File(_) => "file",
            SecretSource::Command(_) => "command",
        }
    }

    /// Where it is, without its value. Arguments of a command are left out: they could hold a secret.
    #[must_use]
    pub fn place(&self) -> Option<String> {
        match &self.source {
            SecretSource::Literal(_) => None,
            SecretSource::Env(name) => Some(name.clone()),
            SecretSource::File(path) => Some(path.display().to_string()),
            SecretSource::Command(argv) => argv.first().cloned(),
        }
    }

    /// Reads the secret. `label` is `<service>.<field>`, for messages.
    pub fn read(&self, label: &str, env: &Env, config_dir: &Path) -> Result<String> {
        let raw = match &self.source {
            SecretSource::Literal(value) => return Ok(value.clone()),
            SecretSource::Env(name) => env
                .get(name)
                .ok_or_else(|| no_value(label, &format!("the variable {name} is not set")))?
                .to_owned(),
            SecretSource::File(path) => read_file(label, &config_dir.join(path))?,
            SecretSource::Command(argv) => run_command(label, argv, env, config_dir)?,
        };
        self.extract(label, &raw)
    }

    fn extract(&self, label: &str, raw: &str) -> Result<String> {
        let problem = |text: &str| no_value(label, text);
        let matched = match &self.pattern {
            None => raw.to_owned(),
            Some(pattern) => Regex::new(pattern)
                .ok()
                .and_then(|pattern| pattern.captures(raw))
                .and_then(|found| found.get(1).or_else(|| found.get(0)))
                .map(|found| found.as_str().to_owned())
                .ok_or_else(|| problem("the pattern in match finds nothing"))?,
        };
        let decoded = match self.encoding {
            Encoding::Text => matched,
            Encoding::Base64 => {
                decode_base64(&matched).ok_or_else(|| problem("the value is not Base64 text"))?
            }
        };
        let value = decoded.trim_end_matches(['\r', '\n']);
        if value.is_empty() {
            return Err(problem("the secret is empty"));
        }
        if value.len() > MAX_SECRET_BYTES {
            return Err(problem("the value is too large for a secret"));
        }
        Ok(value.to_owned())
    }
}

fn decode_base64(text: &str) -> Option<String> {
    let config =
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent);
    let compact: String = text.split_whitespace().collect();
    let bytes = GeneralPurpose::new(&alphabet::STANDARD, config)
        .decode(compact)
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// The login of a service as an app expects it in a header. Each part of it is hidden from now on.
#[must_use]
pub fn basic_login(
    user: Option<&Secret>,
    password: Option<&Secret>,
    redactor: &Redactor,
) -> Secret {
    let part = |secret: Option<&Secret>| secret.map_or("", Secret::expose).to_owned();
    let login = Secret::new(&format!("{}:{}", part(user), part(password)), redactor);
    let basic = Secret::new(&STANDARD.encode(login.expose()), redactor);
    Secret::new(&format!("Basic {}", basic.expose()), redactor)
}

/// A header of the config can hold a scheme before the secret, and a log can have the secret without it.
pub fn hide_header(value: &str, redactor: &Redactor) {
    redactor.add(value);
    let Some((scheme, secret)) = value.trim().split_once(' ') else {
        return;
    };
    if scheme.eq_ignore_ascii_case("bearer") {
        redactor.add(secret.trim());
    } else if scheme.eq_ignore_ascii_case("basic") {
        redactor.add(secret.trim());
        if let Some(login) = decode_base64(secret) {
            redactor.add(&login);
            if let Some((_, password)) = login.split_once(':') {
                redactor.add(password);
            }
        }
    }
}

/// `label` never stands before a colon: the redactor takes what follows `api_key:` for a secret.
fn no_value(label: &str, reason: &str) -> Error {
    Error::not_configured(format!("There is no value for {label}, because {reason}"))
}

fn read_file(label: &str, path: &Path) -> Result<String> {
    let problem = |text: &str| no_value(label, &format!("{} {text}", path.display()));
    let unreadable = |error: io::Error| problem(&format!("can't be read ({})", error.kind()));
    let file = File::open(path).map_err(unreadable)?;
    let bytes = read_limited(file, MAX_FILE_BYTES)
        .map_err(unreadable)?
        .ok_or_else(|| problem("is too large"))?;
    String::from_utf8(bytes).map_err(|_| problem("is not a text file"))
}

/// The output could hold the secret, so a failure shows only how the program ended.
fn run_command(label: &str, argv: &[String], env: &Env, config_dir: &Path) -> Result<String> {
    let program = argv.first().map(String::as_str).unwrap_or_default();
    let output = child::run(&ChildSpec {
        argv,
        env,
        config_dir,
        timeout: SECRET_TIMEOUT,
        max_output_bytes: MAX_OUTPUT_BYTES,
    })?;
    let problem = match output.exit {
        Exit::Code(0) if output.truncated => "printed too much".to_owned(),
        Exit::Code(0) => {
            return String::from_utf8(output.stdout)
                .map_err(|_| no_value(label, &format!("the output of {program} is not text")));
        }
        Exit::Code(code) => format!("ended with exit code {code}"),
        Exit::Signal(signal) => format!("was stopped by signal {signal}"),
        Exit::TimedOut => format!("did not end within {} s", SECRET_TIMEOUT.as_secs()),
    };
    Err(no_value(label, &format!("the command {program} {problem}"))
        .with_hint("Run the command yourself to see its message. mediactl does not show it."))
}

/// The variable that is read when the config has no reference: `MEDIACTL_RADARR_4K_API_KEY`.
#[must_use]
pub fn env_name(service: &str, field: &str) -> String {
    format!("MEDIACTL_{service}_{field}")
        .to_uppercase()
        .replace('-', "_")
}

#[must_use]
pub fn store_path(config_file: &Path) -> PathBuf {
    config_file.with_file_name("secrets.json")
}

/// The secrets that `secret set` stored, by `<service>.<field>`.
pub type Store = BTreeMap<String, String>;

pub fn read_store(config_file: &Path) -> Result<Store> {
    let path = store_path(config_file);
    let Some(file) = files::read_trusted(&path)? else {
        return Ok(Store::new());
    };
    file.require_private()?;
    serde_json::from_str(&file.text).map_err(|_| {
        Error::not_configured(format!("{} is not a valid secret store", path.display()))
    })
}

/// Reads, changes and writes the store under the lock. Returns whether it changed.
pub fn change_store(
    _lock: &ConfigLock,
    config_file: &Path,
    change: impl FnOnce(&mut Store),
) -> Result<bool> {
    let before = read_store(config_file)?;
    let mut after = before.clone();
    change(&mut after);
    if after == before {
        return Ok(false);
    }
    let text = format!("{:#}\n", json!(after));
    files::write_atomic(&store_path(config_file), text.as_bytes())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::ErrorKind;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    fn env() -> Env {
        [("OTHER", "from-env"), ("PATH", "/usr/bin:/bin")]
            .into_iter()
            .collect()
    }

    fn read(value: &Value, directory: &Path) -> Result<String> {
        SecretRef::from_value(value)
            .unwrap()
            .read("radarr.api_key", &env(), directory)
    }

    #[test]
    fn reads_each_form() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("config.xml"),
            "<C>\n<ApiKey>from-file</ApiKey></C>",
        )
        .unwrap();
        fs::write(directory.path().join("spaces"), " keep me \r\n").unwrap();
        for (value, expected) in [
            (json!("literal"), "literal"),
            (json!({"env": "OTHER"}), "from-env"),
            (
                json!({"file": "config.xml", "match": "<ApiKey>([^<]+)"}),
                "from-file",
            ),
            (json!({"file": "spaces"}), " keep me "),
            (
                json!({"command": ["printf", "ZnJvbS1jbWQK"], "encoding": "base64"}),
                "from-cmd",
            ),
            (
                json!({"command": ["printf", "%s", "$(id); `id`"]}),
                "$(id); `id`",
            ),
        ] {
            assert_eq!(read(&value, directory.path()).unwrap(), expected, "{value}");
        }
    }

    #[test]
    fn a_missing_secret_is_not_configured() {
        let directory = tempfile::tempdir().unwrap();
        for value in [
            json!({"env": "MISSING"}),
            json!({"file": "missing"}),
            json!({"env": "OTHER", "match": "nothing"}),
            json!({"env": "OTHER", "encoding": "base64"}),
            json!({"command": ["true"]}),
        ] {
            let error = read(&value, directory.path()).unwrap_err();
            assert_eq!(error.kind, ErrorKind::NotConfigured, "{value}");
        }
    }

    #[test]
    fn the_output_of_a_failed_command_is_never_repeated() {
        let value = json!({"command": ["sh", "-c", "echo hush; echo hush >&2; exit 3"]});
        let error = read(&value, Path::new("/")).unwrap_err();
        assert!(error.message.contains("exit code 3"));
        assert!(!format!("{error:?}").contains("hush"));
    }

    #[test]
    fn a_source_that_is_too_large_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("big");
        let message = |value: Value| read(&value, directory.path()).unwrap_err().message;
        let write = |bytes: usize| fs::write(&path, "x".repeat(bytes)).unwrap();
        write(MAX_SECRET_BYTES);
        assert!(read(&json!({"file": "big"}), directory.path()).is_ok());
        write(MAX_SECRET_BYTES + 1);
        assert!(message(json!({"file": "big"})).contains("the value is too large for a secret"));

        let limit = usize::try_from(MAX_FILE_BYTES).unwrap();
        // The secret of a large file is found by its pattern.
        write(limit);
        let first = json!({"file": "big", "match": "^x{20}"});
        assert!(read(&first, directory.path()).is_ok());
        write(limit + 1);
        assert!(message(first).contains("is too large"));
        let command = json!({"command": ["cat", path.to_str().unwrap()], "match": "^x{20}"});
        assert!(message(command.clone()).contains("printed too much"));
        write(limit);
        assert!(read(&command, directory.path()).is_ok());
    }

    #[test]
    fn a_wrong_reference_never_repeats_the_input() {
        for value in [
            json!(""),
            json!(12345),
            json!({"env": "A", "file": "B"}),
            json!({"hunter2": "x"}),
            json!({"env": "A", "encoding": "hunter2"}),
            json!({"env": "A", "match": "hunter2("}),
            json!({"command": []}),
        ] {
            let problem = SecretRef::from_value(&value).unwrap_err();
            assert!(
                !problem.contains("hunter2") && !problem.contains("12345"),
                "{problem}"
            );
        }
        let error = SecretRef::from_flag("hunter2").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Usage);
        assert!(!format!("{error:?}").contains("hunter2"));
        assert!(
            SecretRef::from_flag("\"hunter2\"").is_err(),
            "a literal is not a reference"
        );
    }

    #[test]
    fn a_flag_and_its_written_form_are_the_same() {
        for flag in [
            "env:A",
            "file:/run/secrets/a",
            r#"{"command":["op","read"],"match":"k=(.+)","encoding":"base64"}"#,
        ] {
            let reference = SecretRef::from_flag(flag).unwrap();
            let written = reference.to_value().unwrap();
            assert_eq!(
                SecretRef::from_value(&written).unwrap(),
                reference,
                "{flag}"
            );
        }
    }

    #[test]
    fn debug_output_has_no_value() {
        let secret = Secret::new("hunter2-long", &Redactor::new());
        let literal = SecretRef::from_value(&json!("hunter2-long")).unwrap();
        assert!(!format!("{secret:?} {literal:?}").contains("hunter2"));
    }

    #[test]
    fn the_store_is_private_and_an_open_one_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let config = directory.path().join("config.toml");
        let lock = ConfigLock::acquire(&config).unwrap();
        let set = |value: &str| {
            change_store(&lock, &config, |store| {
                store.insert("radarr.api_key".into(), value.into());
            })
        };
        assert!(set("one").unwrap());
        assert!(!set("one").unwrap());
        assert_eq!(read_store(&config).unwrap()["radarr.api_key"], "one");
        let path = store_path(&config);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_store(&config).unwrap_err().kind,
            ErrorKind::InsecureConfig
        );
    }

    #[test]
    fn env_names_are_upper_case() {
        assert_eq!(
            env_name("radarr-4k", "api_key"),
            "MEDIACTL_RADARR_4K_API_KEY"
        );
    }
}
