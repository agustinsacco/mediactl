use std::ffi::OsString;
use std::io::{self, IsTerminal as _};
use std::process::ExitCode;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use mediactl::core::runtime::Host;

fn main() -> ExitCode {
    ExitCode::from(mediactl::guarded(|| {
        let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
        let (mut stdin, mut stdout, mut stderr) = (io::stdin(), io::stdout(), io::stderr());
        let mut host = Host {
            env: std::env::vars_os().collect(),
            stdin_is_terminal: stdin.is_terminal(),
            stdout_is_terminal: stdout.is_terminal(),
            stderr_is_terminal: stderr.is_terminal(),
            stdin: &mut stdin,
            stdout: &mut stdout,
            stderr: &mut stderr,
            read_hidden: &mut read_hidden,
            now: Timestamp::now,
            time_zone: TimeZone::system(),
            local_hosts: vec!["127.0.0.1".to_owned()],
        };
        mediactl::run(&argv, &mut host)
    }))
}

/// Fails when the echo of the terminal can't be turned off. It never falls back to a visible line.
fn read_hidden(question: &str) -> io::Result<String> {
    dialoguer::Password::new()
        .with_prompt(question.trim_end_matches([':', ' ']))
        .allow_empty_password(true)
        .report(false)
        .interact()
        .map_err(|dialoguer::Error::IO(error)| error)
}
