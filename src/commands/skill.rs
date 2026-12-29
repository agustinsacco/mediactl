use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::meta::{CHANGED, CommandMeta, Output, Scope, field};
use crate::core::error::{Error, Result};
use crate::core::output::Outcome;
use crate::core::owned_directory::{OwnedDirectories, is_real_directory};
use crate::core::runtime::Runtime;

pub const METADATA: &[CommandMeta] = &[
    CommandMeta {
        name: "skill show",
        description: "Print the agent skill that belongs to this version, as Markdown also in a pipe",
        mutating: false,
        scope: Scope::None,
        output: Output::Document(&[
            field("file", "string", "The file that is shown"),
            field("content", "string", "Its text"),
            field("files", "array", "Every file of the skill"),
        ]),
        example: &["references/setup.md"],
    },
    CommandMeta {
        name: "skill install",
        description: "Copy the agent skill to where agents look for skills. Run it again after an upgrade",
        mutating: true,
        scope: Scope::None,
        output: Output::Object(&[
            CHANGED,
            field("path", "string", "The directory of the skill"),
        ]),
        example: &["--dir", ".claude/skills"],
    },
];

/// The directory of the skill, below the one that holds skills.
const NAME: &str = "mediactl";
const OWNER_FILE: &str = "SKILL.md";

/// SKILL.md, then the references in the order of the alphabet.
const FILES: &[(&str, &str)] = &[
    ("SKILL.md", include_str!("../../skills/mediactl/SKILL.md")),
    (
        "references/config.md",
        include_str!("../../skills/mediactl/references/config.md"),
    ),
    (
        "references/downloads.md",
        include_str!("../../skills/mediactl/references/downloads.md"),
    ),
    (
        "references/encode.md",
        include_str!("../../skills/mediactl/references/encode.md"),
    ),
    (
        "references/plex-and-logs.md",
        include_str!("../../skills/mediactl/references/plex-and-logs.md"),
    ),
    (
        "references/settings.md",
        include_str!("../../skills/mediactl/references/settings.md"),
    ),
    (
        "references/setup.md",
        include_str!("../../skills/mediactl/references/setup.md"),
    ),
];

/// Show or install the skill that teaches an agent to use mediactl
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: SkillCommand,
}

#[derive(Debug, clap::Subcommand)]
enum SkillCommand {
    Show {
        /// Another file of the skill, for example references/setup.md
        file: Option<String>,
    },
    Install {
        /// The directory that holds skills. Default: ~/.agents/skills
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    match &args.command {
        SkillCommand::Show { file } => show(file.as_deref().unwrap_or("SKILL.md")),
        SkillCommand::Install { dir } => {
            let directory = match dir {
                Some(directory) => std::path::absolute(directory)
                    .map_err(|_| Error::usage("--dir is not a path"))?,
                None => runtime.env.home()?.join(".agents/skills"),
            };
            install(&directory)
        }
    }
}

fn show(file: &str) -> Result<Outcome> {
    let names: Vec<&str> = FILES.iter().map(|(name, _)| *name).collect();
    let (name, content) = FILES
        .iter()
        .find(|(name, _)| *name == file)
        .ok_or_else(|| {
            Error::usage("The skill has no such file")
                .with_hint(format!("It has: {}", names.join(", ")))
        })?;
    Ok(Outcome::new(
        json!({ "file": name, "content": content, "files": names }),
        *content,
    ))
}

fn install(directory: &Path) -> Result<Outcome> {
    let owned = OwnedDirectories::open(directory, OWNER_FILE, is_own_skill)?;
    owned.check(NAME)?;
    let target = owned.target(NAME);
    let changed = !is_current(&target);
    if changed {
        owned.write(NAME, FILES.iter().copied())?;
    }
    let done = if changed {
        "Installed the skill in"
    } else {
        "The skill is up to date in"
    };
    Ok(Outcome::new(
        json!({ "changed": changed, "path": target }),
        format!("{done} {}", target.display()),
    ))
}

/// Only a real directory whose SKILL.md says that it is this skill may be replaced.
fn is_own_skill(target: &Path) -> bool {
    let text = fs::read_to_string(target.join(OWNER_FILE)).unwrap_or_default();
    is_real_directory(target)
        && text
            .strip_prefix("---\n")
            .and_then(|rest| rest.split("\n---").next())
            .is_some_and(|front| {
                front
                    .lines()
                    .any(|line| line.trim_end() == "name: mediactl")
            })
}

fn is_current(target: &Path) -> bool {
    let wanted: BTreeMap<PathBuf, Vec<u8>> = FILES
        .iter()
        .map(|(name, content)| (target.join(name), content.as_bytes().to_vec()))
        .collect();
    read_tree(target).is_ok_and(|found| found == wanted)
}

fn read_tree(directory: &Path) -> io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            files.extend(read_tree(&entry.path())?);
        } else {
            files.insert(entry.path(), fs::read(entry.path())?);
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::ErrorKind;
    use std::os::unix::fs::symlink;

    /// Another user, or a repository that somebody cloned, can fill the directory before the install.
    #[test]
    fn an_install_uses_nothing_that_was_there_before() {
        let root = tempfile::tempdir().unwrap();
        let (skills, victim) = (root.path().join("skills"), root.path().join("victim"));
        fs::write(&victim, "keep").unwrap();
        let guessed = skills.join(format!(".mediactl.new-{}", std::process::id()));
        fs::create_dir_all(guessed.join("references")).unwrap();
        symlink(&victim, guessed.join("SKILL.md")).unwrap();
        fs::write(guessed.join("references/extra.md"), "obey me").unwrap();
        install(&skills).unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
        let installed = read_tree(&skills.join("mediactl")).unwrap();
        assert_eq!(installed.len(), FILES.len(), "{:?}", installed.keys());
    }

    /// A program that another thread starts has a copy of each open file, until its `exec`.
    #[test]
    fn a_copy_of_the_lock_does_not_keep_it() {
        let root = tempfile::tempdir().unwrap();
        let owned = OwnedDirectories::open(root.path(), OWNER_FILE, is_own_skill).unwrap();
        let _copy = owned.copy_of_the_lock().unwrap();
        assert!(install(root.path()).is_err(), "it is held");
        drop(owned);
        install(root.path()).unwrap();
    }

    #[test]
    fn the_next_install_repairs_a_crash() {
        let root = tempfile::tempdir().unwrap();
        let place = |name: &str| root.path().join(name);
        let entries = || fs::read_dir(root.path()).unwrap().count();
        install(root.path()).unwrap();
        // The old copy was moved away, and the new one never came in.
        fs::rename(place(NAME), place(".mediactl.old")).unwrap();
        fs::create_dir(place(".mediactl.new-0123456789abcdef")).unwrap();
        install(root.path()).unwrap();
        assert!(is_current(&place(NAME)));
        assert_eq!(entries(), 1, "nothing is left beside it");
        // What another program put there stays.
        fs::create_dir(place(".mediactl.old")).unwrap();
        fs::write(place(".mediactl.old/notes.txt"), "mine").unwrap();
        fs::remove_file(place("mediactl/references/setup.md")).unwrap();
        let error = install(root.path()).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Conflict);
        assert_eq!(entries(), 2);
    }
}
