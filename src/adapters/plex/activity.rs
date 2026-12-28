//! What the encode guard needs from Plex: whether it transcodes.

use serde::Deserialize;

use super::{PlexClient, Session, container};
use crate::core::error::{Error, ErrorKind, Result};

impl PlexClient {
    /// How many sessions transcode video now. An answer that does not say so is an error, never 0.
    pub fn video_transcodes(&self) -> Result<usize> {
        #[derive(Deserialize)]
        struct Playing {
            size: Option<usize>,
            #[serde(rename = "Metadata")]
            items: Option<Vec<Session>>,
        }
        let playing: Playing = container(self.read("/status/sessions"))?;
        // Without a session Plex leaves the list out, and says that the size is 0.
        match (playing.size, playing.items) {
            (Some(0), None) => Ok(0),
            (Some(size), Some(items)) if size == items.len() => {
                Ok(items.iter().filter(|item| item.transcodes_video()).count())
            }
            _ => Err(unclear("the sessions")),
        }
    }
}

fn unclear(what: &str) -> Error {
    Error::new(
        ErrorKind::BadResponse,
        format!("Plex gave an answer about {what} that mediactl does not understand"),
    )
}
