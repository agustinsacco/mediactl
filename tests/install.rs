//! `install.sh`: which address it asks. A whole installation runs in the lab.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Output};

/// Runs the script with a `curl` that writes down its last argument and fails. Returns what it was asked for.
fn install(variables: &[(&str, &str)]) -> (Output, String) {
    let directory = tempfile::tempdir().unwrap();
    let (curl, asked) = (
        directory.path().join("curl"),
        directory.path().join("asked"),
    );
    let script = format!(
        "#!/bin/sh\nfor last; do :; done\necho \"$last\" >> '{}'\nexit 22\n",
        asked.display()
    );
    fs::write(&curl, script).unwrap();
    fs::set_permissions(&curl, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin:/usr/sbin", directory.path().display());
    let output = Command::new("/bin/sh")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/install.sh"))
        .env_clear()
        .envs([("PATH", path.as_str()), ("HOME", "/nonexistent")])
        .envs(variables.iter().copied())
        .output()
        .unwrap();
    assert!(!output.status.success());
    (output, fs::read_to_string(&asked).unwrap_or_default())
}

#[test]
fn a_version_and_another_place_choose_the_address() {
    const REPO: &str = "https://github.com/agustinsacco/mediactl/releases";
    for (variables, start) in [
        (&[][..], format!("{REPO}/latest/download/mediactl-")),
        (
            &[("MEDIACTL_VERSION", "0.1.0")],
            format!("{REPO}/download/v0.1.0/mediactl-"),
        ),
        (
            &[("MEDIACTL_VERSION", "v1.2.3-rc.1+b5")],
            format!("{REPO}/download/v1.2.3-rc.1+b5/mediactl-"),
        ),
        (
            &[("MEDIACTL_BASE_URL", "https://mirror.example/files")],
            "https://mirror.example/files/mediactl-".to_owned(),
        ),
        (
            &[("MEDIACTL_BASE_URL", "file:///tmp/files")],
            "file:///tmp/files/mediactl-".to_owned(),
        ),
    ] {
        let (_, asked) = install(variables);
        assert!(asked.starts_with(&start), "{variables:?}: {asked}");
    }
}

#[test]
fn what_is_no_version_and_an_open_address_are_refused_before_a_download() {
    let version = "MEDIACTL_VERSION";
    let base = "MEDIACTL_BASE_URL";
    for (name, value) in [
        (
            version,
            "0.1.0/../../../../../other-owner/other-repo/releases/download/v9",
        ),
        (version, "../x"),
        (version, "latest"),
        (version, "v"),
        (version, "0.1.0?x"),
        (version, "0.1.0 x"),
        (version, "0.1.0\n"),
        (version, "0.1.0%2f"),
        (base, "http://mirror.example"),
        (base, "ftp://mirror.example"),
        (base, "mirror.example"),
        (base, "-o/tmp/x"),
    ] {
        let (output, asked) = install(&[(name, value)]);
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(name), "{value:?}: {error}");
        assert_eq!(asked, "", "{value:?}");
    }
    // The version counts also when another place is given.
    let both = [(version, "../x"), (base, "https://mirror.example")];
    assert_eq!(install(&both).1, "");
}
