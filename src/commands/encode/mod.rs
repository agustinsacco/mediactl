//! `encode`: what Tdarr does, its pause, its failures, and the guard that keeps a node idle while Plex transcodes.

mod control;
mod errors;
mod guard;
mod retry;
mod status;

pub use errors::{FailedEncode, failed_since};
pub use guard::{GuardWarning, guarded_tdarr, warnings_since};

use super::meta::{CommandMeta, Field, Output, PROBLEM, Scope, field};
use super::{Limit, OneService, SINCE};
use crate::adapters::tdarr::TdarrClient;
use crate::core::app::App;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::output::Outcome;
use crate::core::runtime::Runtime;

const TDARR: Scope = Scope::One(&[App::Tdarr]);

pub const METADATA: &[CommandMeta] = &[
    CommandMeta {
        name: "encode status",
        description: "Show the pause, the nodes with their workers, the libraries with the space saved, the latest failed jobs, and what the guard holds",
        mutating: false,
        scope: TDARR,
        output: Output::Object(status::OUTPUT),
        example: &["--output", "text"],
    },
    CommandMeta {
        name: "encode pause",
        description: "Pause all encodes: the global switch and every connected node. Jobs that run go on to their end. The guard does not undo it",
        mutating: true,
        scope: TDARR,
        output: Output::Object(control::OUTPUT),
        example: &[],
    },
    CommandMeta {
        name: "encode resume",
        description: "Resume all encodes: the global switch and every connected node. The guard forgets its pause, and can make a new one while Plex transcodes",
        mutating: true,
        scope: TDARR,
        output: Output::Object(control::OUTPUT),
        example: &[],
    },
    CommandMeta {
        name: "encode errors",
        description: "List failed encodes with a one-line cause: first every file that is still in error, whatever its age, then the other failed jobs since --since. An old Tdarr has no list of jobs, and then only files in error are here",
        mutating: false,
        scope: TDARR,
        output: Output::List {
            item: errors::ITEM,
            also: &[],
        },
        example: &["--since", "7d"],
    },
    CommandMeta {
        name: "encode job",
        description: "Show the report of one job: the lines that matter, or all of it with --full. The IDs are in `encode errors` and `encode status`",
        mutating: false,
        scope: TDARR,
        output: Output::Object(errors::JOB_OUTPUT),
        example: &["YcZ90Sr"],
    },
    CommandMeta {
        name: "encode retry",
        description: "Queue a file again whose encode failed. Takes the id or the file of an item of `encode errors`. It changes nothing for a file that is not in error, that Tdarr works on, or that is not in the library",
        mutating: true,
        scope: TDARR,
        output: Output::Object(retry::OUTPUT),
        example: &["YcZ90Sr"],
    },
    CommandMeta {
        name: "encode guard",
        description: "Keep one Tdarr node idle while Plex transcodes: one pass, or a loop with --watch. [guard] in the config names the services and the node. It controls only that node, and never undoes a pause that it did not make. Without --watch, run it every minute",
        mutating: true,
        // It has no --service.
        scope: Scope::None,
        output: Output::Object(guard::OUTPUT),
        example: &[],
    },
];

/// See and control the encodes in Tdarr
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: EncodeCommand,
}

#[derive(Debug, clap::Subcommand)]
enum EncodeCommand {
    Status(OneService),
    Pause(OneService),
    Resume(OneService),
    Errors(ErrorsArgs),
    Job(JobArgs),
    Retry(RetryArgs),
    Guard(guard::Args),
}

#[derive(Debug, clap::Args)]
struct ErrorsArgs {
    #[arg(long, value_name = "TIME", help = SINCE, default_value = "7d")]
    since: String,
    #[command(flatten)]
    limit: Limit<{ errors::DEFAULT_LIMIT }>,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct JobArgs {
    // An ID of Tdarr can start with a hyphen.
    /// The ID of the job, from `encode errors`
    #[arg(value_name = "ID", allow_hyphen_values = true)]
    id: String,
    /// The whole report
    #[arg(long)]
    full: bool,
    #[command(flatten)]
    scope: OneService,
}

#[derive(Debug, clap::Args)]
struct RetryArgs {
    /// The id or the file, from `encode errors`
    #[arg(value_name = "ID_OR_FILE", allow_hyphen_values = true)]
    item: String,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        EncodeCommand::Status(scope) => status::run(runtime, selected(scope, runtime)?),
        EncodeCommand::Pause(scope) => control::run(runtime, selected(scope, runtime)?, true),
        EncodeCommand::Resume(scope) => control::run(runtime, selected(scope, runtime)?, false),
        EncodeCommand::Errors(args) => {
            let service = selected(&args.scope, runtime)?;
            errors::run(runtime, service, &args.since, args.limit.limit)
        }
        EncodeCommand::Job(args) => {
            let service = selected(&args.scope, runtime)?;
            errors::show_job(
                &TdarrClient::new(runtime, service)?,
                runtime,
                &args.id,
                args.full,
            )
        }
        EncodeCommand::Retry(args) => {
            let service = selected(&args.scope, runtime)?;
            retry::run(&TdarrClient::new(runtime, service)?, &args.item)
        }
        EncodeCommand::Guard(args) => guard::run(args, runtime),
    }
}

fn selected<'r>(scope: &OneService, runtime: &'r Runtime) -> Result<&'r Service> {
    runtime
        .config()?
        .select_one(&[App::Tdarr], scope.service.as_deref())
}
