//! One command group is one file: its clap arguments, its metadata and its run function.
//!
//! To add one: a `pub mod` line here, and a line in `command_groups!` in `src/cli.rs`.

pub mod meta;

// Setup
pub mod discover;
pub mod doctor;
pub mod init;
pub mod secret;

// Look
pub mod status;

// Download

// Plex

// Encode

// Settings as code

// Tool
pub mod api;
pub mod completions;
pub mod schema;
pub mod skill;

use serde_json::{Value, json};

use crate::core::error::{Error, Result};
use crate::core::output::line;

/// `--service` of a command with the scope `one`.
#[derive(Debug, Clone, clap::Args)]
pub struct OneService {
    /// The service to use, when there is more than one of its type
    #[arg(long, value_name = "NAME")]
    pub service: Option<String>,
}

/// `--service` of a command with the scope `many`.
#[derive(Debug, Clone, clap::Args)]
pub struct ManyServices {
    /// Only this service. Repeat for more
    #[arg(long = "service", value_name = "NAME")]
    pub services: Vec<String>,
}

/// `problem` of an item: `null`, or the error.
pub fn problem<T>(result: &Result<T>) -> Value {
    result.as_ref().err().map_or(Value::Null, Error::to_value)
}

/// An entry of `services` in a list that comes from several services.
pub fn service_entry<T>(service: &crate::core::config::Service, result: &Result<T>) -> Value {
    json!({ "service": service.name, "type": service.app.as_str(), "problem": problem(result) })
}

/// The lines of a problem in a text result.
pub fn problem_text(error: &Error) -> String {
    // The message can hold the words of an app. They must not make a line of their own.
    let message = line(&error.message);
    match &error.hint {
        Some(hint) => format!("  ! {message}\n    {}", line(hint)),
        None => format!("  ! {message}"),
    }
}
