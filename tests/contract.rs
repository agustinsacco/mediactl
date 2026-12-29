//! The promises to programs: the schema, the errors, the skill and the README agree with what the tool does.

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use mediactl::cli;
use mediactl::commands::meta::{CommandMeta, Output, Scope};
use mediactl::core::error::ErrorKind;
use regex::Regex;
use serde_json::{Value, json};
use support::run::called;
use support::{Home, Input};

/// The full path of everything that runs, also of a group that is a command itself, such as `queue` beside `queue retry`.
fn runnable(command: &clap::Command, path: &str) -> Vec<String> {
    let children: Vec<&clap::Command> = command
        .get_subcommands()
        .filter(|child| child.get_name() != "help")
        .collect();
    let is_root = path.is_empty();
    let runs = children.is_empty() || (!is_root && !command.is_subcommand_required_set());
    let own = runs.then(|| path.trim().to_owned());
    let below = children
        .into_iter()
        .flat_map(|child| runnable(child, &format!("{path} {}", child.get_name())));
    own.into_iter().chain(below).collect()
}

#[test]
fn a_group_can_be_a_command_too() {
    let retry = clap::Command::new("retry");
    let queue = clap::Command::new("queue").subcommand(retry.clone());
    let root = |queue: clap::Command| clap::Command::new("mediactl").subcommand(queue);
    assert_eq!(runnable(&root(queue.clone()), ""), ["queue", "queue retry"]);
    let only_group = root(queue.subcommand_required(true));
    assert_eq!(runnable(&only_group, ""), ["queue retry"]);

    let meta = |name| CommandMeta {
        name,
        description: "",
        mutating: false,
        scope: Scope::None,
        output: Output::Any,
        example: &[],
    };
    let all = [meta("queue"), meta("queue retry")];
    for (argv, name) in [
        (
            &["queue", "retry", "5", "--service", "radarr"][..],
            "queue retry",
        ),
        (&["--json", "queue", "--service", "radarr"], "queue"),
    ] {
        assert_eq!(called(all.iter(), argv).unwrap().name, name);
    }
}

#[test]
fn every_command_has_metadata_and_all_metadata_has_a_command() {
    let defined = runnable(&cli::command(), "");
    let described: Vec<String> = cli::metadata().map(|meta| meta.name.to_owned()).collect();
    let set = |names: &[String]| names.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(set(&defined), set(&described));
    assert_eq!(
        described.len(),
        set(&described).len(),
        "a name is there twice"
    );
}

#[test]
fn the_metadata_is_complete() {
    for meta in cli::metadata() {
        assert!(!meta.description.is_empty(), "{}", meta.name);
        let levels = match meta.output {
            Output::Object(fields) | Output::Document(fields) => vec![fields],
            Output::List { item, also } => vec![item, also],
            Output::Any => Vec::new(),
        };
        for fields in levels {
            let names: BTreeSet<&str> = fields.iter().map(|field| field.name).collect();
            assert_eq!(names.len(), fields.len(), "{} has a field twice", meta.name);
        }
        if let Scope::One(apps) | Scope::Many(apps) = meta.scope {
            assert!(!apps.is_empty(), "{}", meta.name);
        }
    }
    let mutating: Vec<&str> = cli::metadata()
        .filter(|meta| meta.mutating)
        .map(|meta| meta.name)
        .collect();
    for name in [
        "init",
        "secret set",
        "secret rm",
        "api",
        "skill install",
        "queue retry",
        "queue import",
        "indexers",
        "movie add",
        "movie search",
        "movie grab",
        "movie replace",
        "show add",
        "show search",
        "show grab",
        "show monitor",
        "show replace",
        "plex scan",
        "encode pause",
        "encode resume",
        "encode retry",
        "encode guard",
        "config export",
        "config apply",
    ] {
        assert!(mutating.contains(&name), "{name} changes something");
    }
    for name in [
        "discover",
        "doctor",
        "status",
        "errors",
        "check",
        "logs",
        "encode status",
        "encode errors",
        "encode job",
        "plex sessions",
        "plex access",
        "config diff",
        "secret list",
        "schema",
        "skill show",
        "queue",
        "history",
        "torrents",
        "movie find",
        "movie list",
        "movie releases",
        "show find",
        "show list",
        "show releases",
        "show files",
    ] {
        assert!(!mutating.contains(&name), "{name} changes nothing");
    }
}

