//! The releases of the last searches, one file for each. A file is treated as a secret, because a GUID can hold a
//! passkey.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::releases::Release;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files;
use crate::core::runtime::Runtime;

/// How long the app knows a release after its search. Checked: 29 minutes work, 31 do not.
const LIFETIME: Duration = Duration::from_mins(30);
const REF_LENGTH: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub r#ref: String,
    pub service: String,
    pub indexer_id: u32,
    pub guid: String,
    pub title: String,
    pub expires_at: String,
}

impl Record {
    fn is_valid(&self, name: &str, now: Timestamp) -> bool {
        self.r#ref == name
            && reference(&self.service, self.indexer_id, &self.guid) == name
            && self
                .expires_at
                .parse::<Timestamp>()
                .is_ok_and(|end| end > now)
    }
}

/// The first digits of a hash over what makes a release unique. A service name has no line end, and an ID is a number,
/// so two different releases never give the same text.
fn reference(service: &str, indexer_id: u32, guid: &str) -> String {
    let digest = Sha256::digest(format!("{service}\n{indexer_id}\n{guid}"));
    let mut text = digest.iter().fold(String::new(), |mut out, byte| {
        // Writing to a String can't fail.
        let _ = write!(out, "{byte:02x}");
        out
    });
    text.truncate(REF_LENGTH);
    text
}

/// Checked before a path is made of it.
fn is_reference(text: &str) -> bool {
    text.len() == REF_LENGTH
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The files of the searches of the last half hour.
pub struct ReleaseCache {
    directory: PathBuf,
    /// Before the search, so a record never lives longer than the release in the app.
    pub expires_at: Timestamp,
}

impl ReleaseCache {
    /// Opens it for a new search, and deletes what expired. It fails before the user waits for the search.
    pub fn open(runtime: &Runtime) -> Result<Self> {
        let directory = directory(runtime)?;
        let now = runtime.now();
        files::create_private_dir(&directory)?;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
            .and_then(|()| delete_expired(&directory, now))
            .map_err(|error| cannot("clean", &directory, &error))?;
        Ok(Self {
            directory,
            expires_at: now + LIFETIME,
        })
    }

    /// Stores what `grab` needs, and returns the ref.
    pub fn store(&self, service: &str, release: &Release) -> Result<String> {
        let name = reference(service, release.indexer_id, &release.guid);
        let record = Record {
            r#ref: name.clone(),
            service: service.to_owned(),
            indexer_id: release.indexer_id,
            guid: release.guid.clone(),
            title: release.title.clone(),
            expires_at: self.expires_at.to_string(),
        };
        let content = serde_json::to_vec(&record)
            .map_err(|_| Error::internal("A release can't be written as JSON"))?;
        files::write_atomic(&self.directory.join(format!("{name}.json")), &content)?;
        Ok(name)
    }
}

/// Reads the record of a ref that a person or an agent gave.
pub fn find(runtime: &Runtime, reference: &str) -> Result<Record> {
    if !is_reference(reference) {
        return Err(Error::usage("A ref has 12 digits from 0-9 and a-f")
            .with_hint("The releases command lists the refs."));
    }
    let path = directory(runtime)?.join(format!("{reference}.json"));
    let Some(file) = files::read_trusted(&path)? else {
        return Err(expired());
    };
    file.require_private()?;
    serde_json::from_str::<Record>(&file.text)
        .ok()
        .filter(|record| record.is_valid(reference, runtime.now()))
        .ok_or_else(expired)
}

pub fn expired() -> Error {
    Error::new(
        ErrorKind::NotFound,
        "There is no release with this ref, or it is older than 30 minutes",
    )
    .with_hint("Run the releases command again and use a new ref.")
}

fn directory(runtime: &Runtime) -> Result<PathBuf> {
    Ok(runtime.env.cache_dir()?.join("releases"))
}

fn cannot(action: &str, path: &Path, error: &io::Error) -> Error {
    Error::not_configured(format!(
        "Cannot {action} {} ({})",
        path.display(),
        error.kind()
    ))
}

fn delete_expired(directory: &Path, now: Timestamp) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_old = match name.strip_suffix(".json") {
            Some(name) if is_reference(name) => !fs::read_to_string(entry.path())
                .ok()
                .and_then(|text| serde_json::from_str::<Record>(&text).ok())
                .is_some_and(|record| record.is_valid(name, now)),
            // A run that was killed can leave a half-written file behind.
            _ => name.ends_with(".tmp") && is_left_over(&entry, now),
        };
        if is_old {
            match fs::remove_file(entry.path()) {
                // Another run was faster.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                other => other?,
            }
        }
    }
    Ok(())
}

fn is_left_over(entry: &fs::DirEntry, now: Timestamp) -> bool {
    entry
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| Timestamp::try_from(time).ok())
        .is_some_and(|written| written + LIFETIME < now)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ref_depends_on_each_part() {
        let base = reference("radarr", 1, "guid");
        // printf 'radarr\n1\nguid' | sha256sum
        assert_eq!(base, "9e7eda598add");
        for other in [
            reference("radarr-4k", 1, "guid"),
            reference("radarr", 2, "guid"),
            reference("radarr", 1, "guid2"),
        ] {
            assert_ne!(base, other);
        }
    }

    #[test]
    fn only_twelve_small_hex_digits_are_a_ref() {
        assert!(is_reference("0123456789ab"));
        for text in [
            "",
            "0123456789a",
            "0123456789abc",
            "0123456789AB",
            "0123456789ag",
            "../../../etc",
            "0123456789a\n",
            "é123456789a",
        ] {
            assert!(!is_reference(text), "{text:?}");
        }
    }
}
