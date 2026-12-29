//! The only place that starts another program: secret commands, checks, log sources, `docker` and `kubectl`.
//!
//! There is no shell. The program gets no input, no `MEDIACTL_*` variable, and a time limit that always holds.

use std::io::{self, Read};
use std::ops::ControlFlow;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;

use super::error::{Error, ErrorKind, Result};
use super::files::Env;
use super::interrupt::{self, Hold};

pub const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
pub const SECRET_TIMEOUT: Duration = Duration::from_secs(30);

/// The pause before each further SIGKILL to a group.
const KILL_PAUSES: [Duration; 2] = [Duration::from_millis(2), Duration::from_millis(10)];

pub struct ChildSpec<'a> {
    /// The program and its arguments, exactly as they are passed on.
    pub argv: &'a [String],
    /// `Runtime::child_env`, except for the command of a secret.
    pub env: &'a Env,
    /// `./script` in a config means a file beside the config, never one in the current directory.
    pub config_dir: &'a Path,
    pub timeout: Duration,
    /// For `run`: more output than this is read and dropped. `run_streaming` keeps none.
    pub max_output_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
    TimedOut,
}

#[derive(Debug)]
pub struct ChildOutput {
    pub exit: Exit,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// Some output was over the limit and is not in `stdout` or `stderr`.
    pub truncated: bool,
    pub duration: Duration,
}

