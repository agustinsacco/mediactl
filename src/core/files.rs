//! Where mediactl keeps its files, who may change them, and how a change is written.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError};
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::error::{Error, ErrorKind, Result};

const LOCK_WAIT: Duration = Duration::from_secs(10);
/// A config, a secret store and the config file of an app are far smaller. The limit keeps a wrong path from filling the
/// memory.
pub const MAX_FILE_BYTES: u64 = 4 << 20;

/// The environment of this run. Commands never read the global one.
#[derive(Clone, Default)]
pub struct Env(Vec<(OsString, OsString)>);

impl Env {
    /// An empty value counts as not set.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        self.get_os(name)?.to_str()
    }

    #[must_use]
    pub fn get_os(&self, name: &str) -> Option<&OsStr> {
        self.0
            .iter()
            .find(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.as_os_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.0
            .iter()
            .map(|(key, value)| (key.as_os_str(), value.as_os_str()))
    }

    #[must_use]
    pub fn without(&self, names: &[&str]) -> Self {
        let kept = self.0.iter();
        Self(
            kept.filter(|(key, _)| !names.iter().any(|name| key == name))
                .cloned()
                .collect(),
        )
    }

    pub fn home(&self) -> Result<PathBuf> {
        self.absolute("HOME")
            .ok_or_else(|| Error::not_configured("HOME is not set to an absolute path"))
    }

    /// The XDG specification says to ignore a relative path. Here that also keeps the current directory out.
    fn absolute(&self, name: &str) -> Option<PathBuf> {
        self.get_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    fn xdg(&self, name: &str, below_home: &str) -> Result<PathBuf> {
        let base = match self.absolute(name) {
            Some(path) => path,
            None => self.home()?.join(below_home),
        };
        Ok(base.join("mediactl"))
    }

    pub fn config_file(&self) -> Result<PathBuf> {
        let Some(path) = self.get_os("MEDIACTL_CONFIG").map(PathBuf::from) else {
            return Ok(self.xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml"));
        };
        // A config can run commands, so the current directory must not choose one.
        if path.is_absolute() && path.file_name().is_some() {
            Ok(path)
        } else {
            Err(Error::usage(
                "MEDIACTL_CONFIG must be an absolute path to a file",
            ))
        }
    }

    pub fn cache_dir(&self) -> Result<PathBuf> {
        self.xdg("XDG_CACHE_HOME", ".cache")
    }

    pub fn state_dir(&self) -> Result<PathBuf> {
        self.xdg("XDG_STATE_HOME", ".local/state")
    }
}

impl<K: Into<OsString>, V: Into<OsString>> FromIterator<(K, V)> for Env {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(items: I) -> Self {
        Self(
            items
                .into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        )
    }
}

/// The directory of a file. Every path here is absolute, so there is one.
#[must_use]
pub fn directory_of(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("/"))
}

pub struct TrustedFile {
    pub text: String,
    mode: u32,
    path: PathBuf,
}

impl TrustedFile {
    /// Same rule as ssh: a file that holds secrets must not be open to other users.
    pub fn require_private(&self) -> Result<()> {
        if self.mode & 0o077 == 0 {
            return Ok(());
        }
        Err(insecure(
            &self.path,
            "holds a secret, and other users can read it",
            "600",
        ))
    }
}

/// Reads a file that nobody else can change. `None` when it does not exist.
pub fn read_trusted(path: &Path) -> Result<Option<TrustedFile>> {
    let Some((bytes, mode)) = read_checked(path)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes)
        .map_err(|_| cannot("read", path, &io::ErrorKind::InvalidData.into()))?;
    Ok(Some(TrustedFile {
        text,
        mode,
        path: path.to_owned(),
    }))
}

/// Like `read_trusted`, for a caller that can repair a file whose text is damaged.
pub fn read_trusted_bytes(path: &Path) -> Result<Option<Vec<u8>>> {
    Ok(read_checked(path)?.map(|(bytes, _)| bytes))
}

