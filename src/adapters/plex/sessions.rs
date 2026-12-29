//! What Plex streams now.

use serde::Deserialize;

use super::library::Item;
use super::{PlexClient, Sessions, container};
use crate::core::error::Result;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stream {
    #[serde(flatten)]
    pub item: Item,
    pub duration: Option<u64>,
    pub view_offset: Option<u64>,
    #[serde(rename = "User")]
    user: Option<User>,
    #[serde(rename = "Player")]
    pub player: Option<Player>,
    #[serde(rename = "Session")]
    session: Option<Connection>,
    #[serde(rename = "TranscodeSession")]
    transcode: Option<Decisions>,
}

#[derive(Debug, Clone, Deserialize)]
struct User {
    title: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Player {
    pub title: Option<String>,
    pub product: Option<String>,
    pub platform: Option<String>,
    pub state: Option<String>,
    pub address: Option<String>,
    local: Option<bool>,
    #[serde(default)]
    relayed: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct Connection {
    /// In kbit/s.
    bandwidth: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Decisions {
    video_decision: Option<String>,
    audio_decision: Option<String>,
}

impl Decisions {
    /// One of `DECISIONS`, or `None` when Plex does not say it.
    pub(super) fn video(&self) -> Option<&'static str> {
        decision(self.video_decision.as_deref())
    }
}

pub const ROUTES: &[&str] = &["lan", "wan", "relay"];
pub const DECISIONS: &[&str] = &["direct_play", "copy", TRANSCODE];
pub(super) const TRANSCODE: &str = "transcode";

impl Stream {
    #[must_use]
    pub fn user(&self) -> Option<&str> {
        self.user.as_ref()?.title.as_deref()
    }

    /// From 0 to 1.
    #[must_use]
    pub fn progress(&self) -> Option<f64> {
        let duration = self.duration.filter(|duration| *duration > 0)?;
        #[expect(
            clippy::cast_precision_loss,
            reason = "milliseconds of a film are far below 2^52"
        )]
        let progress = self.view_offset? as f64 / duration as f64;
        Some((progress.min(1.0) * 1000.0).round() / 1000.0)
    }

    #[must_use]
    pub fn route(&self) -> Option<&'static str> {
        let player = self.player.as_ref()?;
        if player.relayed {
            return Some("relay");
        }
        player.local.map(|local| if local { "lan" } else { "wan" })
    }

    #[must_use]
    pub fn bytes_per_second(&self) -> Option<u64> {
        Some(self.session.as_ref()?.bandwidth?.saturating_mul(1000) / 8)
    }

    #[must_use]
    pub fn video_decision(&self) -> Option<&'static str> {
        // Music has no video.
        let is_track = self.item.r#type.as_deref() == Some("track");
        match &self.transcode {
            None if is_track => None,
            None => Some("direct_play"),
            Some(decisions) => decisions.video(),
        }
    }

    #[must_use]
    pub fn audio_decision(&self) -> Option<&'static str> {
        match &self.transcode {
            None => Some("direct_play"),
            Some(decisions) => decision(decisions.audio_decision.as_deref()),
        }
    }
}

fn decision(word: Option<&str>) -> Option<&'static str> {
    let word = match word? {
        "directplay" => "direct_play",
        other => other,
    };
    DECISIONS.iter().find(|known| **known == word).copied()
}

impl PlexClient {
    pub fn streams(&self) -> Result<Vec<Stream>> {
        Ok(container::<Sessions<Stream>>(self.read("/status/sessions"))?.items)
    }
}
