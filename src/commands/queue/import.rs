//! `queue import`: imports a finished download that the app does not import by itself.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use super::super::meta::{CHANGED_IF_KNOWN, Field, PROBLEM, field};
use super::super::{OneService, any_changed, problem, problem_text};
use super::{APPS, wait};
use crate::adapters::arr::commands::CommandState;
use crate::adapters::arr::history::{Event, Title};
use crate::adapters::arr::manual_import::{ImportFile, Target};
use crate::adapters::arr::queue::Download;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, human_bytes, line};
use crate::core::runtime::Runtime;

pub const IMPORTED: &[Field] = &[
    field("service", "string", "The name in the config"),
    field("id", "integer", "The ID that was given"),
    field("title", "string|null", "The name of the release"),
    CHANGED_IF_KNOWN,
    field(
        "command_id",
        "integer|null",
        "The import in the app. null when it was not started",
    ),
    field(
        "files",
        "array",
        "Each file: id (for --file), name, size_bytes, media_id, media_title, season, episodes, quality, languages, rejections (why the app would not take it), replaces_file, selected, refusals (why mediactl does not import it), and imported: true only when the history of the app has it, null when that is not known",
    ),
    PROBLEM,
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// The ID of the item, from `queue`
    id: u32,
    /// Import only this file, by its ID in the preview. Repeat for more
    ///
    /// A file that you name is also imported when the app rejects it, or when it replaces a file.
    #[arg(long = "file", value_name = "ID")]
    files: Vec<u32>,
    /// Import. Without it this only shows what would happen
    #[arg(long)]
    yes: bool,
    /// Wait for the end of the import, at most 5 minutes
    #[arg(long)]
    wait: bool,
    #[command(flatten)]
    scope: OneService,
}

/// A file with what mediactl decided about it.
struct Planned {
    file: ImportFile,
    selected: bool,
    refusals: Vec<String>,
    imported: Option<bool>,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let (service, client) = super::super::connect_arr(APPS, &args.scope, runtime)?;
    let download = super::find(&client, args.id)?;
    let mut plan = plan(client.import_files(download_id(&download)?)?, &args.files)?;
    if plan.is_empty() {
        return Err(Error::new(
            ErrorKind::NotFound,
            format!("{} sees no file of this download", service.name),
        )
        .with_hint("Look at the path of the download and its rights in the app itself."));
    }
    let report = Report {
        service: &service.name,
        id: args.id,
        title: download.title.as_deref(),
    };
    if let Some(error) = refusal(&plan, args.yes) {
        return Ok(report.outcome(&plan, None, Err(error)));
    }

    let title = title(&plan);
    let before = if args.wait {
        client.newest_event(title)?
    } else {
        0
    };
    let selected: Vec<&ImportFile> = plan
        .iter()
        .filter(|file| file.selected)
        .map(|file| &file.file)
        .collect();
    // Only a file of usenet is not needed after the import.
    let may_move = download.protocol.as_deref() == Some("usenet");
    let command = client.start_import(&selected, may_move)?;
    let result = if args.wait {
        runtime.note("Waiting for the import, at most 5 minutes");
        let ended = wait::for_command(runtime, &client, command);
        see(&mut plan, &ended, client.history_of(title), before);
        verdict(&plan, &ended, &service.name)
    } else {
        Ok(())
    };
    Ok(report.outcome(&plan, Some(command), result))
}

/// Why nothing is sent. The user gets the preview with it.
fn refusal(plan: &[Planned], is_confirmed: bool) -> Option<Error> {
    let is_refused = plan.iter().any(|file| !file.refusals.is_empty());
    let (kind, message) = match (is_confirmed, is_refused) {
        (true, false) => return None,
        (true, true) => (
            ErrorKind::Conflict,
            "This import could be wrong or replace a file. Nothing was imported",
        ),
        (false, _) => (
            ErrorKind::InputRequired,
            "This is a preview: --yes is not there. Nothing was imported",
        ),
    };
    Some(Error::new(kind, message).with_hint(if is_refused {
        "Import only the right files: add --file <id> for each. A file without a target can only be imported in the app itself."
    } else {
        "Compare each file with its target, then add --yes"
    }))
}

