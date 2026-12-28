//! The command line: global options, the command groups, and usage errors.

use std::ffi::OsString;

use clap::error::{ContextKind, ContextValue, ErrorKind as ClapKind};
use clap::{
    ArgMatches, Args, CommandFactory as _, FromArgMatches as _, Parser, Subcommand, ValueEnum,
};

use crate::commands::meta::{CommandMeta, Output as CommandOutput};
use crate::commands::{
    api, check, completions, config, discover, doctor, encode, errors, history, indexers, init,
    logs, movie, plex, queue, schema, secret, show, skill, status, torrents,
};
use crate::core::error::{Error, Result};
use crate::core::files::Env;
use crate::core::output::{Format, Outcome};
use crate::core::runtime::Runtime;

const ABOUT: &str = "One CLI for a self-hosted media stack: Radarr, Sonarr, Transmission, Jackett, FlareSolverr, Plex and Tdarr";
const AFTER_HELP: &str = "Start with: mediactl init (people) or mediactl discover (agents).
Agents: `mediactl skill show` explains how to use this tool, `mediactl schema` describes every command as JSON.";
const OUTPUT_HELP: &str =
    "auto is text in a terminal and JSON in a pipe. Default: $MEDIACTL_OUTPUT, else auto";
const USAGE_HINT: &str = "See: mediactl --help, or mediactl schema";

/// One line for each group: the variant, and the module in `src/commands/`. The module has `Args`, `METADATA` and `run`.
macro_rules! command_groups {
    ($($variant:ident => $module:ident,)*) => {
        #[derive(Debug, Subcommand)]
        enum Group {
            $($variant($module::Args),)*
        }

        fn run_group(group: &Group, runtime: &Runtime) -> Result<Outcome> {
            match group {
                $(Group::$variant(args) => $module::run(args, runtime),)*
            }
        }

        /// The metadata of every command, in the order of the help.
        pub fn metadata() -> impl Iterator<Item = &'static CommandMeta> {
            [$($module::METADATA),*].into_iter().flatten()
        }
    };
}

command_groups! {
    // Setup
    Discover => discover,
    Init => init,
    Doctor => doctor,
    Secret => secret,

    // Look
    Status => status,
    Errors => errors,
    Queue => queue,
    History => history,
    Indexers => indexers,
    Torrents => torrents,
    Logs => logs,
    Check => check,

    // Download
    Movie => movie,
    Show => show,

    // Plex
    Plex => plex,

    // Encode
    Encode => encode,

    // Settings as code
    Config => config,

    // Tool
    Api => api,
    Schema => schema,
    Skill => skill,
    Completions => completions,
}

#[derive(Debug, Parser)]
#[command(name = "mediactl", version, about = ABOUT, after_help = AFTER_HELP)]
struct Cli {
    #[command(flatten)]
    global: GlobalArgs,
    #[command(subcommand)]
    group: Group,
}

#[derive(Debug, Args)]
#[command(next_help_heading = "Global options")]
struct GlobalArgs {
    #[arg(short, long, global = true, value_enum, value_name = "FORMAT", help = OUTPUT_HELP)]
    output: Option<OutputChoice>,
    /// The same as --output json
    #[arg(long, global = true, conflicts_with = "output")]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputChoice {
    Auto,
    Text,
    Json,
}

impl OutputChoice {
    fn format(self) -> Option<Format> {
        match self {
            Self::Auto => None,
            Self::Text => Some(Format::Text),
            Self::Json => Some(Format::Json),
        }
    }
}

/// The wanted format, as it is known before clap runs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RequestedFormat {
    /// `None` is `auto`.
    pub format: Option<Format>,
    /// It comes from the command line, not from the environment.
    pub is_flag: bool,
    pub error: Option<Error>,
}

impl RequestedFormat {
    pub fn is_json_flag(&self) -> bool {
        self.is_flag && self.format == Some(Format::Json)
    }
}

