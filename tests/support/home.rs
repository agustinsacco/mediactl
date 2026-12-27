//! A private home directory for one test. No program of the machine is on its PATH, and no address of the machine is
//! tried by discovery, so a test never reaches a real app.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use jiff::tz::TimeZone;
use mediactl::core::runtime::{Host, Runtime};
use tempfile::TempDir;

pub struct Home {
    pub directory: TempDir,
    env: BTreeMap<String, String>,
}

impl Home {
    pub fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name).to_str().unwrap().to_owned();
        let env = BTreeMap::from([
            ("HOME".to_owned(), path("home")),
            ("PATH".to_owned(), path("bin")),
        ]);
        for name in ["home", "bin"] {
            fs::create_dir(directory.path().join(name)).unwrap();
        }
        Self { directory, env }
    }

    pub fn with_config(services: &str) -> Self {
        let home = Self::new();
        home.write_config(&format!("version = 1\n{services}"));
        home
    }

    pub fn set_env(&mut self, name: &str, value: &str) -> &mut Self {
        self.env.insert(name.into(), value.into());
        self
    }

    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    pub fn config_dir(&self) -> PathBuf {
        self.directory.path().join("home/.config/mediactl")
    }

    pub fn config_path(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }

    pub fn config_text(&self) -> String {
        fs::read_to_string(self.config_path()).unwrap()
    }

    pub fn write_config(&self, text: &str) {
        fs::create_dir_all(self.config_dir()).unwrap();
        set_mode(&self.config_dir(), 0o700);
        write(&self.config_path(), text, 0o600);
    }

    /// Puts a shell script on the PATH of this test.
    pub fn add_program(&self, name: &str, script: &str) {
        let path = self.directory.path().join("bin").join(name);
        write(
            &path,
            &format!("#!/bin/sh\nPATH=/usr/bin:/bin\n{script}\n"),
            0o755,
        );
    }

    /// Gives a runtime to code that is below the commands.
    pub fn with_runtime<T>(&self, work: impl FnOnce(&Runtime) -> T) -> T {
        let mut host = Host {
            env: self
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            stdin: &mut io::empty(),
            stdout: &mut io::sink(),
            stderr: &mut io::sink(),
            stdin_is_terminal: false,
            stdout_is_terminal: false,
            stderr_is_terminal: false,
            read_hidden: &mut |_| Err(io::ErrorKind::Unsupported.into()),
            now: || "2026-06-15T12:00:00Z".parse().unwrap(),
            time_zone: TimeZone::UTC,
            local_hosts: Vec::new(),
        };
        work(&Runtime::new(&mut host, None))
    }
}

pub fn write(path: &Path, text: &str, mode: u32) {
    fs::write(path, text).unwrap();
    set_mode(path, mode);
}

pub fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}