/// Marks what the history of the app has. When it can't be read, nothing is known.
fn see(
    plan: &mut [Planned],
    ended: &Result<CommandState>,
    events: Result<Vec<Event>>,
    before: u32,
) {
    let Ok(events) = events else {
        return;
    };
    for file in plan.iter_mut().filter(|file| file.selected) {
        let is_seen = events.iter().any(|event| {
            event.id > before
                && event.kind == Some("imported")
                && event.source_path.as_deref() == Some(&file.file.path)
        });
        file.imported = match (ended, is_seen) {
            (_, true) => Some(true),
            (Ok(CommandState::Completed | CommandState::Failed(_)), false) => Some(false),
            _ => None,
        };
    }
}

struct Report<'a> {
    service: &'a str,
    id: u32,
    title: Option<&'a str>,
}

impl Report<'_> {
    fn outcome(&self, plan: &[Planned], command: Option<u32>, result: Result<()>) -> Outcome {
        let was_sent = command.is_some();
        let selected = plan.iter().filter(|file| file.selected);
        let changed =
            any_changed(selected.map(|file| if was_sent { file.imported } else { Some(false) }));
        let data = json!({
            "service": self.service,
            "id": self.id,
            "title": self.title,
            "changed": changed,
            "command_id": command,
            "files": plan.iter().map(item).collect::<Vec<Value>>(),
            "problem": problem(&result),
        });
        let mut text: Vec<String> = plan.iter().flat_map(file_lines).collect();
        text.push(match &result {
            Err(error) => problem_text(error),
            Ok(()) if changed == Some(true) => "imported".to_owned(),
            Ok(()) => format!(
                "The import was started. Whether it worked: {}",
                history_command(self.service)
            ),
        });
        let outcome = Outcome::new(data, text.join("\n"));
        match result {
            Err(error) => outcome.with_error(error),
            Ok(()) => outcome,
        }
    }
}

/// The app has the files only of a download that is finished and that it follows.
fn download_id(download: &Download) -> Result<&str> {
    let conflict = |message: &str| {
        Error::new(ErrorKind::Conflict, message).with_hint("See `activity` in: mediactl queue")
    };
    let has_all = download.size_bytes > Some(0) && download.left_bytes == Some(0);
    let is_finished = download.status.as_deref() == Some("completed") || has_all;
    if !is_finished {
        return Err(conflict("This download is not finished"));
    }
    if download.state.as_deref() == Some("importing") {
        return Err(conflict("The app imports this download now"));
    }
    download
        .download_id
        .as_deref()
        .ok_or_else(|| conflict("The app gives no ID for this download"))
}

/// Everything is selected when no file is named. Then nothing may be in doubt.
fn plan(files: Vec<ImportFile>, named: &[u32]) -> Result<Vec<Planned>> {
    if let Some(unknown) = named
        .iter()
        .find(|id| !files.iter().any(|file| file.id == **id))
    {
        let known: Vec<String> = files.iter().map(|file| file.id.to_string()).collect();
        return Err(
            Error::new(ErrorKind::NotFound, format!("There is no file {unknown}"))
                .with_hint(format!("The files: {}", known.join(", "))),
        );
    }
    let is_selected = |file: &ImportFile| named.is_empty() || named.contains(&file.id);
    let refusals: Vec<Vec<String>> = files
        .iter()
        .map(|file| {
            if !is_selected(file) {
                return Vec::new();
            }
            let Some(target) = &file.target else {
                return vec!["the app does not know what it is".to_owned()];
            };
            let mut refusals = Vec::new();
            let others = files.iter().filter(|other| {
                other.id != file.id
                    && is_selected(other)
                    && other.target.as_ref().is_some_and(|it| it.is_same(target))
            });
            let others: Vec<String> = others.map(|other| other.id.to_string()).collect();
            if !others.is_empty() {
                refusals.push(format!("file {} has the same target", others.join(", ")));
            }
            if named.is_empty() {
                match target.has_file {
                    Some(false) => {}
                    Some(true) => refusals.push("it would replace a file".to_owned()),
                    None => refusals.push("it is not known whether it replaces a file".to_owned()),
                }
                if !file.rejections.is_empty() {
                    refusals.push("the app rejects it".to_owned());
                }
            }
            refusals
        })
        .collect();
    Ok(files
        .into_iter()
        .zip(refusals)
        .map(|(file, refusals)| Planned {
            selected: named.is_empty() || named.contains(&file.id),
            file,
            refusals,
            imported: None,
        })
        .collect())
}

