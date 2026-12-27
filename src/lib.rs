//! mediactl as a library, so that tests can run a whole command in their own process.

pub mod adapters;
pub mod cli;
pub mod commands;
pub mod core;
pub mod discovery;

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::panic::{self, AssertUnwindSafe, Location};

use cli::Parsed;
use core::error::Result;
use core::runtime::{Host, Runtime};

/// Runs one command and returns its exit code. `argv` starts after the program name.
pub fn run(argv: &[OsString], host: &mut Host<'_>) -> u8 {
    let (format, format_error) = cli::requested_format(argv, &host.env);
    let runtime = Runtime::new(host, format);
    for field in cli::metadata().flat_map(|meta| meta.output.fields()) {
        runtime.redactor.keep_words(field.values);
    }
    let result = match format_error {
        Some(error) => Err(error),
        None => execute(argv, &runtime),
    };
    result.unwrap_or_else(|error| {
        runtime.print_error(&error);
        error.kind.exit_code()
    })
}

fn execute(argv: &[OsString], runtime: &Runtime) -> Result<u8> {
    match cli::parse(argv)? {
        Parsed::Text(text) => runtime.print(&text).map(|()| 0),
        Parsed::Command(command) => {
            let outcome = command.run(runtime)?;
            runtime.emit(&outcome)?;
            match outcome.error {
                Some(error) => Err(error),
                None => Ok(outcome.exit),
            }
        }
    }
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
