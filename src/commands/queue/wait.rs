//! Waiting for a command that the app runs after its answer.

use std::time::Duration;

use jiff::SignedDuration;

use crate::adapters::arr::ArrClient;
use crate::adapters::arr::commands::CommandState;
use crate::core::error::Result;
use crate::core::runtime::Runtime;

/// The most time that `--wait` takes. The help and the design name it.
pub const LIMIT: SignedDuration = SignedDuration::from_mins(5);
const POLL: Duration = Duration::from_secs(3);

/// `Open` when the command did not end in time, or mediactl was told to stop.
pub fn for_command(runtime: &Runtime, client: &ArrClient, id: u32) -> Result<CommandState> {
    let start = runtime.now();
    loop {
        let state = client.command_state(id)?;
        if state != CommandState::Open
            || runtime.now().duration_since(start) >= LIMIT
            || !runtime.pause(POLL)
        {
            return Ok(state);
        }
    }
}
