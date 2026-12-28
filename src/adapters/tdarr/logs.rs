//! The log of the Tdarr server. The app gives the latest 100 KB of it as text, with local times.

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use serde_json::json;

use super::TdarrClient;
use crate::core::error::Result;
use crate::core::http::Response;

impl TdarrClient {
    pub fn server_log(&self) -> Result<Response> {
        let answer = self.read("get-server-log").send()?;
        answer.reject_web_page("its log")?;
        Ok(answer)
    }

    /// The local time of the server, and the moment at which it was that. `None` when Tdarr does not tell it: the log
    /// is still good without it.
    pub fn local_time(&self) -> Option<(DateTime, Timestamp)> {
        let answer = self
            .read_with_body("get-time-now", &json!({}))
            .send()
            .ok()?;
        // Not the time since 1970: Tdarr adds the offset of its zone, so in UTC this reads as its local time.
        let shifted = Timestamp::from_millisecond(answer.json().ok()?).ok()?;
        Some((Offset::UTC.to_datetime(shifted), answer.date()?))
    }
}