/// Finds the wanted format without clap, so that a usage error has it too.
///
/// A wrong value on the command line is `auto` here. Clap reports it later.
pub fn requested_format(argv: &[OsString], env: &Env) -> RequestedFormat {
    let choice = |text: &str| OutputChoice::from_str(text, false).ok();
    let words: Vec<&str> = argv
        .iter()
        .map(|word| word.to_str().unwrap_or_default())
        .take_while(|word| *word != "--")
        .collect();
    let mut wanted = None;
    for (index, word) in words.iter().enumerate() {
        let value = match *word {
            "--json" => Some("json"),
            "-o" | "--output" => words.get(index + 1).copied(),
            _ => word.strip_prefix("--output=").or_else(|| {
                let short = word.strip_prefix("-o")?;
                Some(short.strip_prefix('=').unwrap_or(short))
            }),
        };
        if let Some(found) = value {
            wanted = Some(choice(found).unwrap_or(OutputChoice::Auto));
        }
    }
    if let Some(choice) = wanted {
        return RequestedFormat {
            format: choice.format(),
            is_flag: true,
            error: None,
        };
    }
    let from_env = env.get("MEDIACTL_OUTPUT").map(choice);
    RequestedFormat {
        format: from_env.flatten().and_then(OutputChoice::format),
        is_flag: false,
        error: (from_env == Some(None))
            .then(|| Error::usage("MEDIACTL_OUTPUT must be auto, text or json")),
    }
}

/// The clap definition, with the description and the example of each command from its metadata.
pub fn command() -> clap::Command {
    let mut root = Cli::command();
    for meta in metadata() {
        let example = format!(
            "Example:\n  mediactl {} {}",
            meta.name,
            shell_words(meta.example)
        );
        let example = example.trim_end().to_owned();
        let words: Vec<&str> = meta.name.split(' ').collect();
        root = decorate(root, &words, &|command| {
            command.about(meta.description).after_help(example.clone())
        });
    }
    root
}

/// Changes the subcommand at `path`. A path that does not exist is left alone; a test compares both sides.
fn decorate(
    command: clap::Command,
    path: &[&str],
    change: &dyn Fn(clap::Command) -> clap::Command,
) -> clap::Command {
    match path.split_first() {
        None => change(command),
        Some((first, rest)) if command.find_subcommand(first).is_some() => {
            command.mut_subcommand(first, |child| decorate(child, rest, change))
        }
        Some(_) => command,
    }
}

/// Quotes what a shell would change, such as `?` in zsh.
pub fn shell_words(words: &[&str]) -> String {
    let plain =
        |character: char| character.is_ascii_alphanumeric() || "_./:=@-".contains(character);
    let quoted: Vec<String> = words
        .iter()
        .map(|word| {
            if !word.is_empty() && word.chars().all(plain) {
                (*word).to_owned()
            } else {
                format!("'{}'", word.replace('\'', r"'\''"))
            }
        })
        .collect();
    quoted.join(" ")
}

pub enum Parsed {
    Command(Box<ParsedCommand>),
    /// The help or the version.
    Text(String),
}

pub struct ParsedCommand {
    group: Group,
    /// The full path, for example `secret set`.
    name: String,
}

impl ParsedCommand {
    pub fn run(&self, runtime: &Runtime) -> Result<Outcome> {
        run_group(&self.group, runtime)
    }

    /// Whether the metadata says that the result is a text for another program.
    pub fn gives_document(&self) -> bool {
        metadata()
            .find(|meta| meta.name == self.name)
            .is_some_and(|meta| matches!(meta.output, CommandOutput::Document(_)))
    }
}

fn name_of(matches: &ArgMatches) -> String {
    let mut words = Vec::new();
    let mut current = matches;
    while let Some((word, below)) = current.subcommand() {
        words.push(word);
        current = below;
    }
    words.join(" ")
}

/// Reads the arguments after the program name.
pub fn parse(argv: &[OsString]) -> Result<Parsed> {
    if argv.is_empty() {
        return Ok(Parsed::Text(command().render_help().to_string()));
    }
    let program = OsString::from("mediactl");
    let parsed = command()
        .try_get_matches_from(std::iter::once(&program).chain(argv))
        .and_then(|matches| Ok((Cli::from_arg_matches(&matches)?, name_of(&matches))));
    match parsed {
        Ok((cli, name)) => Ok(Parsed::Command(Box::new(ParsedCommand {
            group: cli.group,
            name,
        }))),
        Err(error)
            if matches!(
                error.kind(),
                ClapKind::DisplayHelp | ClapKind::DisplayVersion
            ) =>
        {
            Ok(Parsed::Text(error.render().to_string()))
        }
        Err(error) => Err(usage_error(&error)),
    }
}

