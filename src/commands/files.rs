//! Not a command: what `movie` and `show` have in common for media files.

use std::str::FromStr;

use serde_json::{Value, json};

use super::meta::{Field, field};
use super::problem_text;
use crate::adapters::arr::ArrClient;
use crate::adapters::arr::files::{
    DeletionSettings, FileFilter, FileKind, MediaFile, OldRelease, changed_since,
};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, app_names, human_bytes, line};
use crate::core::redact::Redactor;
use crate::core::runtime::Runtime;

pub const FILE_ID: Field = field(
    "file_id",
    "integer|null",
    "The ID of the file in the app. A new file has a new one",
);
pub const QUALITY: Field = field(
    "quality",
    "string|null",
    "The quality of the file, by its name in the app. Unknown is a word of the app",
);
pub const LANGUAGES: Field = field(
    "languages",
    "array|null",
    "The languages of the file, by their names in the app. When the file does not name them, the app takes them from the name of the release",
);
pub const VIDEO_CODEC: Field = field(
    "video_codec",
    "string|null",
    "As the app writes it, for example h265 or x264",
);
pub const RESOLUTION: Field = field(
    "resolution",
    "string|null",
    "The size of the picture in pixels, for example 1920x800",
);
pub const CUTOFF_MET: Field = field(
    "cutoff_met",
    "boolean|null",
    "Whether the quality is good enough for the profile, so that the app looks for no better one",
);

/// What the app knows about a file, for `FILE_ID` to `CUTOFF_MET`.
pub fn add_facts(item: &mut Value, file: Option<&MediaFile>) {
    item["file_id"] = file.map(|file| file.id).into();
    item["quality"] = file.and_then(MediaFile::quality).into();
    item["languages"] = file.and_then(MediaFile::languages).into();
    item["video_codec"] = file.and_then(MediaFile::video_codec).into();
    item["resolution"] = file.and_then(MediaFile::resolution).into();
    item["cutoff_met"] = file.and_then(MediaFile::is_cutoff_met).into();
}

/// Quality, video codec and languages for a row of text.
pub fn fact_cells(file: Option<&MediaFile>) -> [String; 3] {
    let or_dash = |text: Option<&str>| text.unwrap_or("-").to_owned();
    [
        or_dash(file.and_then(MediaFile::quality)),
        or_dash(file.and_then(MediaFile::video_codec)),
        file.and_then(MediaFile::languages)
            .map_or_else(|| "-".to_owned(), |names| names.join("+")),
    ]
}

/// The filters of a list with files. All of them must fit.
#[derive(Debug, clap::Args)]
pub struct FilterArgs {
    /// Only files of this quality, for example CAM. Repeat for more. Files of an unknown quality stay in the list
    #[arg(long, value_name = "NAME")]
    quality: Vec<String>,
    /// Only files without this language, for example English. Repeat for more. Files of an unknown language stay in the list
    #[arg(long, value_name = "NAME")]
    without_language: Vec<String>,
    /// Only files larger than this, for example 800MB or 15GB
    #[arg(long, value_name = "SIZE")]
    larger_than: Option<Size>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Size(u64);

impl FromStr for Size {
    type Err = &'static str;

    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        const WRONG: &str = "give a whole number with kB, MB, GB or TB, for example 15GB";
        let text = text.trim().to_ascii_lowercase();
        let (number, factor) = [("kb", 1_000), ("mb", 1_000_000), ("gb", 1_000_000_000)]
            .into_iter()
            .chain([("tb", 1_000_000_000_000)])
            .find_map(|(unit, factor)| Some((text.strip_suffix(unit)?, factor)))
            .ok_or(WRONG)?;
        let number: u64 = number.trim_end().parse().map_err(|_| WRONG)?;
        number.checked_mul(factor).map(Self).ok_or(WRONG)
    }
}

impl FilterArgs {
    /// The filter with the names as the app writes them. A name that the app does not have is a mistake, not an empty
    /// list.
    pub fn choose(&self, client: &ArrClient) -> Result<FileFilter> {
        Ok(FileFilter {
            qualities: known_names(
                &self.quality,
                "--quality",
                "quality",
                client.redactor(),
                || client.quality_names(),
            )?,
            without_languages: known_names(
                &self.without_language,
                "--without-language",
                "language",
                client.redactor(),
                || client.language_names(),
            )?,
            larger_than: self.larger_than.map(|size| size.0),
        })
    }
}

