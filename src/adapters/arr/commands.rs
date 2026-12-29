//! The commands that Radarr and Sonarr run after their answer, for example a search or an import.

use serde::Deserialize;

use super::ArrClient;
use crate::core::error::Result;
use crate::core::output::{app_words, without_links};

#[derive(Deserialize)]
struct Command {
    status: String,
    message: Option<String>,
    exception: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandState {
    /// It waits, runs, or has a status that mediactl does not know.
    Open,
    /// It ran to its end. That does not say that it found or did something.
    Completed,
    /// Why, in the words of the app.
    Failed(String),
}

impl ArrClient {
    pub fn command_state(&self, id: u32) -> Result<CommandState> {
        let command: Command = self.read(&format!("command/{id}")).json()?;
        Ok(match command.status.as_str() {
            "completed" => CommandState::Completed,
            "failed" | "aborted" | "cancelled" | "orphaned" => {
                let words = command.exception.or(command.message);
                // An exception goes on with its stack trace.
                let first = words.as_deref().unwrap_or_default().lines().next();
                let words = without_links(first.unwrap_or_default(), self.redactor());
                let words = app_words(&words, self.redactor());
                CommandState::Failed(if words.is_empty() {
                    command.status
                } else {
                    words
                })
            }
            _ => CommandState::Open,
        })
    }
}