/// Never repeats a value that the user typed. Somebody may have typed a secret.
fn usage_error(error: &clap::Error) -> Error {
    let context = |kind| match error.get(kind) {
        Some(ContextValue::String(text)) => Some(text.clone()),
        Some(ContextValue::Strings(texts)) => Some(texts.join(", ")),
        _ => None,
    };
    let argument = context(ContextKind::InvalidArg);
    let message = match error.kind() {
        ClapKind::UnknownArgument => match argument.as_deref().and_then(flag_name) {
            Some(flag) => format!("There is no option {flag} here"),
            None => "There is an argument too many".to_owned(),
        },
        ClapKind::InvalidSubcommand => match context(ContextKind::SuggestedSubcommand) {
            Some(suggestion) => format!("Unknown command. Did you mean {suggestion}?"),
            None => "Unknown command".to_owned(),
        },
        ClapKind::MissingSubcommand | ClapKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "This command needs one of its subcommands".to_owned()
        }
        ClapKind::MissingRequiredArgument => {
            format!("An argument is missing: {}", argument.unwrap_or_default())
        }
        ClapKind::ArgumentConflict => format!(
            "{} and {} can't be used together",
            argument.unwrap_or_default(),
            context(ContextKind::PriorArg).unwrap_or_default()
        ),
        ClapKind::InvalidValue => {
            let argument = argument.unwrap_or_default();
            match context(ContextKind::ValidValue) {
                Some(values) if !values.is_empty() => {
                    format!("{argument} must be one of: {values}")
                }
                _ => format!("{argument} needs a value"),
            }
        }
        ClapKind::ValueValidation => {
            let reason = std::error::Error::source(error).map(ToString::to_string);
            format!(
                "{}: {}",
                argument.unwrap_or_default(),
                reason.unwrap_or_else(|| "the value is not valid".to_owned())
            )
        }
        _ => "The arguments are not valid".to_owned(),
    };
    Error::usage(message).with_hint(USAGE_HINT)
}

/// `--api-key=hunter2` is `--api-key`. Text that is not an option is `None`.
fn flag_name(argument: &str) -> Option<&str> {
    let name = argument.split('=').next()?;
    let letters = name
        .strip_prefix("--")
        .or_else(|| name.strip_prefix('-').filter(|short| short.len() == 1))?;
    let is_flag = letters
        .bytes()
        .all(|byte| byte.is_ascii_lowercase() || byte == b'-');
    (is_flag && !letters.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format_of(argv: &[&str], env: &[(&str, &str)]) -> (Option<Format>, bool) {
        let argv: Vec<OsString> = argv.iter().map(OsString::from).collect();
        let requested = requested_format(&argv, &env.iter().copied().collect());
        (requested.format, requested.error.is_some())
    }

    #[test]
    fn the_format_is_known_before_clap_runs() {
        for argv in [
            &["status", "--json"][..],
            &["--output=json", "status"],
            &["nope", "-o", "json"],
            &["-ojson"],
            &["-o=json"],
            &["-o", "text", "-o", "json"],
        ] {
            assert_eq!(
                format_of(argv, &[]),
                (Some(Format::Json), false),
                "{argv:?}"
            );
        }
        assert_eq!(format_of(&["-o", "xml"], &[]), (None, false));
        assert_eq!(format_of(&["x", "--", "--json"], &[]), (None, false));
        let env = [("MEDIACTL_OUTPUT", "json")];
        assert_eq!(format_of(&[], &env), (Some(Format::Json), false));
        assert_eq!(
            format_of(&["-o", "text"], &env),
            (Some(Format::Text), false)
        );
        assert_eq!(format_of(&["-o", "auto"], &env), (None, false));
        assert_eq!(format_of(&[], &[("MEDIACTL_OUTPUT", "xml")]), (None, true));
    }

    #[test]
    fn an_unknown_argument_is_named_only_when_it_is_an_option() {
        assert_eq!(flag_name("--api-key=hunter2"), Some("--api-key"));
        assert_eq!(flag_name("-p"), Some("-p"));
        for value in ["hunter2", "-hunter", "--Hunter2", "--"] {
            assert_eq!(flag_name(value), None);
        }
    }

    #[test]
    fn examples_survive_a_shell() {
        assert_eq!(shell_words(&["radarr", "movie?a=1"]), "radarr 'movie?a=1'");
        assert_eq!(shell_words(&["it's", ""]), r"'it'\''s' ''");
    }

    #[test]
    fn clap_finds_no_mistake_in_the_definition() {
        command().debug_assert();
    }
}