/// The names of the arguments of a command.
fn arguments(name: &str) -> BTreeSet<String> {
    let root = cli::command();
    let command = name
        .split(' ')
        .try_fold(&root, |command, word| command.find_subcommand(word))
        .unwrap();
    command
        .get_arguments()
        .map(|arg| arg.get_id().to_string())
        .collect()
}

/// An installed binary brings only the skill, so a key that is missing there can't be found.
#[test]
fn the_skill_names_every_key_of_the_config() {
    let source = include_str!("../src/core/config.rs");
    let shown = include_str!("../skills/mediactl/references/config.md");
    let tables = Regex::new(r"(?s)struct Raw\w+ \{\n(.*?)\n\}").unwrap();
    let keys = Regex::new(r"(?m)^    (?:r#)?([a-z_]+): ").unwrap();
    let words: BTreeSet<&str> = shown
        .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .collect();
    let missing: Vec<&str> = tables
        .captures_iter(source)
        .flat_map(|table| keys.captures_iter(table.get(1).unwrap().as_str()))
        .map(|key| key.get(1).unwrap().as_str())
        .filter(|key| !words.contains(key))
        .collect();
    assert_eq!(missing, Vec::<&str>::new());
}

#[test]
fn the_scope_says_how_the_service_is_chosen() {
    for meta in cli::metadata() {
        let arguments = arguments(meta.name);
        let has_option = arguments.contains("service") || arguments.contains("services");
        // `api radarr`, `logs radarr`, `secret set radarr.api_key`
        let is_named = ["api", "logs", "secret set", "secret rm"].contains(&meta.name);
        let is_right = match meta.scope {
            Scope::None => !has_option && !is_named,
            Scope::One(_) => has_option || is_named,
            Scope::Many(_) => arguments.contains("services"),
        };
        assert!(is_right, "{}: {arguments:?}", meta.name);
    }
}

#[test]
fn the_design_names_each_list_without_a_limit() {
    let design = include_str!("../docs/design.md");
    let (_, rest) = design
        .split_once("a test compares the schema with this list:\n")
        .unwrap();
    let words = Regex::new("`([^`]+)`").unwrap();
    let named: BTreeSet<&str> = rest
        .lines()
        .take_while(|line| line.starts_with("  - "))
        // What stands behind the list of names is a reason.
        .filter_map(|line| line.split_once(": ")?.1.split(". ").next())
        .flat_map(|names| words.captures_iter(names))
        .map(|name| name.get(1).unwrap().as_str())
        .collect();
    let without: BTreeSet<&str> = cli::metadata()
        .filter(|meta| matches!(meta.output, Output::List { .. }))
        .filter(|meta| !arguments(meta.name).contains("limit"))
        .map(|meta| meta.name)
        .collect();
    assert_eq!(named, without);
}

/// The specification has one `mutating` for a command, so `api` keeps it and names the option that makes it safe.
#[test]
fn a_command_that_can_be_told_to_change_nothing_says_how() {
    let schema = Home::new().run(&["schema"]).json;
    let commands = schema["commands"].as_array().unwrap().iter();
    let with_option: Vec<_> = commands
        .filter(|command| !command["read_only_with"].is_null())
        .map(|command| {
            (
                &command["name"],
                &command["mutating"],
                &command["read_only_with"],
            )
        })
        .collect();
    assert_eq!(
        with_option,
        [(&json!("api"), &json!(true), &json!("--read-only"))]
    );
}

#[test]
fn every_example_and_every_group_is_accepted_by_the_command_line() {
    for meta in cli::metadata() {
        let argv: Vec<&str> = meta
            .name
            .split(' ')
            .chain(meta.example.iter().copied())
            .collect();
        let parsed = cli::command().try_get_matches_from(std::iter::once("mediactl").chain(argv));
        assert!(parsed.is_ok(), "{}: {}", meta.name, parsed.unwrap_err());
    }
    for group in cli::command().get_subcommands() {
        assert!(
            group.get_about().is_some(),
            "{} has no description",
            group.get_name()
        );
    }
}

