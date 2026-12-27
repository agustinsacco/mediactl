//! The log of Radarr and Sonarr: the files, in the local time of the app, and the table in its database, in UTC.

use jiff::Timestamp;
use serde::Deserialize;

use super::ArrClient;
use crate::core::error::Result;
use crate::core::http::{BodyStream, Response, segment};
use crate::core::time::deserialize_timestamp;

/// The app keeps the table for a week, so this is far more than it holds.
const MAX_PAGES: u32 = 100;
const PAGE_SIZE: usize = 500;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFile {
    filename: String,
    #[serde(deserialize_with = "deserialize_timestamp")]
    pub last_write_time: Timestamp,
}

impl LogFile {
    /// `radarr.txt` and the rotated `radarr.0.txt`. With debug logging on there is also `radarr.debug.txt`, which
    /// repeats every line.
    fn is_main_log(&self) -> bool {
        let mut parts = self.filename.split('.');
        let is_name = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        };
        let is_number =
            |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        let has_name = parts.next().is_some_and(is_name);
        match (parts.next(), parts.next(), parts.next()) {
            (Some("txt"), None, None) => has_name,
            (Some(number), Some("txt"), None) => has_name && is_number(number),
            _ => false,
        }
    }

    fn path(&self) -> String {
        format!("log/file/{}", segment(&self.filename))
    }
}

/// One line of the table.
#[derive(Debug, Clone, Deserialize)]
pub struct LogRecord {
    #[serde(deserialize_with = "deserialize_timestamp")]
    pub time: Timestamp,
    pub level: String,
    #[serde(default)]
    pub logger: String,
    #[serde(default)]
    pub message: String,
}

#[derive(Deserialize)]
struct Page {
    records: Vec<LogRecord>,
}

/// The warnings and errors since a time.
pub struct Warnings {
    /// The newest first.
    pub records: Vec<LogRecord>,
    /// False when there are more than anybody reads. Then the oldest ones are missing.
    pub is_complete: bool,
}

impl ArrClient {
    /// The oldest first.
    pub fn log_files(&self) -> Result<Vec<LogFile>> {
        let mut files: Vec<LogFile> = self.read("log/file").json()?;
        files.retain(LogFile::is_main_log);
        files.sort_by_key(|file| file.last_write_time);
        Ok(files)
    }

    pub fn log_file(&self, file: &LogFile) -> Result<Response> {
        let answer = self.read(&file.path()).send()?;
        answer.reject_web_page("a log file")?;
        Ok(answer)
    }

    pub fn stream_log_file(&self, file: &LogFile) -> Result<BodyStream> {
        self.read(&file.path()).stream()
    }

    pub fn logged_warnings(&self, since: Timestamp) -> Result<Warnings> {
        let mut found = Vec::new();
        for page in 1..=MAX_PAGES {
            let records = self.log_page(page, PAGE_SIZE, "descending", Some("warn"))?;
            let may_have_more =
                records.len() >= PAGE_SIZE && records.iter().all(|record| record.time >= since);
            found.extend(records.into_iter().filter(|record| record.time >= since));
            if !may_have_more {
                return Ok(Warnings {
                    records: found,
                    is_complete: true,
                });
            }
        }
        Ok(Warnings {
            records: found,
            is_complete: false,
        })
    }

    /// The time of the oldest line in the table.
    pub fn oldest_record(&self) -> Result<Option<Timestamp>> {
        let records = self.log_page(1, 1, "ascending", None)?;
        Ok(records.first().map(|record| record.time))
    }

    fn log_page(
        &self,
        page: u32,
        size: usize,
        direction: &str,
        level: Option<&str>,
    ) -> Result<Vec<LogRecord>> {
        let mut request = self
            .read("log")
            .query("page", page)
            .query("pageSize", size)
            .query("sortKey", "time")
            .query("sortDirection", direction);
        if let Some(level) = level {
            request = request.query("level", level);
        }
        Ok(request.json::<Page>()?.records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_main_log_is_read() {
        let is_main = |name: &str| {
            LogFile {
                filename: name.to_owned(),
                last_write_time: Timestamp::UNIX_EPOCH,
            }
            .is_main_log()
        };
        for name in [
            "radarr.txt",
            "radarr.0.txt",
            "sonarr.12.txt",
            "radarr-4k.txt",
        ] {
            assert!(is_main(name), "{name}");
        }
        for name in [
            "radarr.debug.txt",
            "radarr.debug.0.txt",
            "radarr.trace.txt",
            "../radarr.txt",
            ".txt",
            "radarr..txt",
            "radarr",
            "",
        ] {
            assert!(!is_main(name), "{name}");
        }
    }
}
