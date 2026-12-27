use clap_complete::{Shell, generate};
use serde_json::json;

use super::meta::{CommandMeta, Output, Scope, field};
use crate::cli;
use crate::core::error::Result;
use crate::core::output::Outcome;
use crate::core::runtime::Runtime;

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "completions",
    description: "Print a completion script for a shell, also in a pipe. For bash: source <(mediactl completions bash)",
    mutating: false,
    scope: Scope::None,
    output: Output::Document(&[
        field("shell", "string", "The shell"),
        field("script", "string", "The script"),
    ]),
    example: &["bash"],
}];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The shell
    shell: Shell,
}

pub fn run(args: &Args, _runtime: &Runtime) -> Result<Outcome> {
    let mut script = Vec::new();
    generate(args.shell, &mut cli::command(), "mediactl", &mut script);
    let script = String::from_utf8_lossy(&script).into_owned();
    let data = json!({ "shell": args.shell.to_string(), "script": script });
    Ok(Outcome::new(data, script))
}
