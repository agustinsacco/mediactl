//! The directory D of an export. mediactl owns `D/<service>/` and nothing else in it. What stands there is input from
//! outside when it is read: D may come from somebody else.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::value::normal;
use super::{Files, INDEXERS, areas};
use crate::core::app::App;
use crate::core::config::{Service, is_service_name};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::line;

/// Written by every export. A directory without it belongs to somebody else.
const OWNER_FILE: &str = ".mediactl-export";
const FORMAT: u64 = 1;
const MOST_FILE_BYTES: u64 = 4 << 20;
const MOST_INDEXERS: usize = 1000;

/// The text of each file, by its path below `D/<service>/`.
pub type Texts = BTreeMap<String, String>;

/// Whether this can be the ID of a Jackett indexer. It becomes a file name and a part of a URL.
#[must_use]
pub fn is_file_id(id: &str) -> bool {
    (1..=100).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn wrong(path: &Path, problem: &str) -> Error {
    Error::usage(format!("{} {problem}", line(&path.display().to_string())))
}

fn cannot(action: &str, path: &Path, error: &io::Error) -> Error {
    wrong(path, &format!("can't be {action} ({})", error.kind()))
}

fn is_real_directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

/// Reads a file, but never through a symlink: it could lead to a file that nobody meant to give.
fn read_file(path: &Path) -> Result<String> {
    let file = OpenOptions::new()
        .read(true)
        // A pipe must not make the open wait.
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(|error| {
            if path.is_symlink() {
                wrong(path, "is a symlink, and mediactl does not follow it")
            } else {
                cannot("read", path, &error)
            }
        })?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(wrong(path, "is not a file"));
    }
    let mut text = String::new();
    file.take(MOST_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|error| cannot("read", path, &error))?;
    if text.len() as u64 > MOST_FILE_BYTES {
        return Err(wrong(path, "is larger than 4 MiB"));
    }
    Ok(text)
}

fn read_json(path: &Path) -> Result<Value> {
    // The words of the parser could repeat a value.
    serde_json::from_str(&read_file(path)?)
        .map(|value| normal(&value))
        .map_err(|error| wrong(path, &format!("is not valid JSON (line {})", error.line())))
}

fn names_in(path: &Path) -> Result<Vec<String>> {
    let entries = fs::read_dir(path).map_err(|error| cannot("read", path, &error))?;
    let mut names = Vec::new();
    for entry in entries {
        let name = entry
            .map_err(|error| cannot("read", path, &error))?
            .file_name();
        let name = name
            .into_string()
            .map_err(|_| wrong(path, "holds a file whose name is not text"))?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

/// Every service in D that an export wrote.
pub fn exported_services(directory: &Path) -> Result<Vec<String>> {
    let mut names = names_in(directory)?;
    names.retain(|name| is_service_name(name) && is_own(&directory.join(name)));
    Ok(names)
}

/// Reads `D/<service>/`. `None` when it does not exist.
pub fn load(directory: &Path, service: &Service) -> Result<Option<Files>> {
    let root = directory.join(&service.name);
    if !exists(&root) {
        return Ok(None);
    }
    if !is_real_directory(&root) {
        return Err(wrong(&root, "is not a directory of its own"));
    }
    check_owner_file(&root, service.app)?;
    let mut files = Files::new();
    for name in names_in(&root)? {
        let path = root.join(&name);
        let area = name.strip_suffix(".json").unwrap_or_default();
        if name == OWNER_FILE {
            continue;
        }
        if name == INDEXERS && service.app == App::Jackett {
            load_indexers(&path, &mut files)?;
        } else if areas(service.app).contains(&area) {
            files.insert(area.to_owned(), read_json(&path)?);
        } else {
            return Err(
                wrong(&path, &format!("is no area of {}", service.app.title()))
                    .with_hint(format!("Areas: {}", areas(service.app).join(", "))),
            );
        }
    }
    Ok(Some(files))
}

fn load_indexers(directory: &Path, files: &mut Files) -> Result<()> {
    if !is_real_directory(directory) {
        return Err(wrong(directory, "is not a directory of its own"));
    }
    let names = names_in(directory)?;
    if names.len() > MOST_INDEXERS {
        return Err(wrong(directory, "holds too many files"));
    }
    for name in names {
        let path = directory.join(&name);
        let id = name.strip_suffix(".json").filter(|id| is_file_id(id));
        let id = id.ok_or_else(|| wrong(&path, "is not named <indexer>.json"))?;
        files.insert(format!("{INDEXERS}/{id}"), read_json(&path)?);
    }
    Ok(())
}

fn check_owner_file(root: &Path, app: App) -> Result<()> {
    let path = root.join(OWNER_FILE);
    if !exists(&path) {
        return Err(wrong(
            root,
            &format!("has no file {OWNER_FILE}, so it is no export of mediactl"),
        )
        .with_hint("Make one with: mediactl config export --dir <directory>"));
    }
    let content = read_json(&path)?;
    if content["format"].as_u64() != Some(FORMAT) {
        return Err(wrong(
            &path,
            "has a format that this version of mediactl does not know",
        ));
    }
    if content["type"].as_str() != Some(app.as_str()) {
        return Err(wrong(root, &format!("is not an export of {}", app.title())));
    }
    Ok(())
}

/// A real directory with our file in it.
fn is_own(path: &Path) -> bool {
    is_real_directory(path)
        && path
            .join(OWNER_FILE)
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file())
}

/// What a crash leaves between two steps can be empty: our file is the first to come and the last to go.
fn is_own_or_empty(path: &Path) -> bool {
    is_own(path)
        || (is_real_directory(path)
            && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none()))
}