#[test]
fn the_schema_follows_the_cli_spec() {
    let specification: Value =
        serde_json::from_str(include_str!("vendor/clispec-v0.2.json")).unwrap();
    let validator = jsonschema::validator_for(&specification).unwrap();
    let home = Home::new();
    let all = home.run(&["schema"]);
    assert_eq!(all.code, 0);
    let problems: Vec<String> = validator
        .iter_errors(&all.json)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect();
    assert_eq!(problems, Vec::<String>::new());
    assert!(!validator.is_valid(&serde_json::json!({"clispec": "0.2"})));

    let count = |argv: &[&str]| home.run(argv).json["commands"].as_array().unwrap().len();
    assert_eq!(count(&["schema"]), cli::metadata().count());
    assert_eq!(count(&["schema", "secret", "set"]), 1);
    assert_eq!(count(&["schema", "secret"]), 3);
}

#[test]
fn a_shared_option_has_the_same_words_and_its_own_default() {
    let schema = Home::new().run(&["schema"]).json;
    let found = |option: &str| -> Vec<(String, String, String)> {
        let commands = schema["commands"].as_array().unwrap().iter();
        commands
            .flat_map(|command| {
                let args = command["args"].as_array().unwrap().iter();
                args.map(move |arg| (command["name"].as_str().unwrap(), arg))
            })
            .filter(|(_, arg)| arg["name"] == option)
            .map(|(command, arg)| {
                let text = |key: &str| arg[key].as_str().unwrap_or("none").to_owned();
                (command.to_owned(), text("default"), text("description"))
            })
            .collect()
    };
    let defaults = |option: &str| -> Vec<String> {
        let all = found(option);
        assert!(
            all.iter().all(|(_, _, words)| *words == all[0].2),
            "{all:?}"
        );
        all.iter()
            .map(|(command, default, _)| format!("{command} {default}"))
            .collect()
    };
    assert_eq!(
        defaults("--since"),
        [
            "errors 24h",
            "history 7d",
            "logs 1h",
            "plex history 7d",
            "plex access 24h",
            "encode errors 7d"
        ]
    );
    assert_eq!(
        defaults("--limit"),
        [
            "errors 20",
            "queue 100",
            "history 50",
            "torrents 100",
            "logs 200",
            "movie find 20",
            "movie list 100",
            "movie releases 40",
            "show find 20",
            "show list 100",
            "show releases 40",
            "show files 100",
            "plex history 100",
            "encode errors 20",
            "config diff 500"
        ]
    );
}

#[test]
fn exit_codes_are_stable() {
    // These are public. A program branches on them.
    let expected = [
        ("internal", 1),
        ("usage", 2),
        ("not_configured", 3),
        ("auth", 4),
        ("unreachable", 5),
        ("timeout", 6),
        ("not_found", 7),
        ("bad_response", 8),
        ("conflict", 9),
        ("insecure_config", 10),
        ("input_required", 11),
        ("partial", 12),
        ("rejected", 13),
        ("tls", 14),
        ("unknown_outcome", 15),
    ];
    let found = ErrorKind::ALL.map(|kind| (kind.as_str(), kind.exit_code()));
    assert_eq!(found, expected);
}

#[test]
fn an_error_is_one_json_line_and_nothing_is_on_stdout() {
    let home = Home::new();
    for (argv, code) in [
        (&["nope"][..], 2),
        (&["status", "--bogus"], 2),
        (&["status", "--output", "xml"], 2),
        (&["status", "--output", "text", "--json"], 2),
        (&["secret"], 2),
        (&["api"], 2),
        (&["schema", "nope"], 2),
        (&["status"], 3),
        (&["init"], 11),
    ] {
        let run = home.run(argv);
        assert_eq!((run.code, run.out.as_str()), (code, ""), "{argv:?}");
        assert_eq!(run.err.lines().count(), 1, "{argv:?}: {}", run.err);
        let error = run.error();
        let keys: Vec<&String> = error.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["hint", "kind", "message"]);
    }
    let person = Input {
        stdout_is_terminal: true,
        ..Input::default()
    };
    let text = home.run_with(&["status"], person).err;
    assert_eq!(
        text,
        "mediactl: There is no config yet\n  Run: mediactl init\n"
    );
}

