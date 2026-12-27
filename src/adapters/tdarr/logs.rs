//! The log of the Tdarr server. The app gives the latest 100 KB of it as text.

use super::TdarrClient;
use crate::core::error::Result;
use crate::core::http::Response;

impl TdarrClient {
    pub fn server_log(&self) -> Result<Response> {
        let answer = self.read("get-server-log").send()?;
        answer.reject_web_page("its log")?;
        Ok(answer)
    }
}