/// Our file goes last, so what is left after a crash is still known as ours.
fn remove(path: &Path) -> io::Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name() == OWNER_FILE {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    let owner = path.join(OWNER_FILE);
    if exists(&owner) {
        fs::remove_file(owner)?;
    }
    fs::remove_dir(path)
}

fn write_new(path: &Path, text: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

fn sync(directory: &Path) -> io::Result<()> {
    File::open(directory)?.sync_all()
}

/// Called before each step of a write. A test makes it fail, which is what a crash at that point leaves behind.
type Step<'s> = &'s dyn Fn(&str) -> io::Result<()>;

/// D while an export writes to it. No second export can.
pub struct ExportDirectory {
    path: PathBuf,
    _lock: File,
}

impl ExportDirectory {
    /// Creates D when it does not exist.
    pub fn open(path: &Path) -> Result<Self> {
        fs::create_dir_all(path).map_err(|error| cannot("created", path, &error))?;
        let lock = File::open(path).map_err(|error| cannot("opened", path, &error))?;
        match lock.try_lock() {
            Ok(()) => Ok(Self {
                path: path.to_owned(),
                _lock: lock,
            }),
            Err(TryLockError::WouldBlock) => Err(Error::new(
                ErrorKind::Conflict,
                format!("Another export writes to {}", path.display()),
            )),
            Err(TryLockError::Error(error)) => Err(cannot("locked", path, &error)),
        }
    }

    fn target(&self, service: &str) -> PathBuf {
        self.path.join(service)
    }

    fn old(&self, service: &str) -> PathBuf {
        self.path.join(format!(".{service}.old"))
    }

    /// Refuses a place that is not ours, before anything is written.
    pub fn check(&self, service: &str) -> Result<()> {
        let conflict = |path: &Path, problem: &str| {
            Error::new(ErrorKind::Conflict, format!("{} {problem}", path.display()))
                .with_hint("Move it away, or use --dir with another directory")
        };
        let target = self.target(service);
        if target.is_symlink() {
            return Err(conflict(
                &target,
                "is a symlink, and an export would replace it",
            ));
        }
        if exists(&target) && !is_own(&target) {
            return Err(conflict(&target, "exists, and mediactl did not write it"));
        }
        let old = self.old(service);
        if exists(&old) && !is_own_or_empty(&old) {
            return Err(conflict(
                &old,
                "is in the way, and mediactl did not write it",
            ));
        }
        Ok(())
    }

    /// Replaces `D/<service>/`. False when it already has exactly these files.
    pub fn write(&self, service: &Service, files: &Texts) -> Result<bool> {
        let name = &service.name;
        self.check(name)?;
        let failed = |error: io::Error| cannot("written", &self.target(name), &error);
        self.repair(name).map_err(failed)?;
        let owner = format!(
            "{:#}\n",
            json!({ "format": FORMAT, "type": service.app.as_str() })
        );
        if self.has(name, files, &owner) {
            return Ok(false);
        }
        let written = self.replace(name, files, &owner, &|_| Ok(()));
        if written.is_err() {
            // The first error is the one to report. The next export repairs what is left.
            let _ = self.repair(name);
        }
        written.map(|()| true).map_err(failed)
    }

    fn has(&self, service: &str, files: &Texts, owner: &str) -> bool {
        let root = self.target(service);
        let mut wanted: BTreeMap<PathBuf, &str> = files
            .iter()
            .map(|(name, text)| (root.join(name), text.as_str()))
            .collect();
        wanted.insert(root.join(OWNER_FILE), owner);
        let found = files_below(&root, 2).unwrap_or_default();
        found.len() == wanted.len()
            && found.iter().all(|path| {
                wanted
                    .get(path)
                    .is_some_and(|text| read_file(path).is_ok_and(|found| found == **text))
            })
    }

    fn replace(&self, service: &str, files: &Texts, owner: &str, step: Step<'_>) -> io::Result<()> {
        let random = RandomState::new().build_hasher().finish();
        let new = self.path.join(format!(".{service}.new-{random:016x}"));
        let (target, old) = (self.target(service), self.old(service));
        step("create")?;
        fs::create_dir(&new)?;
        step("own")?;
        write_new(&new.join(OWNER_FILE), owner)?;
        for (name, text) in files {
            step("file")?;
            let path = new.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            write_new(&path, text)?;
        }
        sync(&new)?;
        step("move the old one away")?;
        let had_old = exists(&target);
        if had_old {
            fs::rename(&target, &old)?;
        }
        step("move the new one in")?;
        fs::rename(&new, &target)?;
        sync(&self.path)?;
        if had_old {
            step("remove the old one")?;
            remove(&old)?;
        }
        step("end")
    }

    /// Finishes or undoes what a crashed export left.
    fn repair(&self, service: &str) -> io::Result<()> {
        let (target, old) = (self.target(service), self.old(service));
        if exists(&old) {
            if exists(&target) {
                remove(&old)?;
            } else {
                fs::rename(&old, &target)?;
            }
        }
        let prefix = format!(".{service}.new-");
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let is_leftover = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .is_some_and(|random| {
                    random.len() == 16 && random.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
            if is_leftover && is_own_or_empty(&entry.path()) {
                remove(&entry.path())?;
            }
        }
        Ok(())
    }
}

/// Anything that is not a file or a directory counts as a file, so it is noticed as one too many.
fn files_below(directory: &Path, depth: usize) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if depth > 1 && entry.file_type()?.is_dir() && entry.file_name() == OsStr::new(INDEXERS) {
            files.extend(files_below(&entry.path(), depth - 1)?);
        } else {
            files.push(entry.path());
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::core::config::{self, Config};

    const OWNER: &str = "{\n  \"format\": 1,\n  \"type\": \"radarr\"\n}\n";

    fn config() -> Config {
        let text = "version = 1\n[services.radarr]\nurl = \"http://192.0.2.1:7878\"\n";
        config::parse(text, Path::new("/c/config.toml")).unwrap()
    }

    fn texts(value: &str) -> Texts {
        let name = |name: &str| (name.to_owned(), format!("[\"{value}\"]\n"));
        Texts::from([name("tag.json"), name("indexer.json")])
    }

    fn names(directory: &Path) -> Vec<String> {
        names_in(directory).unwrap()
    }

    /// A step that fails leaves the directory as a crash at that point would.
    #[test]
    fn the_next_export_repairs_a_crash_between_every_two_steps() {
        let config = config();
        let service = config.service("radarr").unwrap();
        for had_old in [false, true] {
            let mut crash_at = 0;
            loop {
                let place = tempfile::tempdir().unwrap();
                let directory = ExportDirectory::open(place.path()).unwrap();
                fs::write(place.path().join("mine.txt"), "mine").unwrap();
                if had_old {
                    assert!(directory.write(service, &texts("old")).unwrap());
                }
                let count = Cell::new(0);
                let crash = |_: &str| {
                    count.set(count.get() + 1);
                    if count.get() > crash_at {
                        Err(io::ErrorKind::Other.into())
                    } else {
                        Ok(())
                    }
                };
                let result = directory.replace("radarr", &texts("new"), OWNER, &crash);
                if result.is_ok() {
                    // Every step had its crash.
                    assert_eq!(crash_at, if had_old { 8 } else { 7 });
                    break;
                }
                directory.repair("radarr").unwrap();
                let found = load(place.path(), service).unwrap();
                match found {
                    Some(files) => {
                        let is_whole = |value: &str| {
                            files.len() == 2 && files.values().all(|file| *file == json!([value]))
                        };
                        assert!(
                            is_whole("new") || (had_old && is_whole("old")),
                            "{crash_at}: {files:?}"
                        );
                    }
                    None => assert!(!had_old, "{crash_at}: the old files are gone"),
                }
                directory.write(service, &texts("next")).unwrap();
                assert_eq!(names(place.path()), ["mine.txt", "radarr"], "{crash_at}");
                assert_eq!(
                    load(place.path(), service).unwrap().unwrap()["tag"],
                    json!(["next"])
                );
                crash_at += 1;
            }
        }
    }

    /// The removal of the old directory can stop in the middle too.
    #[test]
    fn a_half_removed_old_directory_is_still_ours() {
        let config = config();
        let service = config.service("radarr").unwrap();
        for with_owner_file in [true, false] {
            let place = tempfile::tempdir().unwrap();
            let directory = ExportDirectory::open(place.path()).unwrap();
            directory.write(service, &texts("new")).unwrap();
            let old = place.path().join(".radarr.old");
            fs::create_dir(&old).unwrap();
            if with_owner_file {
                fs::write(old.join(OWNER_FILE), OWNER).unwrap();
            }
            directory.write(service, &texts("next")).unwrap();
            assert_eq!(names(place.path()), ["radarr"]);
        }
    }

    #[test]
    fn a_failed_write_keeps_the_old_files() {
        let config = config();
        let service = config.service("radarr").unwrap();
        let place = tempfile::tempdir().unwrap();
        let directory = ExportDirectory::open(place.path()).unwrap();
        directory.write(service, &texts("old")).unwrap();
        // This name needs a directory where a file is.
        let mut files = texts("new");
        files.insert("tag.json/x.json".into(), String::new());
        assert!(directory.write(service, &files).is_err());
        assert_eq!(names(place.path()), ["radarr"]);
        assert_eq!(
            load(place.path(), service).unwrap().unwrap()["tag"],
            json!(["old"])
        );
    }

    #[test]
    fn two_exports_cannot_write_at_the_same_time() {
        let place = tempfile::tempdir().unwrap();
        let first = ExportDirectory::open(place.path()).unwrap();
        assert_eq!(
            ExportDirectory::open(place.path()).err().unwrap().kind,
            ErrorKind::Conflict
        );
        drop(first);
        assert!(ExportDirectory::open(place.path()).is_ok());
    }

    #[test]
    fn an_id_that_becomes_a_file_name_cannot_lead_elsewhere() {
        assert!(is_file_id("mediactl-lab_1"));
        for id in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "a.b",
            "a b",
            "\u{e9}",
            "a\0",
            &"a".repeat(101),
        ] {
            assert!(!is_file_id(id), "{id:?}");
        }
    }

    #[test]
    fn a_pipe_in_the_directory_does_not_hang() {
        let config = config();
        let service = config.service("radarr").unwrap();
        let place = tempfile::tempdir().unwrap();
        ExportDirectory::open(place.path())
            .unwrap()
            .write(service, &texts("x"))
            .unwrap();
        let pipe = place.path().join("radarr/tag.json");
        fs::remove_file(&pipe).unwrap();
        nix::unistd::mkfifo(&pipe, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert_eq!(
            load(place.path(), service).unwrap_err().kind,
            ErrorKind::Usage
        );
    }
}
