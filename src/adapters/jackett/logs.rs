//! The log of Jackett. Its management API keeps the latest 200 entries in memory.

use jiff::Timestamp;
use serde::Deserialize;

use super::management_login;
use crate::core::config::Service;
use crate::core::error::Result;
use crate::core::runtime::Runtime;
use crate::core::time::deserialize_timestamp;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct LogEntry {
    /// With its zone.
    #[serde(deserialize_with = "deserialize_timestamp")]
    pub when: Timestamp,
    pub level: String,
    #[serde(default)]
    pub message: String,
}

/// The oldest first.
pub fn entries(runtime: &Runtime, service: &Service) -> Result<Vec<LogEntry>> {
    let admin = management_login(runtime, service)?;
    let mut entries: Vec<LogEntry> = admin.read("/api/v2.0/server/logs").json()?;
    entries.sort_by_key(|entry| entry.when);
    Ok(entries)
}
