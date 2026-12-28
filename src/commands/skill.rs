use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde_json::json;

use super::meta::{CHANGED, CommandMeta, Output, Scope, field};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::{random_u64, write_new};
use crate::core::output::Outcome;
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
    let target = directory.join("mediactl");
    let cannot = |error: io::Error| {
        Error::usage(format!(
            "Cannot write the skill to {} ({})",
            target.display(),
            error.kind()
        ))
    };
    let is_there = target.symlink_metadata().is_ok();
    if is_there && !is_own_skill(&target) {
        return Err(Error::new(
            ErrorKind::Conflict,
            format!(
                "{} exists, and it is not the skill of mediactl",
                target.display()
            ),
        )
        .with_hint("Move it away, or use --dir with another directory"));
    }
    let changed = !is_there || !is_current(&target);
    if changed {
        replace(directory, &target).map_err(cannot)?;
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
    let is_directory = target
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_dir());
    let text = fs::read_to_string(target.join("SKILL.md")).unwrap_or_default();
    is_directory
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

/// Writes the new copy beside the old one, then swaps them, so a crash never leaves half a skill. Others may be able to
/// write in `directory`: the new copy has a name that nobody can guess, and uses nothing that is there already.
fn replace(directory: &Path, target: &Path) -> io::Result<()> {
    let random = random_u64();
    let beside = |state: &str| directory.join(format!(".mediactl.{state}-{random:016x}"));
    let (new, old) = (beside("new"), beside("old"));
    fs::create_dir_all(directory)?;
    fs::create_dir(&new)?;
    let swapped = fill(&new).and_then(|()| {
        let had_old = target.exists();
        if had_old {
            fs::rename(target, &old)?;
        }
        fs::rename(&new, target).inspect_err(|_| {
            if had_old {
                // The first error is the one to report.
                let _ = fs::rename(&old, target);
            }
        })?;
        if had_old {
            fs::remove_dir_all(&old)
        } else {
            Ok(())
        }
    });
    if swapped.is_err() && new.exists() {
        fs::remove_dir_all(&new)?;
    }
    swapped
}

fn fill(new: &Path) -> io::Result<()> {
    FILES.iter().try_for_each(|(name, content)| {
        let path = new.join(name);
        fs::create_dir_all(path.parent().unwrap_or(new))?;
        write_new(&path, content)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
