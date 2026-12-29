//! Ctrl-C, SIGTERM and a closed terminal (SIGHUP). mediactl ends at once, unless it has to stop a program that it
//! started: that one has a process group of its own, so the terminal does not reach it, and nobody else would stop it.
//!
//! Signals belong to the whole process, and so does this state. Only `main` listens. In a test nothing ever arrives.

use std::io::{self, IsTerminal as _};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGCHLD, SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;

/// How long it takes at most to notice a signal.
pub const POLL: Duration = Duration::from_millis(50);

/// The exit code that a shell shows for the signal that arrived. 0: none did.
static EXIT_CODE: LazyLock<Arc<AtomicUsize>> = LazyLock::new(Arc::default);
/// Nothing has to be stopped first, so the signal itself ends mediactl.
static MAY_END: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(true)));
static HOLDS: Mutex<usize> = Mutex::new(0);

pub fn listen() -> io::Result<()> {
    if may_ignore_children() {
        // Ignoring it is inherited, and then the kernel reaps each program that mediactl starts, and its status is lost.
        // The default action can't be set without unsafe code. A handler that does nothing useful is as good, and the
        // programs that mediactl starts do not inherit it.
        flag::register(SIGCHLD, Arc::default())?;
    }
    let hangup = (!ignores_hangup()).then_some((SIGHUP, 129));
    for (signal, code) in [(SIGINT, 130), (SIGTERM, 143)].into_iter().chain(hangup) {
        // The order counts: `Hold::release` allows the end first and then looks at the code, so no signal is lost.
        flag::register_usize(signal, Arc::clone(&EXIT_CODE), code)?;
        flag::register_conditional_shutdown(
            signal,
            i32::from(code_of(code)),
            Arc::clone(&MAY_END),
        )?;
    }
    Ok(())
}

/// Whether mediactl was started with `nohup`. To listen would undo that.
fn ignores_hangup() -> bool {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(status) => has_ignored(&status, SIGHUP),
        // macOS shows it only through `sigaction`, which is unsafe. There, nohup takes the output away from the
        // terminal. The design says what this means without nohup.
        Err(_) => !io::stdout().is_terminal() && !io::stderr().is_terminal(),
    }
}

/// macOS does not tell, so there the answer is yes.
fn may_ignore_children() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .map_or(true, |status| has_ignored(&status, SIGCHLD))
}

/// Reads the line `SigIgn:` of `/proc/self/status`: a hexadecimal number with one bit for each signal.
fn has_ignored(status: &str, signal: i32) -> bool {
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok())
        .is_some_and(|mask| mask >> (signal - 1) & 1 == 1)
}

fn code_of(value: usize) -> u8 {
    u8::try_from(value).unwrap_or(1)
}

/// The exit code for the signal that arrived, if one did.
pub fn exit_code() -> Option<u8> {
    match EXIT_CODE.load(Ordering::SeqCst) {
        0 => None,
        code => Some(code_of(code)),
    }
}

/// Keeps mediactl alive after a signal, until its owner has cleaned up. The owner must look at `exit_code` every `POLL`.
/// Dropping the last one ends mediactl when a signal has arrived.
pub struct Hold(());

impl Hold {
    pub fn acquire() -> Self {
        let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
        *holds += 1;
        MAY_END.store(false, Ordering::SeqCst);
        Self(())
    }

    fn release() -> bool {
        let mut holds = HOLDS.lock().unwrap_or_else(PoisonError::into_inner);
        *holds -= 1;
        let is_last = *holds == 0;
        if is_last {
            MAY_END.store(true, Ordering::SeqCst);
        }
        is_last
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if Self::release()
            && let Some(code) = exit_code()
        {
            std::process::exit(code.into());
        }
    }
}

/// Waits. False when a signal ended it early: the caller then finishes, and `main` sets the exit code.
pub fn pause(duration: Duration) -> bool {
    let hold = Hold::acquire();
    let end = Instant::now() + duration;
    loop {
        if exit_code().is_some() {
            // Not a drop, which would end mediactl here.
            std::mem::forget(hold);
            Hold::release();
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        thread::sleep(left.min(POLL));
    }
}