impl ChildOutput {
    #[must_use]
    pub fn succeeded(&self) -> bool {
        self.exit == Exit::Code(0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// Runs a program and collects its output.
pub fn run(spec: &ChildSpec<'_>) -> Result<ChildOutput> {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut truncated = false;
    let output = run_streaming(spec, &mut |stream, chunk| {
        let buffer = match stream {
            Stream::Stdout => &mut stdout,
            Stream::Stderr => &mut stderr,
        };
        truncated |= append(buffer, chunk, spec.max_output_bytes);
    })?;
    Ok(ChildOutput {
        stdout,
        stderr,
        truncated,
        ..output
    })
}

/// Runs a program and gives each piece of output to `on_output` as it arrives. The result holds no output. A piece can
/// end inside a line, and the two streams have no common order.
pub fn run_streaming(
    spec: &ChildSpec<'_>,
    on_output: &mut dyn FnMut(Stream, &[u8]),
) -> Result<ChildOutput> {
    let output = run_until(spec, &mut |stream, chunk| {
        on_output(stream, chunk);
        ControlFlow::Continue(())
    })?;
    output.ok_or_else(|| Error::internal("A program was stopped and nobody asked for it"))
}

/// Like `run_streaming`, but stops the program as soon as `on_output` breaks. Then there is no result.
pub fn run_until(
    spec: &ChildSpec<'_>,
    on_output: &mut dyn FnMut(Stream, &[u8]) -> ControlFlow<()>,
) -> Result<Option<ChildOutput>> {
    let started = Instant::now();
    let deadline = started + spec.timeout;
    let mut group = Group::start(spec)?;
    let mut output = ChildOutput {
        exit: Exit::TimedOut,
        stdout: Vec::new(),
        stderr: Vec::new(),
        truncated: false,
        duration: Duration::ZERO,
    };
    let (sender, receiver) = sync_channel(16);
    group.read_pipes(&sender)?;
    // The channel closes when both readers reach the end of their pipe.
    drop(sender);
    let pipes_closed = loop {
        if interrupt::exit_code().is_some() {
            return Err(interrupted());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break false;
        }
        match receiver.recv_timeout(left.min(interrupt::POLL)) {
            Ok((stream, chunk)) => {
                if on_output(stream, &chunk).is_break() {
                    return Ok(None);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break true,
        }
    };
    // Dropping the receiver ends a reader whose pipe is still held open by a process that left the group.
    drop(receiver);
    if pipes_closed {
        let is_interrupted = || interrupt::exit_code().is_some();
        match group.wait_until(deadline, is_interrupted) {
            Some(Ok(status)) => output.exit = exit_of(status),
            Some(Err(_)) => return Err(ended_without_status(spec)),
            None if is_interrupted() => return Err(interrupted()),
            None => {}
        }
    }
    output.duration = started.elapsed();
    Ok(Some(output))
}

fn append(buffer: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    let room = limit.saturating_sub(buffer.len()).min(chunk.len());
    buffer.extend_from_slice(&chunk[..room]);
    room < chunk.len()
}

fn exit_of(status: ExitStatus) -> Exit {
    match (status.code(), status.signal()) {
        (Some(code), _) => Exit::Code(code),
        (None, signal) => Exit::Signal(signal.unwrap_or_default()),
    }
}

/// `interrupt::listen` prevents it. Without a status nobody knows whether the program worked.
fn ended_without_status(spec: &ChildSpec<'_>) -> Error {
    let program = spec.argv.first().map_or("", String::as_str);
    Error::new(
        ErrorKind::BadResponse,
        format!("{program} ended, but the system did not tell how"),
    )
}

fn interrupted() -> Error {
    Error::internal("A signal ended mediactl")
}

/// The child and everything that it starts. Dropping it before the child has ended kills the whole group.
struct Group {
    child: Child,
    ended: bool,
    /// Dropped after the group was killed, and only then does a signal end mediactl.
    _hold: Hold,
}

impl Group {
    fn start(spec: &ChildSpec<'_>) -> Result<Self> {
        let Some((program, arguments)) = spec.argv.split_first() else {
            return Err(Error::not_configured("A command in the config is empty"));
        };
        let mut command = Command::new(program_path(program, spec.config_dir));
        command
            .args(arguments)
            .env_clear()
            .envs(
                spec.env
                    .iter()
                    .filter(|(name, _)| !name.as_encoded_bytes().starts_with(b"MEDIACTL_")),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        // Before the start, so that no signal comes in between.
        let hold = Hold::acquire();
        if interrupt::exit_code().is_some() {
            return Err(interrupted());
        }
        let child = command.spawn().map_err(|error| {
            Error::not_configured(format!("Cannot start {program} ({})", error.kind()))
        })?;
        Ok(Self {
            child,
            ended: false,
            _hold: hold,
        })
    }

    fn read_pipes(&mut self, sender: &SyncSender<(Stream, Vec<u8>)>) -> Result<()> {
        if let Some(pipe) = self.child.stdout.take() {
            spawn_reader(pipe, Stream::Stdout, sender.clone())?;
        }
        if let Some(pipe) = self.child.stderr.take() {
            spawn_reader(pipe, Stream::Stderr, sender.clone())?;
        }
        Ok(())
    }

    /// On macOS a process that is being forked can miss a signal to its group: with one SIGKILL within 1.5 ms after the
    /// first output of a shell, the `sleep` that it started was still running in 556 of 9800 rounds. So the signal is
    /// sent again. Only for a child that is not reaped yet: until then its process ID can't belong to another group.
    fn kill(&self, pause: &mut dyn FnMut(Duration)) {
        let Ok(id) = i32::try_from(self.child.id()) else {
            return;
        };
        let group = Pid::from_raw(id);
        // An error is no problem: then only zombies are left at this moment.
        let _ = killpg(group, Signal::SIGKILL);
        for wait in KILL_PAUSES {
            pause(wait);
            let _ = killpg(group, Signal::SIGKILL);
        }
    }

    /// `None` while it runs. An error means that somebody else reaped it, for example the kernel when SIGCHLD is ignored.
    /// Then its ID can belong to another program, so it gets no signal any more.
    fn wait_until(
        &mut self,
        deadline: Instant,
        give_up: impl Fn() -> bool,
    ) -> Option<io::Result<ExitStatus>> {
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(ended) = self.child.try_wait().transpose() {
                self.ended = true;
                return Some(ended);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || give_up() {
                return None;
            }
            thread::sleep(pause.min(left));
            pause = (pause * 2).min(Duration::from_millis(50));
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        self.kill(&mut thread::sleep);
        // Bounded, because a process that hangs in the kernel does not end at once.
        self.wait_until(Instant::now() + Duration::from_secs(1), || false);
    }
}

fn program_path(program: &str, config_dir: &Path) -> PathBuf {
    if program.contains('/') {
        config_dir.join(program)
    } else {
        program.into()
    }
}

/// Not a scoped thread: a scope would wait for a pipe that never closes.
fn spawn_reader(
    mut pipe: impl Read + Send + 'static,
    stream: Stream,
    sender: SyncSender<(Stream, Vec<u8>)>,
) -> Result<()> {
    let read = move || {
        let mut buffer = [0; 16 << 10];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => return,
                Ok(count) => {
                    if sender.send((stream, buffer[..count].to_vec())).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    };
    thread::Builder::new()
        .spawn(read)
        .map(drop)
        .map_err(|error| Error::internal(format!("Cannot start a thread: {}", error.kind())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::ErrorKind;
    use nix::errno::Errno;

    fn sh(script: &str, timeout_ms: u64, limit: usize) -> ChildOutput {
        let argv = ["/bin/sh", "-c", script].map(String::from);
        let env = [
            ("PATH", "/usr/bin:/bin"),
            ("MEDIACTL_X", "secret"),
            ("OTHER", "kept"),
        ]
        .into_iter()
        .collect();
        run(&ChildSpec {
            argv: &argv,
            env: &env,
            config_dir: Path::new("/"),
            timeout: Duration::from_millis(timeout_ms),
            max_output_bytes: limit,
        })
        .unwrap()
    }

    #[test]
    fn collects_output_and_the_exit() {
        let output = sh("echo out; echo err >&2; exit 3", 5000, 100);
        assert_eq!(output.exit, Exit::Code(3));
        assert_eq!(
            (output.stdout, output.stderr),
            (b"out\n".to_vec(), b"err\n".to_vec())
        );
        assert_eq!(sh("kill -9 $$", 5000, 100).exit, Exit::Signal(9));
    }

    #[test]
    fn a_stream_gives_both_outputs_as_they_come() {
        let argv = ["/bin/sh", "-c", "echo out; echo err >&2; echo late >&2"].map(String::from);
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let output = run_streaming(
            &ChildSpec {
                argv: &argv,
                env: &Env::default(),
                config_dir: Path::new("/"),
                timeout: Duration::from_secs(5),
                max_output_bytes: 0,
            },
            &mut |stream, chunk| match stream {
                Stream::Stdout => stdout.extend_from_slice(chunk),
                Stream::Stderr => stderr.extend_from_slice(chunk),
            },
        )
        .unwrap();
        assert!(output.succeeded() && !output.truncated);
        assert_eq!(
            (stdout, stderr),
            (b"out\n".to_vec(), b"err\nlate\n".to_vec())
        );
    }

    /// `id`: what `echo $$` printed.
    fn assert_group_is_gone(id: &[u8]) {
        let group = Pid::from_raw(std::str::from_utf8(id).unwrap().trim().parse().unwrap());
        let started = Instant::now();
        loop {
            let found = killpg(group, None);
            match found {
                Err(Errno::ESRCH) => return,
                // macOS: only zombies are left, which launchd has not reaped yet. A process of this user that still
                // runs gives no error.
                Err(Errno::EPERM) if cfg!(target_os = "macos") => return,
                _ => {}
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "group {group} is still there: {found:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stops the script this long after its first output, and returns that output.
    fn stop_after_output(script: &str, delay: Duration) -> Vec<u8> {
        let mut seen = Vec::new();
        let output = run_until(
            &ChildSpec {
                argv: &["/bin/sh", "-c", script].map(String::from),
                env: &Env::default(),
                config_dir: Path::new("/"),
                timeout: Duration::from_secs(20),
                max_output_bytes: 0,
            },
            &mut |_, chunk| {
                seen.extend_from_slice(chunk);
                // `sleep` is not exact enough for these times.
                let started = Instant::now();
                while started.elapsed() < delay {
                    std::hint::spin_loop();
                }
                ControlFlow::Break(())
            },
        )
        .unwrap();
        assert!(output.is_none());
        seen
    }

    #[test]
    fn a_program_is_stopped_when_the_caller_has_enough() {
        let started = Instant::now();
        let seen = stop_after_output("echo $$; sleep 25; echo late", Duration::ZERO);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_group_is_gone(&seen);
    }

    /// The shell forks `sleep` in these moments. With one signal only, this fails on macOS. Linux has no such gap, so
    /// there it passes with one signal too, and the test below proves that the signal is sent again.
    #[test]
    fn a_program_that_is_being_forked_is_stopped_too() {
        for round in 0..100 {
            let delay = Duration::from_micros(round * 5);
            assert_group_is_gone(&stop_after_output("echo $$; sleep 25; echo late", delay));
        }
    }

    /// A process that joins the group after a signal stands for one that missed it. Only on Linux, because it is not
    /// known whether macOS lets a process join a group whose leader is dead.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_missed_the_first_signal_is_stopped() {
        let group = Group::start(&ChildSpec {
            argv: &["/bin/sleep", "25"].map(String::from),
            env: &Env::default(),
            config_dir: Path::new("/"),
            timeout: Duration::from_secs(20),
            max_output_bytes: 0,
        })
        .unwrap();
        let id = i32::try_from(group.child.id()).unwrap();
        let mut late = Vec::new();
        group.kill(&mut |_| {
            let mut command = Command::new("/bin/sleep");
            late.push(command.arg("25").process_group(id).spawn().unwrap());
        });
        assert_eq!(late.len(), KILL_PAUSES.len());
        for mut process in late {
            assert_eq!(exit_of(process.wait().unwrap()), Exit::Signal(9));
        }
    }

    /// Like a kernel that reaps it because SIGCHLD is ignored.
    #[test]
    fn a_program_that_somebody_else_reaped_has_ended_and_gets_no_signal() {
        let mut group = Group::start(&ChildSpec {
            argv: &["/bin/sh", "-c", "exit 0"].map(String::from),
            env: &Env::default(),
            config_dir: Path::new("/"),
            timeout: Duration::from_secs(20),
            max_output_bytes: 0,
        })
        .unwrap();
        let id = Pid::from_raw(i32::try_from(group.child.id()).unwrap());
        nix::sys::wait::waitpid(id, None).unwrap();
        let started = Instant::now();
        let ended = group.wait_until(started + Duration::from_secs(20), || false);
        assert!(matches!(ended, Some(Err(_))), "{ended:?}");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(group.ended, "a drop would send a signal");
    }

    #[test]
    fn gets_no_input_and_no_mediactl_variable() {
        let output = sh("cat; echo \"[$MEDIACTL_X$OTHER]\"", 5000, 100);
        assert_eq!(output.stdout, b"[kept]\n");
        assert!(output.succeeded());
    }

    #[test]
    fn a_grandchild_that_keeps_the_pipe_open_is_stopped_at_the_limit() {
        // The child ends at once, and the grandchild runs on.
        let output = sh("sleep 25 & echo $$", 1000, 100);
        assert_eq!(output.exit, Exit::TimedOut);
        assert!(
            output.duration < Duration::from_secs(10),
            "{:?}",
            output.duration
        );
        assert_group_is_gone(&output.stdout);
    }

    #[test]
    fn endless_output_is_cut_and_stopped() {
        let output = sh("while :; do echo xxxxxxxxxxxxxxxx; done", 1000, 1000);
        assert_eq!(output.exit, Exit::TimedOut);
        assert_eq!(output.stdout.len(), 1000);
        assert!(output.truncated);
        assert!(output.duration < Duration::from_secs(20));
    }

    #[test]
    fn a_child_that_closes_its_pipes_still_has_a_limit() {
        let output = sh("exec >&- 2>&-; sleep 25", 200, 100);
        assert_eq!(output.exit, Exit::TimedOut);
        assert!(output.duration < Duration::from_secs(10));
    }

    #[test]
    fn a_relative_program_is_beside_the_config() {
        assert_eq!(
            program_path("./key.sh", Path::new("/c")),
            Path::new("/c/./key.sh")
        );
        assert_eq!(
            program_path("/bin/op", Path::new("/c")),
            Path::new("/bin/op")
        );
        assert_eq!(program_path("op", Path::new("/c")), Path::new("op"));
        let error = run(&ChildSpec {
            argv: &["no-such-program-here".to_owned()],
            env: &Env::default(),
            config_dir: Path::new("/"),
            timeout: Duration::from_secs(1),
            max_output_bytes: 10,
        });
        assert_eq!(error.unwrap_err().kind, ErrorKind::NotConfigured);
    }
}