#[test]
fn help_shows_the_way_to_agents() {
    for argv in [&[][..], &["--help"]] {
        let run = Home::new().run(argv);
        assert_eq!(run.code, 0);
        for words in ["mediactl schema", "mediactl skill show", "mediactl init"] {
            assert!(run.out.contains(words), "{words}");
        }
    }
    let version = Home::new().run(&["--version"]).out;
    assert_eq!(
        version,
        concat!("mediactl ", env!("CARGO_PKG_VERSION"), "\n")
    );
}

fn documents() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let run = Home::new().run(&["skill", "show", "--json"]);
    let names = run.json["files"].as_array().unwrap().iter();
    names
        .map(|name| format!("skills/mediactl/{}", name.as_str().unwrap()))
        .chain(["README.md".to_owned()])
        .map(|name| (name.clone(), fs::read_to_string(root.join(name)).unwrap()))
        .collect()
}

/// The commands in fenced blocks and inline code. Prose may say anything.
fn commands_in(text: &str) -> Vec<String> {
    let code = Regex::new(r"(?s)```.*?```|`[^`\n]+`").unwrap();
    let command = Regex::new(r"(?m)(?:^|`|\| ?)mediactl ([^`\n|]+)").unwrap();
    let blocks = code.find_iter(text).map(|block| block.as_str());
    blocks
        .flat_map(|block| {
            command
                .captures_iter(block)
                .map(|found| found[1].to_owned())
        })
        .map(|line| {
            line.split(" #")
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned()
        })
        .collect()
}

/// Follows the words of a command as far as they are subcommands.
fn check_command(line: &str, file: &str) {
    let words: Vec<&str> = line.split_whitespace().collect();
    let root = cli::command();
    let mut command = &root;
    for word in &words {
        match command.find_subcommand(word) {
            Some(child) => command = child,
            None => break,
        }
    }
    assert!(
        command.get_name() != "mediactl" || words.first().is_some_and(|word| word.starts_with('-')),
        "{file}: there is no command `mediactl {line}`"
    );
    let is_known = |word: &str| {
        let flag = word.split('=').next().unwrap_or_default();
        matches!(flag, "--help" | "-h" | "--version" | "-V" | "-")
            || command
                .get_arguments()
                .chain(root.get_arguments())
                .any(|arg| {
                    arg.get_long()
                        .is_some_and(|long| flag == format!("--{long}"))
                        || arg
                            .get_short()
                            .is_some_and(|short| flag == format!("-{short}"))
                })
    };
    for word in words.iter().filter(|word| word.starts_with('-')) {
        assert!(is_known(word), "{file}: `mediactl {line}` has no {word}");
    }
}

#[test]
fn the_skill_and_the_readme_name_only_real_commands_and_flags() {
    for (file, text) in documents() {
        let commands = commands_in(&text);
        assert!(!commands.is_empty(), "{file} names no command");
        for line in commands {
            check_command(&line, &file);
        }
    }
}

#[test]
fn the_skill_has_every_file_and_names_every_command() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let on_disk = fs::read_dir(root.join("skills/mediactl/references")).unwrap();
    let documents = documents();
    assert_eq!(on_disk.count() + 2, documents.len(), "SKILL.md and README");
    let named: Vec<String> = documents
        .iter()
        .filter(|(file, _)| file.starts_with("skills/"))
        .flat_map(|(_, text)| commands_in(text))
        .collect();
    for meta in cli::metadata() {
        // An agent does not need them for its work.
        if matches!(meta.name, "completions" | "skill install") {
            continue;
        }
        let is_named = named.iter().any(|line| {
            line.strip_prefix(meta.name)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        });
        assert!(is_named, "the skill does not say `mediactl {}`", meta.name);
    }
}

#[test]
#[should_panic(expected = "there is no command")]
fn an_invented_command_is_noticed() {
    check_command("nope --json", "test");
}