fn known_names(
    wanted: &[String],
    flag: &str,
    what: &str,
    redactor: &Redactor,
    read: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Vec<String>> {
    if wanted.is_empty() {
        return Ok(Vec::new());
    }
    let known = read()?;
    let find = |name: &String| {
        let is_same = |other: &&String| other.to_lowercase() == name.trim().to_lowercase();
        known.iter().find(is_same).cloned().ok_or_else(|| {
            let known = app_names(known.iter().map(String::as_str), redactor);
            Error::usage(format!(
                "{flag}: the app has no {what} {name}. It has: {known}"
            ))
            .with_hint("Use one of these names")
        })
    };
    wanted.iter().map(find).collect()
}

pub const REPLACED_FILE: Field = field(
    "file_id",
    "integer",
    "The ID of the file. --yes takes exactly this one",
);
pub const REPLACED_PATH: Field = field(
    "path",
    "string|null",
    "The file that is deleted, as the app sees it",
);
pub const REPLACED_SIZE: Field = field("size_bytes", "integer|null", "The size of the file");
pub const EXTRA_FILES: Field = field(
    "extra_files",
    "array|null",
    "Subtitles and other files that the app deletes with it. null: Sonarr deletes them too, but does not tell which",
);
pub const RECYCLE_BIN: Field = field(
    "recycle_bin",
    "string|null",
    "The recycle bin of the app, where the files go. null: they are deleted for good",
);
pub const UNMONITORS: Field = field(
    "unmonitors",
    "boolean|null",
    "Whether the app stops monitoring it after the deletion, by its settings. The search still runs once. null: the app did not tell",
);
pub const RELEASE: Field = field(
    "release",
    "string|null",
    "The release that the file came from. It goes on the blocklist of the app. When its indexer gives no info hash, the same torrent from another indexer is not blocked. null: the app does not know it, or it held other episodes too. Then nothing is blocked",
);
pub const RELEASE_BLOCKED: Field = field(
    "release_blocked",
    "boolean|null",
    "Whether `release` is on the blocklist now. null when that is not known",
);
pub const DELETED: Field = field("deleted", "boolean", "Whether the file is deleted");
pub const SEARCH_STARTED: Field = field(
    "search_started",
    "boolean|null",
    "Whether the app searches for another one. null when that is not known",
);
pub const COMMAND_ID: Field = field(
    "command_id",
    "integer|null",
    "The search in the app. Its state: mediactl api <service> command/<id>",
);

/// The file that `replace` is about.
pub struct Replacement<'a> {
    pub client: &'a ArrClient,
    pub kind: FileKind,
    pub file: &'a MediaFile,
    pub extra_files: Option<Vec<String>>,
    pub release: Option<OldRelease>,
    /// Whether the app monitors it now.
    pub monitored: bool,
    /// The fields that say what the file is for.
    pub item: Value,
    /// The same for a person, for example `Film (2008)`.
    pub shown: String,
    /// The command without `--yes`, which shows the file.
    pub look: String,
    /// The search as the app takes it.
    pub search: Value,
    /// The command that only searches.
    pub search_command: String,
}

/// Without a confirmation it shows what would happen and changes nothing. The confirmation is the ID of the file that
/// was shown, so another file is never deleted.
pub fn replace(
    target: &Replacement<'_>,
    confirmed: Option<u32>,
    runtime: &Runtime<'_>,
) -> Result<Outcome> {
    let &Replacement { client, file, .. } = target;
    let settings = client.deletion_settings()?;
    let (mut data, details) = describe(target, &settings);

    let Some(id) = confirmed else {
        let text = format!(
            "would delete the file of {}\n{details}\nwould then search for another one",
            target.shown
        );
        let error = Error::new(
            ErrorKind::InputRequired,
            "This deletes a file, and it is not confirmed. Nothing was changed",
        )
        .with_hint(format!(
            "To delete exactly this file: {} --yes {}",
            target.look, file.id
        ));
        return Ok(Outcome::new(data, text).with_error(error));
    };
    if id != file.id {
        return Err(changed_since(client.name(), id, &target.look));
    }
    client
        .delete_file(target.kind, id, &target.look)
        .map_err(|error| match error.kind {
            ErrorKind::UnknownOutcome => error.with_hint(format!(
                "Look before you try again: {}. If file {id} is gone, start the search: {}",
                target.look, target.search_command
            )),
            _ => error,
        })?;
    let release = target.release.as_ref();
    // Without the block the search would take the same release again, so then it does not start.
    let blocked = release.map_or(Ok(()), |release| client.block(release));
    let release_blocked = release.map_or(Some(false), |_| super::has_changed(&blocked));
    let is_blocked = blocked.is_ok();
    let result = blocked.and_then(|()| {
        if target.monitored && settings.unmonitors == Some(false) {
            client.start(&target.search)
        } else {
            client.start_own(&target.search, &|time| runtime.pause(time))
        }
    });
    let search_started = if is_blocked {
        super::has_changed(&result)
    } else {
        Some(false)
    };
    data["changed"] = true.into();
    data["deleted"] = true.into();
    data["release_blocked"] = release_blocked.into();
    data["search_started"] = search_started.into();
    data["command_id"] = result.as_ref().ok().copied().into();
    let text = format!(
        "deleted=true  search_started={}  {}\n{details}",
        search_started.map_or("unknown".to_owned(), |started| started.to_string()),
        target.shown
    );
    let Err(error) = result else {
        return Ok(Outcome::new(data, text));
    };
    let error = match error.kind {
        ErrorKind::UnknownOutcome if is_blocked => error,
        _ => error.with_hint(format!("Start the search: {}", target.search_command)),
    };
    data["problem"] = error.to_value();
    let partial = Error {
        kind: ErrorKind::Partial,
        message: format!(
            "The file was deleted, but {}: {}",
            if is_blocked {
                "the search after it did not work"
            } else {
                "its release was not blocked, so no search was started"
            },
            error.message
        ),
        hint: error.hint.clone(),
    };
    Ok(Outcome::new(data, format!("{text}\n{}", problem_text(&error))).with_error(partial))
}