/// The content and the mode.
fn read_checked(path: &Path) -> Result<Option<(Vec<u8>, u32)>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if is_absent(&error) => return Ok(None),
        Err(error) => return Err(cannot("read", path, &error)),
    };
    // The open file is checked, not the path, so it can't be swapped in between.
    let metadata = file
        .metadata()
        .map_err(|error| cannot("read", path, &error))?;
    if !metadata.is_file() {
        return Err(Error::not_configured(format!(
            "{} is not a file",
            path.display()
        )));
    }
    require_trusted(path, &metadata)?;
    require_trusted_directory(path)?;
    let bytes = read_limited(file, MAX_FILE_BYTES)
        .map_err(|error| cannot("read", path, &error))?
        .ok_or_else(|| Error::not_configured(format!("{} is too large", path.display())))?;
    Ok(Some((bytes, metadata.mode())))
}

/// Everything, or `None` when there is more than `limit`.
pub fn read_limited(source: impl io::Read, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    source.take(limit + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

/// A new file with this text. Fails when something has the name already, also a symlink.
pub fn write_new(path: &Path, text: &str) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// For a name that nobody can guess before. It is no key: do not use it for one.
pub fn random_u64() -> u64 {
    // The standard library seeds it with random bytes of the system.
    RandomState::new().build_hasher().finish()
}

/// Who can write to the directory can replace the file. With a symlink there are two directories.
fn require_trusted_directory(path: &Path) -> Result<()> {
    let real = path
        .canonicalize()
        .map_err(|error| cannot("read", path, &error))?;
    for directory in [directory_of(path), directory_of(&real)] {
        let metadata =
            fs::metadata(directory).map_err(|error| cannot("read", directory, &error))?;
        require_trusted(directory, &metadata)?;
    }
    Ok(())
}

fn require_trusted(path: &Path, metadata: &Metadata) -> Result<()> {
    let me = nix::unistd::geteuid().as_raw();
    if metadata.uid() != me && metadata.uid() != 0 {
        return Err(Error::new(
            ErrorKind::InsecureConfig,
            format!("{} belongs to another user", path.display()),
        )
        .with_hint(format!("Run: sudo chown {me} {}", quoted(path))));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(insecure(path, "can be changed by other users", "go-w"));
    }
    Ok(())
}

fn insecure(path: &Path, problem: &str, mode: &str) -> Error {
    Error::new(
        ErrorKind::InsecureConfig,
        format!("{} {problem}", path.display()),
    )
    .with_hint(format!("Run: chmod {mode} {}", quoted(path)))
}

/// A path as one word of a shell command that a person can copy.
fn quoted(path: &Path) -> String {
    let text = path.display().to_string();
    let plain = |character: char| character.is_ascii_alphanumeric() || "/._-".contains(character);
    if text.chars().all(plain) {
        text
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

pub fn cannot(action: &str, path: &Path, error: &io::Error) -> Error {
    Error::not_configured(format!(
        "Cannot {action} {} ({})",
        path.display(),
        error.kind()
    ))
}

pub fn create_private_dir(path: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| cannot("create", path, &error))
}

/// Held from the read to the rename of every change to the config or the secret store.
pub struct ConfigLock {
    _file: FileLock,
}

impl ConfigLock {
    /// Locks the directory of `config_file`, and creates it when it does not exist.
    pub fn acquire(config_file: &Path) -> Result<Self> {
        Self::acquire_within(config_file, LOCK_WAIT)
    }

    fn acquire_within(config_file: &Path, wait: Duration) -> Result<Self> {
        let path = directory_of(config_file).join("mediactl.lock");
        let lock = FileLock::acquire(&path, wait)?;
        lock.map(|file| Self { _file: file }).ok_or_else(|| {
            Error::new(
                ErrorKind::Timeout,
                "Another mediactl is changing the config",
            )
        })
    }
}

/// An exclusive lock on one file. The kernel drops it when the process ends, however it ends.
pub struct FileLock {
    file: File,
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // Closing is not enough: a program that another thread starts right now has a copy of the file until its exec.
        let _ = self.file.unlock();
    }
}

impl FileLock {
    /// `None` when another process still has the lock after `wait`. Creates the file and its directory.
    pub fn acquire(path: &Path, wait: Duration) -> Result<Option<Self>> {
        let directory = directory_of(path);
        create_private_dir(directory)?;
        let metadata =
            fs::metadata(directory).map_err(|error| cannot("read", directory, &error))?;
        require_trusted(directory, &metadata)?;
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .map_err(|error| cannot("write", path, &error))?;
        let deadline = Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(Self { file })),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(error)) => return Err(cannot("lock", path, &error)),
            }
        }
    }
}