#[test]
#[should_panic(expected = "has no --nope")]
fn an_invented_flag_is_noticed() {
    check_command("status --nope", "test");
}

#[test]
fn links_between_the_skill_files_work() {
    let link = Regex::new(r"\]\(([^)#:]+)\)").unwrap();
    for (file, text) in documents() {
        let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join(&file);
        for found in link.captures_iter(&text) {
            let target = directory.parent().unwrap().join(&found[1]);
            assert!(target.exists(), "{file}: {}", &found[1]);
        }
    }
}

#[test]
fn the_skill_has_a_valid_front_matter() {
    let text = Home::new().run(&["skill", "show", "-o", "text"]).out;
    let front = text
        .strip_prefix("---\n")
        .unwrap()
        .split("\n---\n")
        .next()
        .unwrap();
    let value = |key: &str| {
        let line = front
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}: ")));
        line.unwrap_or_else(|| panic!("no {key}")).to_owned()
    };
    assert_eq!(value("name"), "mediactl");
    assert!((1..=1024).contains(&value("description").len()));
    assert!(value("compatibility").len() <= 500);
}

#[test]
fn skill_install_is_repeatable_and_replaces_only_itself() {
    let home = Home::new();
    let directory = home.directory.path().join("skills");
    let argv = ["skill", "install", "--dir", directory.to_str().unwrap()];
    assert_eq!(home.run(&argv).json["changed"], true);
    assert_eq!(home.run(&argv).json["changed"], false);

    let skill = directory.join("mediactl");
    fs::write(skill.join("references/setup.md"), "old").unwrap();
    fs::write(skill.join("references/gone.md"), "from an old version").unwrap();
    assert_eq!(home.run(&argv).json["changed"], true);
    assert!(!skill.join("references/gone.md").exists());
    let entries = || fs::read_dir(&directory).unwrap().count();
    assert_eq!(entries(), 1, "nothing is left beside it");

    fs::write(
        skill.join("SKILL.md"),
        "---\nname: other\n---\nname: mediactl\n",
    )
    .unwrap();
    assert_eq!(home.run(&argv).kind(), "conflict");
    assert!(
        fs::read_to_string(skill.join("SKILL.md"))
            .unwrap()
            .contains("other")
    );

    let elsewhere = home.directory.path().join("elsewhere");
    fs::rename(&skill, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &skill).unwrap();
    assert_eq!(
        home.run(&argv).kind(),
        "conflict",
        "a link leads out of the directory"
    );

    let default = home.run(&["skill", "install"]);
    assert_eq!(default.json["changed"], true);
    assert!(
        home.directory
            .path()
            .join("home/.agents/skills/mediactl/SKILL.md")
            .exists()
    );
}

#[test]
fn a_document_is_text_in_a_pipe_unless_json_is_asked_for() {
    let mut home = Home::new();
    for output in ["auto", "json"] {
        home.set_env("MEDIACTL_OUTPUT", output);
        for shell in ["bash", "zsh", "fish"] {
            let script = home.run(&["completions", shell]).out;
            for word in ["discover", "secret", "completions"] {
                assert!(script.contains(word), "{shell}: {word}");
            }
            for flag in [&["--json"][..], &["-o", "json"]] {
                let argv = [&["completions", shell][..], flag].concat();
                let json = home.run(&argv).json;
                assert_eq!(json["shell"], shell);
                assert_eq!(
                    json["script"].as_str().unwrap().trim_end(),
                    script.trim_end()
                );
            }
        }
        assert!(
            home.run(&["skill", "show"])
                .out
                .starts_with("---\nname: mediactl\n")
        );
    }
    home.set_env("MEDIACTL_OUTPUT", "auto");
    assert_eq!(
        home.run(&["completions", "nope"]).kind(),
        "usage",
        "an error stays JSON"
    );
    let schema = home.run(&["schema"]).json;
    let documents: Vec<&Value> = schema["commands"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|command| command["piped_output"] == "text")
        .map(|command| &command["name"])
        .collect();
    assert_eq!(documents, ["skill show", "completions"]);
}
