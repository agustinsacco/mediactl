//! Runs whole commands: in this process with `Home::run`, or as the real program with `Home::program`.
//!
//! Each run in this process also checks two promises, so no test has to repeat them: the JSON result has exactly the
//! declared fields, and no secret of the fakes is in the output.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::process::{Command, Output, Stdio};

use jiff::tz::TimeZone;
use mediactl::cli;
use mediactl::commands::meta::{CommandMeta, Field, Output as Declared};
use mediactl::core::runtime::Host;
use serde_json::Value;

use super::apps;
use super::home::Home;

#[derive(Debug)]
pub struct Run {
    pub code: u8,
    pub out: String,
    pub err: String,
    /// The JSON on stdout, else null.
    pub json: Value,
    /// The questions that were asked with a hidden answer.
    pub hidden_questions: Vec<String>,
}

impl Run {
    /// `error` of the last line of stderr.
    pub fn error(&self) -> Value {
        let line = self.err.lines().last().unwrap_or_default();
        let value: Value = serde_json::from_str(line)
            .unwrap_or_else(|_| panic!("no JSON error in {:?}", self.err));
        value["error"].clone()
    }

    pub fn kind(&self) -> String {
        self.error()["kind"].as_str().unwrap().to_owned()
    }

    pub fn hint(&self) -> String {
        self.error()["hint"].as_str().unwrap_or_default().to_owned()
    }

    /// The item of `items` with this service name.
    pub fn service(&self, name: &str) -> &Value {
        let mut items = self.json["items"].as_array().unwrap().iter();
        items
            .find(|item| item["service"] == name)
            .unwrap_or_else(|| panic!("no {name} in {}", self.json))
    }
}

/// What a person types, or what a pipe holds.
#[derive(Default)]
pub struct Input<'a> {
    pub stdin: &'a str,
    /// stdin and stderr are terminals. `stdin` holds the visible answers.
    pub is_person: bool,
    /// The answers without echo.
    pub hidden: Vec<&'a str>,
    pub stdout_is_terminal: bool,
    /// Where discovery looks. Without one it finds nothing on the ports of this machine.
    pub local_hosts: Vec<String>,
}

impl Home {
    pub fn run(&self, argv: &[&str]) -> Run {
        self.run_with(argv, Input::default())
    }

    /// Runs with this text on stdin, which is a pipe.
    pub fn pipe(&self, argv: &[&str], stdin: &str) -> Run {
        self.run_with(
            argv,
            Input {
                stdin,
                ..Input::default()
            },
        )
    }

    pub fn run_with(&self, argv: &[&str], input: Input<'_>) -> Run {
        let words: Vec<OsString> = argv.iter().map(OsString::from).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut hidden = input.hidden.iter();
        let mut hidden_questions = Vec::new();
        let code = mediactl::run(
            &words,
            &mut Host {
                env: self
                    .env()
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
                stdin: &mut input.stdin.as_bytes(),
                stdout: &mut out,
                stderr: &mut err,
                stdin_is_terminal: input.is_person,
                stdout_is_terminal: input.stdout_is_terminal,
                stderr_is_terminal: input.is_person,
                read_hidden: &mut |question| {
                    hidden_questions.push(question.to_owned());
                    hidden
                        .next()
                        .map(ToString::to_string)
                        .ok_or(io::ErrorKind::UnexpectedEof.into())
                },
                now: || "2026-06-15T12:00:00Z".parse().unwrap(),
                time_zone: TimeZone::UTC,
                local_hosts: input.local_hosts,
            },
        );
        let run = Run {
            code,
            out: String::from_utf8(out).unwrap(),
            err: String::from_utf8(err).unwrap(),
            json: Value::Null,
            hidden_questions,
        };
        let run = Run {
            json: serde_json::from_str(&run.out).unwrap_or_default(),
            ..run
        };
        check_no_secret(&run, argv);
        if matches!(code, 0 | 20 | 21) && !run.json.is_null() {
            check_declared_fields(&run.json, argv);
        }
        run
    }

    /// The real program with only the environment of this home.
    ///
    /// It looks for apps on this machine, so a test must not let it discover: a developer may run real ones.
    pub fn program(&self, argv: &[&str]) -> Command {
        let discovers =
            argv.contains(&"discover") || (argv.contains(&"init") && argv.contains(&"--yes"));
        assert!(
            !discovers || argv.contains(&"--no-discover"),
            "use Home::run for discovery"
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_mediactl"));
        command
            .args(argv)
            .env_clear()
            .envs(self.env())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }
}

/// Runs a command with this text on stdin.
pub fn feed(command: &mut Command, stdin: &str) -> Output {
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    // The program may end without reading it.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

fn check_no_secret(run: &Run, argv: &[&str]) {
    for secret in apps::SECRETS {
        assert!(
            !run.out.contains(secret),
            "{argv:?} printed a secret on stdout: {}",
            run.out
        );
        assert!(
            !run.err.contains(secret),
            "{argv:?} printed a secret on stderr: {}",
            run.err
        );
    }
}

fn check_declared_fields(data: &Value, argv: &[&str]) {
    let words: Vec<&str> = argv
        .iter()
        .copied()
        .filter(|word| !word.starts_with('-'))
        .collect();
    let is_called = |meta: &&CommandMeta| {
        let name: Vec<&str> = meta.name.split(' ').collect();
        words.starts_with(&name)
    };
    let Some(meta) = cli::metadata().find(is_called) else {
        return;
    };
    match meta.output {
        Declared::Any => {}
        Declared::Object(fields) => check_object(meta.name, data, fields.iter()),
        Declared::List { item, also } => {
            const LIST: &[Field] = &[
                mediactl::commands::meta::field("items", "array", ""),
                mediactl::commands::meta::field("total", "integer", ""),
                mediactl::commands::meta::field("truncated", "boolean", ""),
            ];
            check_object(meta.name, data, LIST.iter().chain(also));
            for entry in data["items"].as_array().unwrap() {
                check_object(meta.name, entry, item.iter());
            }
        }
    }
}

fn check_object<'f>(command: &str, data: &Value, fields: impl Iterator<Item = &'f Field>) {
    let mut found: Vec<&String> = data.as_object().unwrap().keys().collect();
    for field in fields {
        let value = data
            .get(field.name)
            .unwrap_or_else(|| panic!("{command}: {} is missing in {data}", field.name));
        assert!(
            field.kind.split('|').any(|kind| is_of_kind(value, kind)),
            "{command}: {} is not {}: {value}",
            field.name,
            field.kind
        );
        if let (Some(text), false) = (value.as_str(), field.values.is_empty()) {
            assert!(
                field.values.contains(&text),
                "{command}: {} can't be {text}",
                field.name
            );
        }
        found.retain(|name| *name != field.name);
    }
    assert!(
        found.is_empty(),
        "{command}: {found:?} are not in the metadata"
    );
}

fn is_of_kind(value: &Value, kind: &str) -> bool {
    match kind {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        other => panic!("{other} is not a kind of JSON value"),
    }
}