/// Replaces the content in one step, so a crash leaves the old file or the new one.
/// A symlink stays a symlink: its target is replaced. A new file is private.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    write_with(path, content, |from, to| fs::rename(from, to))
}

fn write_with(
    path: &Path,
    content: &[u8],
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> Result<()> {
    let target = match path.canonicalize() {
        Ok(target) => target,
        Err(error) if is_absent(&error) => new_file_target(path)?,
        Err(error) => return Err(cannot("write", path, &error)),
    };
    let write = || -> io::Result<()> {
        let old = match fs::metadata(&target) {
            Ok(metadata) => Some(metadata),
            Err(error) if is_absent(&error) => None,
            Err(error) => return Err(error),
        };
        let temporary = write_temporary(&target, content, old.as_ref())?;
        let renamed = match rename(&temporary, &target) {
            // A bind mount in a container. The caller holds the lock.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::ResourceBusy | io::ErrorKind::CrossesDevices
                ) =>
            {
                rewrite(&target, content)
            }
            other => other,
        };
        if temporary.exists() {
            fs::remove_file(&temporary)?;
        }
        renamed?;
        File::open(directory_of(&target))?.sync_all()
    };
    write().map_err(|error| cannot("write", path, &error))
}

/// A symlink that points at nothing must not be replaced by a file without a word.
fn new_file_target(path: &Path) -> Result<PathBuf> {
    if path.is_symlink() {
        return Err(Error::not_configured(format!(
            "{} is a symlink to a file that does not exist",
            path.display()
        )));
    }
    Ok(path.to_owned())
}

