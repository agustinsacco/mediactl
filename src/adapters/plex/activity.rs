//! What the encode guard needs from Plex: whether it transcodes, and a refresh after new encodes.

use serde::Deserialize;
use serde_json::Value;

use super::{PlexClient, Session, container};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::{Method, segment};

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

    /// Starts a refresh of every library. Returns how many there are.
    pub fn refresh_libraries(&self) -> Result<usize> {
        #[derive(Deserialize)]
        struct Sections {
            #[serde(rename = "Directory", default)]
            items: Vec<Section>,
        }
        #[derive(Deserialize)]
        struct Section {
            key: Value,
        }
        let sections: Sections = container(self.read("/library/sections"))?;
        for section in &sections.items {
            let key = match &section.key {
                Value::String(key) => key.clone(),
                Value::Number(key) => key.to_string(),
                _ => return Err(unclear("the libraries")),
            };
            self.write(
                Method::GET,
                &format!("/library/sections/{}/refresh", segment(&key)),
            )
            .send()?;
        }
        Ok(sections.items.len())
    }
}

fn unclear(what: &str) -> Error {
    Error::new(
        ErrorKind::BadResponse,
        format!("Plex gave an answer about {what} that mediactl does not understand"),
    )
}
