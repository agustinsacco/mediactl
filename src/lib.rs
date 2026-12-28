//! mediactl as a library, so that tests can run a whole command in their own process.

pub mod adapters;
pub mod cli;
pub mod commands;
pub mod core;
pub mod discovery;
pub mod logs;
pub mod settings;

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::panic::{self, AssertUnwindSafe, Location};

use cli::{Parsed, RequestedFormat};
use core::error::{Error, Result};
use core::output::Outcome;
use core::runtime::{Host, Runtime};

/// Runs one command and returns its exit code. `argv` starts after the program name.
pub fn run(argv: &[OsString], host: &mut Host<'_>) -> u8 {
    let requested = cli::requested_format(argv, &host.env);
    let mut runtime = Runtime::new(host, requested.format);
    // All at once: each call builds the pattern again.
    let fields = cli::metadata().flat_map(|meta| meta.output.fields());
    runtime
        .redactor
        .keep_words(fields.flat_map(|field| field.values));
    let result = match &requested.error {
        Some(error) => Err(error.clone()),
        None => execute(argv, &requested, &mut runtime),
    };
    result.unwrap_or_else(|error| fail(&error, &runtime))
}

fn execute(
    argv: &[OsString],
    requested: &RequestedFormat,
    runtime: &mut Runtime<'_>,
) -> Result<u8> {
    match cli::parse(argv)? {
        Parsed::Text(text) => runtime.print(&text).map(|()| 0),
        Parsed::Command(command) => {
            if command.gives_document() && !requested.is_json_flag() {
                runtime.print_results_as_text();
            }
            Ok(finish(&command.run(runtime)?, runtime))
        }
    }
}

/// Prints a result and returns the exit code. The error of a `partial` result comes after what was done.
pub fn finish(outcome: &Outcome, runtime: &Runtime) -> u8 {
    if !outcome.is_nothing()
        && let Err(error) = runtime.emit(outcome)
    {
        return fail(&error, runtime);
    }
    match &outcome.error {
        Some(error) => fail(error, runtime),
        None => outcome.exit,
    }
}

fn fail(error: &Error, runtime: &Runtime) -> u8 {
    runtime.print_error(error);
    error.kind.exit_code()
}

/// Runs `work`, and turns a panic into exit code 1. The message of a panic can hold data, so only its place is shown.
pub fn guarded(work: impl FnOnce() -> u8) -> u8 {
    panic::set_hook(Box::new(|info| {
        // Nothing can be done when stderr is closed.
        let _ = writeln!(io::stderr(), "{}", panic_line(info.location()));
    }));
    panic::catch_unwind(AssertUnwindSafe(work)).unwrap_or(1)
}

fn panic_line(location: Option<&Location<'_>>) -> String {
    match location {
        Some(place) => format!("internal error at {}:{}", place.file(), place.line()),
        None => "internal error at an unknown place".to_owned(),
    }
}