fn write_temporary(target: &Path, content: &[u8], old: Option<&Metadata>) -> io::Result<PathBuf> {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let mut name = OsString::from(".");
    name.push(target.file_name().unwrap_or_default());
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let path = target.with_file_name(name);
    // A run that was killed can leave this name behind. The caller holds the lock.
    match fs::remove_file(&path) {
        Err(error) if !is_absent(&error) => return Err(error),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    let filled = (|| {
        file.write_all(content)?;
        if let Some(old) = old {
            let created = file.metadata()?;
            if (created.uid(), created.gid()) != (old.uid(), old.gid()) {
                std::os::unix::fs::fchown(&file, Some(old.uid()), Some(old.gid()))?;
            }
            file.set_permissions(fs::Permissions::from_mode(old.mode() & 0o7777))?;
        }
        file.sync_all()
    })();
    if let Err(error) = filled {
        fs::remove_file(&path)?;
        return Err(error);
    }
    Ok(path)
}

fn rewrite(target: &Path, content: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).truncate(true).open(target)?;
    file.write_all(content)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    #[test]
    fn a_file_lock_is_held_by_one_and_free_after_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new/some.lock");
        let first = FileLock::acquire(&path, Duration::ZERO).unwrap();
        assert!(first.is_some());
        let wait = Duration::from_millis(30);
        assert!(FileLock::acquire(&path, wait).unwrap().is_none());
        let copy = first.as_ref().unwrap().file.try_clone().unwrap();
        drop(first);
        assert!(
            FileLock::acquire(&path, Duration::ZERO).unwrap().is_some(),
            "a copy in another program does not keep it"
        );
        drop(copy);
        fs::set_permissions(directory_of(&path), fs::Permissions::from_mode(0o777)).unwrap();
        let open = FileLock::acquire(&path, Duration::ZERO).err().unwrap();
        assert_eq!(open.kind, ErrorKind::InsecureConfig);
    }

    fn scratch() -> (TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path().join("config.toml");
        (directory, path)
    }

    fn put(path: &Path, mode: u32) {
        fs::write(path, "old").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().mode() & 0o777
    }

    fn kind(result: Result<Option<TrustedFile>>) -> Option<ErrorKind> {
        result.err().map(|error| error.kind)
    }

    #[test]
    fn paths_never_depend_on_the_current_directory() {
        let env = |items: &[(&str, &str)]| items.iter().copied().collect::<Env>();
        assert_eq!(
            env(&[("HOME", "/home/a")]).config_file().unwrap(),
            Path::new("/home/a/.config/mediactl/config.toml")
        );
        assert_eq!(
            env(&[("HOME", "/home/a"), ("XDG_CONFIG_HOME", ".")])
                .config_file()
                .unwrap(),
            Path::new("/home/a/.config/mediactl/config.toml")
        );
        assert_eq!(
            env(&[("XDG_STATE_HOME", "/s")]).state_dir().unwrap(),
            Path::new("/s/mediactl")
        );
        assert_eq!(
            env(&[("MEDIACTL_CONFIG", "config.toml")])
                .config_file()
                .unwrap_err()
                .kind,
            ErrorKind::Usage
        );
        assert!(env(&[]).config_file().is_err());
    }

    #[test]
    fn a_file_or_directory_that_others_can_change_is_refused() {
        let (directory, path) = scratch();
        assert!(read_trusted(&path).unwrap().is_none());
        put(&path, 0o660);
        let error = read_trusted(&path).err().unwrap();
        assert_eq!(error.kind, ErrorKind::InsecureConfig);
        assert_eq!(
            error.hint.unwrap(),
            format!("Run: chmod go-w {}", path.display())
        );
        put(&path, 0o644);
        assert!(
            read_trusted(&path)
                .unwrap()
                .unwrap()
                .require_private()
                .is_err()
        );
        put(&path, 0o600);
        read_trusted(&path)
            .unwrap()
            .unwrap()
            .require_private()
            .unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(kind(read_trusted(&path)), Some(ErrorKind::InsecureConfig));
    }

    #[test]
    fn a_text_that_is_not_utf8_can_still_be_read_as_bytes() {
        let (_directory, path) = scratch();
        assert_eq!(read_trusted_bytes(&path).unwrap(), None);
        put(&path, 0o600);
        fs::write(&path, b"a\xc3").unwrap();
        assert_eq!(kind(read_trusted(&path)), Some(ErrorKind::NotConfigured));
        assert_eq!(read_trusted_bytes(&path).unwrap().unwrap(), b"a\xc3");
        put(&path, 0o660);
        let error = read_trusted_bytes(&path).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InsecureConfig);
    }

    #[test]
    fn the_directory_behind_a_symlink_counts_too() {
        let (_directory, link) = scratch();
        let (other, target) = scratch();
        put(&target, 0o600);
        symlink(&target, &link).unwrap();
        assert!(read_trusted(&link).unwrap().is_some());
        fs::set_permissions(other.path(), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(kind(read_trusted(&link)), Some(ErrorKind::InsecureConfig));
    }

    #[test]
    fn a_write_keeps_the_symlink_and_the_mode_and_leaves_nothing_behind() {
        let (directory, link) = scratch();
        let (_other, target) = scratch();
        put(&target, 0o640);
        symlink(&target, &link).unwrap();
        write_atomic(&link, b"new").unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(mode(&target), 0o640);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        assert_eq!(fs::read_dir(directory_of(&target)).unwrap().count(), 1);
    }

    #[test]
    fn a_new_file_is_private_and_a_dangling_symlink_is_refused() {
        let (directory, path) = scratch();
        write_atomic(&path, b"new").unwrap();
        assert_eq!(mode(&path), 0o600);
        let link = directory.path().join("link");
        symlink(directory.path().join("nothing"), &link).unwrap();
        assert!(write_atomic(&link, b"x").is_err());
        assert!(link.is_symlink());
    }

    #[test]
    fn a_bind_mount_is_rewritten_in_place() {
        let (directory, path) = scratch();
        put(&path, 0o600);
        let inode = fs::metadata(&path).unwrap().ino();
        let busy = |_: &Path, _: &Path| Err(io::ErrorKind::ResourceBusy.into());
        write_with(&path, b"new", busy).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_write_leaves_the_old_file() {
        let (directory, path) = scratch();
        put(&path, 0o600);
        let denied = |_: &Path, _: &Path| Err(io::ErrorKind::PermissionDenied.into());
        assert!(write_with(&path, b"new", denied).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "old");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_second_lock_waits_and_then_gives_up() {
        let (_directory, path) = scratch();
        let first = ConfigLock::acquire(&path).unwrap();
        let second = ConfigLock::acquire_within(&path, Duration::from_millis(50));
        assert_eq!(second.err().unwrap().kind, ErrorKind::Timeout);
        drop(first);
        ConfigLock::acquire_within(&path, Duration::ZERO).unwrap();
    }
}
