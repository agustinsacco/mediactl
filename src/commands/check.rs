use std::time::Duration;

use serde_json::{Value, json};

use super::meta::{CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::{problem, problem_text};
use crate::core::child::{self, ChildSpec, Exit};
use crate::core::config::{Check, Config};
use crate::core::error::{EXIT_PROBLEMS_FOUND, Error, ErrorKind, Result};
use crate::core::files::directory_of;
use crate::core::output::{Outcome, list, printable};
use crate::core::runtime::{Runtime, in_parallel};
use crate::logs::append_tail;

const MAX_OUTPUT_BYTES: usize = 64 << 10;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "check",
    description: "Run the commands in [checks] of the config, all at the same time. Exits 20 when one fails",
    mutating: false,
    scope: Scope::None,
    output: Output::List {
        item: ITEM,
        also: &[field("ok", "boolean", "Whether every check passed")],
    },
    example: &["--output", "text"],
}];

const ITEM: &[Field] = &[
    field("name", "string", "The name in the config"),
    field(
        "passed",
        "boolean",
        "Whether it ended with exit code 0 in time",
    ),
    field(
        "exit_code",
        "integer|null",
        "null when it did not start, did not end in time, or was stopped by a signal",
    ),
    field("duration_seconds", "number", "How long it ran"),
    field(
        "output",
        "string",
        "Both outputs together. The last 64 KiB when there is more",
    ),
    field(
        "output_truncated",
        "boolean",
        "Whether the start of the output is missing",
    ),
    PROBLEM,
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Only these checks
    #[arg(value_name = "NAME")]
    names: Vec<String>,
}

/// What one command in `[checks]` did.
#[derive(Debug, Clone)]
pub struct CheckResult {
    pub name: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub duration: Duration,
    pub output: String,
    pub output_truncated: bool,
    /// Why there is no exit code.
    pub problem: Option<Error>,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let results = run_checks(runtime, &args.names)?;
    let ok = results.iter().all(|result| result.passed);
    let items: Vec<Value> = results.iter().map(item).collect();
    let text: Vec<String> = results.iter().map(shown).collect();
    let mut data = list(items, results.len());
    data["ok"] = ok.into();
    let exit = if ok { 0 } else { EXIT_PROBLEMS_FOUND };
    Ok(Outcome::new(data, text.join("\n")).with_exit(exit))
}

/// Runs the named checks, or all of them. `errors` uses it too.
pub fn run_checks(runtime: &Runtime, names: &[String]) -> Result<Vec<CheckResult>> {
    let checks = select(runtime.config()?, names)?;
    runtime.hide_all_secrets()?;
    let config_file = runtime.config_file()?;
    Ok(in_parallel(&checks, |(name, check)| {
        let mut output = Vec::new();
        let mut is_cut = false;
        let ended = child::run_streaming(
            &ChildSpec {
                argv: &check.command,
                env: &runtime.env,
                config_dir: directory_of(&config_file),
                timeout: check.timeout,
                max_output_bytes: 0,
            },
            &mut |_, chunk| is_cut |= append_tail(&mut output, chunk, MAX_OUTPUT_BYTES),
        );
        let (duration, exit) = match ended {
            Ok(ended) => (ended.duration, exit_code(ended.exit, check)),
            Err(error) => (Duration::ZERO, Err(error)),
        };
        CheckResult {
            name: (*name).to_owned(),
            passed: exit == Ok(0),
            exit_code: exit.as_ref().ok().copied(),
            duration,
            output: last_part(&output, is_cut),
            output_truncated: is_cut,
            problem: exit.err(),
        }
    }))
}

fn select<'c>(config: &'c Config, names: &[String]) -> Result<Vec<(&'c str, &'c Check)>> {
    if config.checks.is_empty() {
        return Err(
            Error::not_configured("There are no checks in the config").with_hint(
                "Add one, for example: [checks.disk] command = [\"df\", \"-h\", \"/srv\"]",
            ),
        );
    }
    let known: Vec<&str> = config.checks.keys().map(String::as_str).collect();
    if names.iter().any(|name| !known.contains(&name.as_str())) {
        return Err(Error::not_configured("There is no check with this name")
            .with_hint(format!("Configured checks: {}", known.join(", "))));
    }
    Ok(config
        .checks
        .iter()
        .filter(|(name, _)| names.is_empty() || names.contains(name))
        .map(|(name, check)| (name.as_str(), check))
        .collect())
}

fn exit_code(exit: Exit, check: &Check) -> Result<i32> {
    match exit {
        Exit::Code(code) => Ok(code),
        Exit::TimedOut => Err(Error::new(
            ErrorKind::Timeout,
            format!("The check did not end within {} s", check.timeout.as_secs()),
        )
        .with_hint("Set timeout_seconds of the check if it needs longer.")),
        Exit::Signal(signal) => Err(Error::new(
            ErrorKind::BadResponse,
            format!("Signal {signal} stopped the check"),
        )),
    }
}

/// The end of the output. The first line of a cut output can start inside a secret, which nothing would recognize.
fn last_part(output: &[u8], is_cut: bool) -> String {
    let mut part = &output[output.len().saturating_sub(MAX_OUTPUT_BYTES)..];
    if is_cut {
        let end = part.iter().position(|byte| *byte == b'\n');
        part = end.map_or(&[][..], |end| &part[end + 1..]);
    }
    String::from_utf8_lossy(part).trim_end().to_owned()
}

fn item(result: &CheckResult) -> Value {
    json!({
        "name": result.name,
        "passed": result.passed,
        "exit_code": result.exit_code,
        "duration_seconds": seconds(result.duration),
        "output": result.output,
        "output_truncated": result.output_truncated,
        "problem": problem(&result.problem.clone().map_or(Ok(()), Err)),
    })
}

fn seconds(duration: Duration) -> f64 {
    (duration.as_secs_f64() * 1000.0).round() / 1000.0
}

fn shown(result: &CheckResult) -> String {
    let word = if result.passed { "ok" } else { "FAIL" };
    let code = match result.exit_code {
        Some(0) | None => String::new(),
        Some(code) => format!("  exit_code={code}"),
    };
    let seconds = result.duration.as_secs_f64();
    let mut lines = vec![format!("{word}  {}  {seconds:.1}s{code}", result.name)];
    lines.extend(result.problem.as_ref().map(problem_text));
    if result.output_truncated {
        lines.push("    [the start is cut]".to_owned());
    }
    lines.extend(
        printable(&result.output)
            .lines()
            .map(|line| format!("    {line}")),
    );
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_output_starts_with_a_whole_line() {
        let mut output = b"password-that-starts-here\n".to_vec();
        output.resize(MAX_OUTPUT_BYTES + 10, b'x');
        output.extend_from_slice(b"\nlast\n");
        let shown = last_part(&output, true);
        assert!(shown.starts_with("xx") && shown.ends_with("x\nlast"));
        assert_eq!(
            last_part(&[b'x'; 10], true),
            "",
            "it is only a part of a line"
        );
        assert_eq!(last_part(b"one\ntwo\n", false), "one\ntwo");
    }
}
