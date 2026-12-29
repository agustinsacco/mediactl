//! A private home directory for one test. No program of the machine is on its PATH, and no address of the machine is
//! tried by discovery, so a test never reaches a real app.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use mediactl::core::runtime::Runtime;
use tempfile::TempDir;

use super::run::Input;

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

    /// One service, see `service_config`.
    pub fn with_service(name: &str, url: &str, more: &str) -> Self {
        Self::with_config(&service_config(name, url, more))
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
        let mut result = None;
        self.run_host(Input::default(), |host| {
            result = Some(work(&Runtime::new(host, None)));
            0
        });
        result.unwrap()
    }
}

/// A service with one second of patience. `more` holds its other lines.
pub fn service_config(name: &str, url: &str, more: &str) -> String {
    format!("[services.{name}]\nurl = \"{url}\"\ntimeout_seconds = 1\n{more}\n")
}

pub fn write(path: &Path, text: &str, mode: u32) {
    fs::write(path, text).unwrap();
    set_mode(path, mode);
}

pub fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}