/// All selected files belong to one title when nothing was refused, except for a pack of movies. Then all of history is
/// read.
fn title(plan: &[Planned]) -> Title {
    let targets = || {
        let selected = plan.iter().filter(|file| file.selected);
        selected.filter_map(|file| file.file.target.as_ref())
    };
    let ids: BTreeSet<u32> = targets().map(|target| target.media_id).collect();
    match (ids.first(), ids.len(), targets().next()) {
        (Some(id), 1, Some(Target { season: None, .. })) => Title::Movie(*id),
        (Some(id), 1, Some(_)) => Title::Show(*id),
        _ => Title::Newest,
    }
}

fn verdict(plan: &[Planned], ended: &Result<CommandState>, service: &str) -> Result<()> {
    let selected: Vec<&Planned> = plan.iter().filter(|file| file.selected).collect();
    let seen = selected
        .iter()
        .filter(|file| file.imported == Some(true))
        .count();
    if seen == selected.len() {
        return Ok(());
    }
    let is_open = selected.iter().any(|file| file.imported.is_none());
    let words = match ended {
        Ok(CommandState::Open) => "the import did not end in 5 minutes".to_owned(),
        Ok(CommandState::Completed) if is_open => "the history can't be read".to_owned(),
        Ok(CommandState::Completed) => "the app ended the import".to_owned(),
        Ok(CommandState::Failed(words)) => format!("the import failed: {words}"),
        Err(error) => format!("the import can't be followed: {}", error.message),
    };
    let (kind, hint) = if is_open {
        (ErrorKind::UnknownOutcome, history_command(service))
    } else {
        (
            ErrorKind::BadResponse,
            format!("mediactl logs {service} --errors --since 1h"),
        )
    };
    let kind = if seen > 0 { ErrorKind::Partial } else { kind };
    Err(Error::new(
        kind,
        format!(
            "{seen} of {} files are in the history of the app as imported: {words}",
            selected.len()
        ),
    )
    .with_hint(format!("Look before you try again: {hint}")))
}

fn history_command(service: &str) -> String {
    format!("mediactl history --service {service} --type imported --since 1h")
}

fn item(planned: &Planned) -> Value {
    let file = &planned.file;
    let target = file.target.as_ref();
    json!({
        "id": file.id,
        "name": file.name,
        "size_bytes": file.size_bytes,
        "media_id": target.map(|target| target.media_id),
        "media_title": target.map(|target| &target.title),
        "season": target.and_then(|target| target.season),
        "episodes": target.map_or(&[][..], |target| &target.episodes),
        "quality": file.quality,
        "languages": file.languages,
        "rejections": file.rejections,
        "replaces_file": target.and_then(|target| target.has_file),
        "selected": planned.selected,
        "refusals": planned.refusals,
        "imported": planned.imported,
    })
}

fn file_lines(planned: &Planned) -> Vec<String> {
    let file = &planned.file;
    let target = file.target.as_ref().map_or("?".to_owned(), |target| {
        let season = target.season.map(|season| format!(" S{season:02}"));
        let episodes = target.episodes.iter().map(|number| format!("E{number:02}"));
        format!(
            "{} (id={}){}{}",
            target.title,
            target.media_id,
            season.unwrap_or_default(),
            episodes.collect::<String>()
        )
    });
    let mut facts = vec![
        format!("quality={}", file.quality.as_deref().unwrap_or("-")),
        format!("languages={}", file.languages.join(",")),
        format!(
            "size={}",
            file.size_bytes.map_or("-".to_owned(), human_bytes)
        ),
        format!("selected={}", planned.selected),
    ];
    facts.extend(
        planned
            .imported
            .map(|imported| format!("imported={imported}")),
    );
    let mut lines = vec![
        format!("file={}  {}", file.id, file.name),
        format!("  -> {target}"),
        format!("  {}", facts.join("  ")),
    ];
    let rejections = file.rejections.iter();
    lines.extend(rejections.map(|words| format!("  the app says: {words}")));
    lines.extend(planned.refusals.iter().map(|words| format!("  ! {words}")));
    lines.iter().map(|text| line(text)).collect()
}