/// The result before anything changed, and the same for a person.
fn describe(target: &Replacement<'_>, settings: &DeletionSettings) -> (Value, String) {
    let file = target.file;
    let release = target.release.as_ref();
    let mut data = target.item.clone();
    add_facts(&mut data, Some(file));
    for (name, value) in [
        ("service", json!(target.client.name())),
        ("path", json!(file.path)),
        ("size_bytes", json!(file.size)),
        ("extra_files", json!(target.extra_files)),
        ("recycle_bin", json!(settings.recycle_bin())),
        ("unmonitors", json!(settings.unmonitors)),
        ("release", json!(release.map(|release| &release.title))),
        ("release_blocked", json!(false)),
        ("changed", json!(false)),
        ("deleted", json!(false)),
        ("search_started", json!(false)),
        ("command_id", Value::Null),
        ("problem", Value::Null),
    ] {
        data[name] = value;
    }
    let mut lines = vec![file_line(file)];
    lines.extend(
        target
            .extra_files
            .iter()
            .flatten()
            .map(|path| format!("  with it: {}", line(path))),
    );
    if target.extra_files.is_none() {
        lines.push("  with it: its subtitles and other files, if the app imported any".to_owned());
    }
    lines.push(match settings.recycle_bin() {
        Some(folder) => format!("  to the recycle bin {}", line(folder)),
        None => "  ! for good, because the app has no recycle bin".to_owned(),
    });
    if settings.unmonitors == Some(true) {
        lines.push("  ! the app then stops monitoring it, so it searches only once".to_owned());
    }
    lines.push(match release {
        Some(release) => format!("  blocks its release {}", line(&release.title)),
        None => "  ! blocks no release (not known, or with other episodes), so the search can take it again".to_owned(),
    });
    (data, lines.join("\n"))
}

fn file_line(file: &MediaFile) -> String {
    let [quality, codec, languages] = fact_cells(Some(file));
    format!(
        "  file={}  {}  {quality}  {codec}  {languages}  {}",
        file.id,
        file.size.map_or_else(|| "-".to_owned(), human_bytes),
        line(file.path.as_deref().unwrap_or("-"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_needs_a_unit() {
        for (text, bytes) in [
            ("15GB", 15_000_000_000),
            ("800mb", 800_000_000),
            ("2 TB", 2_000_000_000_000),
            ("5kB", 5000),
        ] {
            assert_eq!(text.parse(), Ok(Size(bytes)), "{text}");
        }
        for wrong in ["15", "GB", "-1GB", "1.5GB", "15GiB", "99999999999TB", ""] {
            assert!(wrong.parse::<Size>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn an_unknown_name_is_a_mistake_and_no_empty_list() {
        let names = || Ok(vec!["CAM".to_owned(), "DVD".to_owned()]);
        let redactor = Redactor::new();
        let find = |wanted: &str| {
            let wanted = [wanted.to_owned()];
            known_names(&wanted, "--quality", "quality", &redactor, names)
        };
        assert_eq!(find("cam").unwrap(), ["CAM"]);
        let error = find("HDCAM").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Usage);
        assert!(error.message.ends_with("It has: CAM, DVD"));
    }
}
