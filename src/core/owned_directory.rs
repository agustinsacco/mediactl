//! Directories that mediactl wrote and replaces as a whole: an exported service, and the installed skill. The new one is
//! written beside the old one and renamed over it, so a crash leaves one of the two, and the next write cleans up.

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use super::error::{Error, ErrorKind, Result};
use super::files::{random_u64, write_new};
use super::output::line;

pub fn is_real_directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir())
}

/// Also true for a symlink that points at nothing.
pub fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn cannot(action: &str, path: &Path, error: &io::Error) -> Error {
    Error::usage(format!(
        "{} can't be {action} ({})",
        line(&path.display().to_string()),
        error.kind()
    ))
}

fn sync(directory: &Path) -> io::Result<()> {
    File::open(directory)?.sync_all()
}

/// Called before each step of a write. A test makes it fail, which is what a crash at that point leaves behind.
pub type Step<'s> = &'s dyn Fn(&str) -> io::Result<()>;

/// The owned directories in one parent, which can hold other things too. No other mediactl writes there meanwhile.
pub struct OwnedDirectories {
    parent: PathBuf,
    /// In each owned directory. It is the first file to come and the last to go, so a half written or half removed
    /// directory is still known as ours.
    owner_file: &'static str,
    is_own: fn(&Path) -> bool,
    lock: File,
}

impl Drop for OwnedDirectories {
    fn drop(&mut self) {
        // As for `FileLock`: closing is not enough while another thread starts a program.
        let _ = self.lock.unlock();
    }
}

impl OwnedDirectories {
    /// Creates the parent when it does not exist.
    pub fn open(
        parent: &Path,
        owner_file: &'static str,
        is_own: fn(&Path) -> bool,
    ) -> Result<Self> {
        fs::create_dir_all(parent).map_err(|error| cannot("created", parent, &error))?;
        let lock = File::open(parent).map_err(|error| cannot("opened", parent, &error))?;
        match lock.try_lock() {
            Ok(()) => Ok(Self {
                parent: parent.to_owned(),
                owner_file,
                is_own,
                lock,
            }),
            Err(TryLockError::WouldBlock) => Err(Error::new(
                ErrorKind::Conflict,
                format!("Another mediactl writes to {}", parent.display()),
            )),
            Err(TryLockError::Error(error)) => Err(cannot("locked", parent, &error)),
        }
    }

    #[cfg(test)]
    pub fn copy_of_the_lock(&self) -> io::Result<File> {
        self.lock.try_clone()
    }

    pub fn target(&self, name: &str) -> PathBuf {
        self.parent.join(name)
    }

    fn old(&self, name: &str) -> PathBuf {
        self.parent.join(format!(".{name}.old"))
    }

    /// Refuses a place that is not ours, before anything is written.
    pub fn check(&self, name: &str) -> Result<()> {
        let conflict = |path: &Path, problem: &str| {
            Error::new(ErrorKind::Conflict, format!("{} {problem}", path.display()))
                .with_hint("Move it away, or use --dir with another directory")
        };
        let target = self.target(name);
        if target.is_symlink() {
            return Err(conflict(
                &target,
                "is a symlink, and mediactl would replace it",
            ));
        }
        if exists(&target) && !(self.is_own)(&target) {
            return Err(conflict(&target, "exists, and mediactl did not write it"));
        }
        let old = self.old(name);
        if exists(&old) && !self.is_own_or_empty(&old) {
            return Err(conflict(
                &old,
                "is in the way, and mediactl did not write it",
            ));
        }
        Ok(())
    }

    /// Replaces the directory `name`. The files are paths below it, and texts.
    pub fn write<'f>(
        &self,
        name: &str,
        files: impl IntoIterator<Item = (&'f str, &'f str)>,
    ) -> Result<()> {
        self.check(name)?;
        self.repair(name)?;
        let files: Vec<_> = files.into_iter().collect();
        self.replace(name, &files, &|_| Ok(())).map_err(|error| {
            // The first error is the one to report. The next write repairs what is left.
            let _ = self.repair(name);
            cannot("written", &self.target(name), &error)
        })
    }

    pub fn replace(&self, name: &str, files: &[(&str, &str)], step: Step<'_>) -> io::Result<()> {
        // Others may be able to write in the parent, so nobody can guess this name.
        let new = self
            .parent
            .join(format!(".{name}.new-{:016x}", random_u64()));
        let (target, old) = (self.target(name), self.old(name));
        step("create")?;
        fs::create_dir(&new)?;
        let is_owner_file = |file: &&&(&str, &str)| file.0 == self.owner_file;
        let owner = files.iter().filter(|file| is_owner_file(&file));
        let others = files.iter().filter(|file| !is_owner_file(&file));
        for (file, text) in owner.chain(others) {
            step("file")?;
            let path = new.join(file);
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
        sync(&self.parent)?;
        if had_old {
            step("remove the old one")?;
            self.remove(&old)?;
        }
        step("end")
    }

    /// Finishes or undoes what a crash left.
    pub fn repair(&self, name: &str) -> Result<()> {
        self.clean_up(name)
            .map_err(|error| cannot("written", &self.target(name), &error))
    }

    fn clean_up(&self, name: &str) -> io::Result<()> {
        let (target, old) = (self.target(name), self.old(name));
        if exists(&old) {
            if exists(&target) {
                self.remove(&old)?;
            } else {
                fs::rename(&old, &target)?;
            }
        }
        let prefix = format!(".{name}.new-");
        for entry in fs::read_dir(&self.parent)? {
            let entry = entry?;
            let is_leftover = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix))
                .is_some_and(|random| {
                    random.len() == 16 && random.bytes().all(|byte| byte.is_ascii_hexdigit())
                });
            if is_leftover && self.is_own_or_empty(&entry.path()) {
                self.remove(&entry.path())?;
            }
        }
        Ok(())
    }

    fn is_own_or_empty(&self, path: &Path) -> bool {
        (self.is_own)(path)
            || (is_real_directory(path)
                && fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_none()))
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_name() == self.owner_file {
                continue;
            }
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        let owner = path.join(self.owner_file);
        if exists(&owner) {
            fs::remove_file(owner)?;
        }
        fs::remove_dir(path)
    }
}
