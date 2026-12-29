//! `errors`: what went wrong, from every place that knows. Each section stands alone, so one that can't be read never
//! hides another one and is never silence.

mod sections;

use std::cmp::Reverse;

use jiff::Timestamp;
use serde_json::{Map, Value, json};

use super::meta::{CommandMeta, Field, Output, Scope, field};
use super::{Limit, ManyServices, SINCE, problem, problem_text};
use crate::core::app::App;
use crate::core::error::{EXIT_PROBLEMS_FOUND, Error, Result};
use crate::core::output::{Outcome, line, list};
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::time::parse_since;
use crate::logs::{Coverage, Level};
use sections::Section;

/// What is wrong now comes first, and then the most frequent lines of the logs. The rest is mostly noise.
const DEFAULT_LIMIT: usize = 20;

/// The sections, in the order of the result: first what is wrong now, last the log, which can have many entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Health,
    Queue,
    Torrent,
    Check,
    Download,
    Encode,
    Guard,
    Log,
}

impl Kind {
    const NAMES: &[&str] = &[
        "health", "queue", "torrent", "check", "download", "encode", "guard", "log",
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Health => "health",
            Self::Queue => "queue",
            Self::Torrent => "torrent",
            Self::Check => "check",
            Self::Download => "download",
            Self::Encode => "encode",
            Self::Guard => "guard",
            Self::Log => "log",
        }
    }
}

pub const METADATA: &[CommandMeta] = &[CommandMeta {
    name: "errors",
    description: "Show everything that went wrong, grouped and counted, first what is wrong now and last the most frequent lines of the logs: warnings of the apps, stuck and failed downloads, torrent errors, failed encodes, warnings of the guard, errors in the logs, and failed checks. It runs the commands in [checks]. Exits 20 when it finds something, or can't read a part",
    mutating: false,
    scope: Scope::Many(&App::ALL),
    output: Output::List {
        item: ITEM,
        also: &[
            field(
                "ok",
                "boolean",
                "Whether nothing went wrong and every section could be read",
            ),
            field(
                "kinds",
                "object",
                "How many items there are of each kind that was found, also of those that --limit leaves out",
            ),
            field(
                "sections",
                "array",
                "Everything that was read: section (a kind of item), service, problem when it could not be read, and for a log time_zone_source, since_applied, reaches_since and oldest_at",
            ),
        ],
    },
    example: &["--since", "24h"],
}];

const ITEM: &[Field] = &[
    field(
        "service",
        "string",
        "The service, the log source or the check. When several services are joined, the one that wrote the message",
    ),
    field(
        "kind",
        "string",
        "Where it was found. health, queue and torrent are wrong now, whatever --since is",
    )
    .one_of(Kind::NAMES),
    field(
        "message",
        "string",
        "The newest one, when several belong together. Mostly the words of an app or of strangers",
    ),
    field(
        "count",
        "integer",
        "How often. For a log the number of lines, and one failure can write several",
    ),
    field(
        "last_at",
        "string|null",
        "The last time. null for something that is wrong now, or when it is not known",
    ),
    field(
        "indexer",
        "string|null",
        "For lines of logs: the ID in Jackett of the indexer that they are about. All lines about one indexer are one item",
    ),
    field(
        "services",
        "array",
        "Every service that has it. More than one only for an indexer",
    ),
    field(
        "messages",
        "integer",
        "How many different messages are joined in it, counted for each service. Above 1 only for an indexer. mediactl logs SERVICE --errors --grep INDEXER shows them",
    ),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long, value_name = "TIME", help = SINCE, default_value = "24h")]
    since: String,
    #[command(flatten)]
    limit: Limit<DEFAULT_LIMIT>,
    #[command(flatten)]
    scope: ManyServices,
}

/// One thing that went wrong.
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    service: String,
    kind: Kind,
    /// Entries of one service and kind with the same group are one item.
    group: String,
    message: String,
    count: u64,
    last_at: Option<Timestamp>,
    /// The info hash of the torrent, in lower case.
    torrent: Option<String>,
    /// What these lines of a log are about, when that is certain.
    indexer: Option<Indexer>,
}

/// One indexer that fails writes several lines to the log of Jackett and to those of Radarr and Sonarr.
#[derive(Debug, Clone, PartialEq)]
struct Indexer {
    /// The one that Jackett gives it.
    id: String,
    /// How much the message says about the reason. Jackett asks the tracker itself, the others know only its answer.
    worth: (bool, Level),
    services: Vec<String>,
    messages: usize,
}

impl Entry {
    /// Every service that has it.
    fn services(&self) -> &[String] {
        self.indexer
            .as_ref()
            .map_or(std::slice::from_ref(&self.service), |indexer| {
                &indexer.services
            })
    }
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let since = parse_since(&args.since, runtime.now(), &runtime.time_zone)?;
    let sections = sections::all(runtime.config()?, &args.scope.services)?;
    // Before anything is read, because each of these texts can hold the secret of another service.
    runtime.hide_all_secrets()?;
    let results = in_parallel(&sections, |section| section.read(runtime, since));

    let mut entries = Vec::new();
    let mut read = Vec::new();
    for (section, result) in sections.iter().zip(results) {
        let (found, coverage) = result.map_or_else(
            |error| (Err(error), None),
            |found| (Ok(found.entries), found.coverage),
        );
        read.push(ReadSection {
            section,
            coverage,
            problem: found.as_ref().err().cloned(),
        });
        entries.extend(found.unwrap_or_default());
    }
    let items = group(join_indexers(join_same_causes(entries)));
    let is_complete = read.iter().all(|section| section.problem.is_none());
    let ok = items.is_empty() && is_complete;
    let kinds = count_kinds(&items);
    let (items, total) = args.limit.cut(items);

    let mut data = list(items.iter().map(item).collect(), total);
    data["ok"] = ok.into();
    data["kinds"] = kinds
        .iter()
        .map(|(kind, count)| ((*kind).to_owned(), json!(count)))
        .collect::<Map<_, _>>()
        .into();
    data["sections"] = read.iter().map(ReadSection::to_value).collect();
    let text = [text(&items, total, &kinds, is_complete), notes(&read)].concat();
    Ok(Outcome::new(data, text).with_exit(if ok { 0 } else { EXIT_PROBLEMS_FOUND }))
}

struct ReadSection<'s, 'c> {
    section: &'s Section<'c>,
    coverage: Option<Coverage>,
    problem: Option<Error>,
}

impl ReadSection<'_, '_> {
    fn to_value(&self) -> Value {
        let mut data = json!({
            "section": self.section.kind().as_str(),
            "service": self.section.service(),
            "problem": problem(&self.problem.clone().map_or(Ok(()), Err)),
        });
        for (name, value) in Coverage::fields_of(self.coverage.as_ref()) {
            data[name] = value;
        }
        data
    }
}

/// Two sections can know the same thing. They are one entry only when that is certain.
fn join_same_causes(mut entries: Vec<Entry>) -> Vec<Entry> {
    // The torrent that the queue shows, with the same words. The one of the queue says what to do: `queue retry`.
    let queued: Vec<(String, String)> = entries
        .iter()
        .filter(|entry| entry.kind == Kind::Queue)
        .filter_map(|entry| Some((entry.torrent.clone()?, entry.message.clone())))
        .collect();
    entries.retain(|entry| {
        entry.kind != Kind::Torrent
            || !queued.iter().any(|(hash, message)| {
                Some(hash) == entry.torrent.as_ref() && message.contains(&entry.group)
            })
    });
    // A warning of the app that it also wrote to its log. The log knows when, and how often.
    let (logged, mut others): (Vec<Entry>, Vec<Entry>) = entries
        .into_iter()
        .partition(|entry| entry.kind == Kind::Log);
    for line in logged {
        // `HealthCheckService: No indexers`
        let words = line.message.split_once(": ").map(|(_, words)| words);
        let same = others.iter_mut().find(|entry| {
            entry.kind == Kind::Health
                && entry.service == line.service
                && (entry.message == line.message || Some(entry.message.as_str()) == words)
        });
        match same {
            Some(entry) => {
                entry.count = entry.count.max(line.count);
                entry.last_at = entry.last_at.max(line.last_at);
            }
            None => others.push(line),
        }
    }
    others
}

/// Lines with the ID of the same indexer are one entry, whatever they say and whoever wrote them.
fn join_indexers(entries: Vec<Entry>) -> Vec<Entry> {
    let mut joined: Vec<Entry> = Vec::new();
    for mut entry in entries {
        let same = joined.iter_mut().find_map(|known| {
            let is_same = known.indexer.as_ref()?.id == entry.indexer.as_ref()?.id;
            is_same.then_some(known)
        });
        let Some(known) = same else {
            joined.push(entry);
            continue;
        };
        let worth = |entry: &Entry| Some((entry.indexer.as_ref()?.worth, entry.last_at));
        if worth(&entry) > worth(known) {
            std::mem::swap(known, &mut entry);
        }
        known.count += entry.count;
        known.last_at = known.last_at.max(entry.last_at);
        if let (Some(all), Some(more)) = (&mut known.indexer, entry.indexer) {
            all.messages += more.messages;
            all.services.extend(more.services);
            all.services.sort_unstable();
            all.services.dedup();
        }
    }
    joined
}

/// The kinds that were found, in the order of the items.
fn count_kinds(items: &[Entry]) -> Vec<(&'static str, usize)> {
    items
        .chunk_by(|one, next| one.kind == next.kind)
        .map(|same| (same[0].kind.as_str(), same.len()))
        .collect()
}

fn group(entries: Vec<Entry>) -> Vec<Entry> {
    let mut groups: Vec<Entry> = Vec::new();
    for entry in entries {
        let same = groups.iter_mut().find(|known| {
            (known.kind, &known.service, &known.group) == (entry.kind, &entry.service, &entry.group)
        });
        match same {
            Some(known) => {
                known.count += entry.count;
                if entry.last_at > known.last_at {
                    known.last_at = entry.last_at;
                    known.message = entry.message;
                }
            }
            None => groups.push(entry),
        }
    }
    // The sort is stable, so the others keep the order in which they were read.
    groups.sort_by_key(|entry| {
        let frequency = (entry.kind == Kind::Log).then_some(Reverse((entry.count, entry.last_at)));
        (entry.kind, frequency)
    });
    groups
}

fn item(entry: &Entry) -> Value {
    json!({
        "service": entry.service,
        "kind": entry.kind.as_str(),
        "message": entry.message,
        "count": entry.count,
        "last_at": entry.last_at.map(|time| time.to_string()),
        "indexer": entry.indexer.as_ref().map(|indexer| &indexer.id),
        "services": entry.services(),
        "messages": entry.indexer.as_ref().map_or(1, |indexer| indexer.messages),
    })
}

fn text(items: &[Entry], total: usize, kinds: &[(&str, usize)], is_complete: bool) -> String {
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|entry| {
            vec![
                entry.kind.as_str().to_owned(),
                entry.services().join(","),
                format!("{}x", entry.count),
                entry
                    .last_at
                    .map_or_else(|| "-".to_owned(), |time| time.to_string()),
                line(&entry.message),
            ]
        })
        .collect();
    let nothing = if is_complete {
        "Nothing went wrong"
    } else {
        "Nothing went wrong in what could be read"
    };
    let text = super::rows_text(&rows, total, nothing);
    if items.len() < total {
        let kinds: Vec<String> = kinds
            .iter()
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect();
        return format!("{text}\nIn all: {}", kinds.join(", "));
    }
    text
}

/// What could not be read, and logs that do not say all. Each line starts with a line end.
fn notes(read: &[ReadSection<'_, '_>]) -> String {
    // A service that is down has the same problem in each of its sections.
    let mut unread: Vec<(&str, &Error, Vec<&str>)> = Vec::new();
    for section in read {
        let Some(error) = &section.problem else {
            continue;
        };
        let (name, kind) = (
            section.section.service().unwrap_or("-"),
            section.section.kind().as_str(),
        );
        match unread
            .iter_mut()
            .find(|(known, problem, _)| (*known, *problem) == (name, error))
        {
            Some((_, _, kinds)) => kinds.push(kind),
            None => unread.push((name, error, vec![kind])),
        }
    }
    let unread = unread.iter().map(|(name, error, kinds)| {
        format!(
            "\n{name}  NOT READ: {}\n{}",
            kinds.join(", "),
            problem_text(error)
        )
    });
    let gaps = read.iter().filter_map(|section| {
        let notes = section.coverage?.notes();
        let name = section.section.service().unwrap_or("-");
        (!notes.is_empty()).then(|| format!("\n{name}  log\n  {}", notes.join("\n  ")))
    });
    unread.chain(gaps).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(kind: Kind, service: &str, message: &str) -> Entry {
        Entry {
            service: service.into(),
            kind,
            group: message.into(),
            message: message.into(),
            count: 1,
            last_at: None,
            torrent: None,
            indexer: None,
        }
    }

    fn logged(service: &str, message: &str) -> Entry {
        Entry {
            count: 7,
            last_at: Some("2026-06-15T10:00:00Z".parse().unwrap()),
            ..entry(Kind::Log, service, message)
        }
    }

    #[test]
    fn a_warning_that_is_also_in_the_log_is_one_entry_only_when_it_is_the_same() {
        let health = entry(Kind::Health, "radarr", "No indexers: a and b");
        let joined = join_same_causes(vec![
            logged("radarr", "HealthCheck: No indexers: a and b"),
            health.clone(),
        ]);
        assert_eq!(joined.len(), 1);
        assert_eq!((joined[0].kind, joined[0].count), (Kind::Health, 7));
        assert!(joined[0].last_at.is_some());
        for other in [
            logged("sonarr", "HealthCheck: No indexers: a and b"),
            logged("radarr", "HealthCheck: No indexers: a"),
            logged("radarr", "HealthCheck: No indexers: a and b and c"),
        ] {
            assert_eq!(join_same_causes(vec![health.clone(), other]).len(), 2);
        }
    }

    #[test]
    fn a_torrent_that_the_queue_shows_with_the_same_words_is_one_entry() {
        let of = |entry: Entry, hash: &str| Entry {
            torrent: Some(hash.into()),
            ..entry
        };
        let queue = of(
            entry(Kind::Queue, "radarr", "Film: Transmission says: not found"),
            "aa",
        );
        let same = of(entry(Kind::Torrent, "transmission", "not found"), "aa");
        let joined = join_same_causes(vec![same, queue.clone()]);
        assert_eq!(joined, std::slice::from_ref(&queue));
        for other in [
            of(entry(Kind::Torrent, "transmission", "not found"), "bb"),
            of(entry(Kind::Torrent, "transmission", "disk full"), "aa"),
            entry(Kind::Torrent, "transmission", "not found"),
        ] {
            assert_eq!(join_same_causes(vec![queue.clone(), other]).len(), 2);
        }
        // Without a hash on either side nothing says that they are the same.
        let without = entry(Kind::Queue, "radarr", "Film: not found");
        let torrent = entry(Kind::Torrent, "transmission", "not found");
        assert_eq!(join_same_causes(vec![without, torrent]).len(), 2);
    }

    #[test]
    fn lines_about_one_indexer_are_one_entry_with_every_count_and_service() {
        let about = |service: &str, id: &str, message: &str, level, count, last_at: &str| Entry {
            count,
            last_at: Some(last_at.parse().unwrap()),
            indexer: Some(Indexer {
                id: id.into(),
                worth: (service == "jackett", level),
                services: vec![service.into()],
                messages: 1,
            }),
            ..entry(Kind::Log, service, message)
        };
        let reason = about(
            "jackett",
            "one",
            "down",
            Level::Error,
            2,
            "2026-06-15T10:00:00Z",
        );
        let entries = vec![
            about(
                "sonarr",
                "one",
                "400",
                Level::Error,
                3,
                "2026-06-15T13:00:00Z",
            ),
            reason.clone(),
            about(
                "jackett",
                "one",
                "no size",
                Level::Warning,
                1,
                "2026-06-15T11:00:00Z",
            ),
            about(
                "jackett",
                "two",
                "down",
                Level::Error,
                1,
                "2026-06-15T10:00:00Z",
            ),
            about(
                "radarr",
                "one",
                "400",
                Level::Fatal,
                4,
                "2026-06-15T09:00:00Z",
            ),
            about(
                "radarr",
                "one",
                "failed",
                Level::Error,
                4,
                "2026-06-15T09:00:00Z",
            ),
            entry(Kind::Log, "radarr", "down"),
        ];
        let mut backwards = entries.clone();
        backwards.reverse();
        for entries in [entries, backwards] {
            let joined = join_indexers(entries);
            assert_eq!(joined.len(), 3, "two indexers and a line about none");
            let is_one = |entry: &&Entry| entry.indexer.as_ref().is_some_and(|it| it.id == "one");
            let one = joined.iter().find(is_one).unwrap();
            assert_eq!(
                (one.service.as_str(), one.message.as_str()),
                ("jackett", "down")
            );
            assert_eq!(one.count, 14);
            assert_eq!(one.last_at.unwrap().to_string(), "2026-06-15T13:00:00Z");
            assert_eq!(one.services(), ["jackett", "radarr", "sonarr"]);
            assert_eq!(one.indexer.as_ref().unwrap().messages, 5);
        }
    }

    #[test]
    fn a_group_has_the_newest_message_and_all_counts() {
        let at = |time: &str, message: &str| Entry {
            group: "permission denied".into(),
            message: message.into(),
            last_at: Some(time.parse().unwrap()),
            ..entry(Kind::Encode, "tdarr", "")
        };
        let groups = group(vec![
            logged("tdarr", "x"),
            at("2026-06-15T10:00:00Z", "new"),
            at("2026-06-15T09:00:00Z", "old"),
            entry(Kind::Health, "plex", "y"),
        ]);
        let kinds: Vec<Kind> = groups.iter().map(|entry| entry.kind).collect();
        assert_eq!(kinds, [Kind::Health, Kind::Encode, Kind::Log]);
        assert_eq!((groups[1].count, groups[1].message.as_str()), (2, "new"));
    }

    #[test]
    fn each_kind_has_a_declared_name() {
        let all = [
            Kind::Health,
            Kind::Queue,
            Kind::Torrent,
            Kind::Check,
            Kind::Download,
            Kind::Encode,
            Kind::Guard,
            Kind::Log,
        ];
        assert_eq!(all.map(Kind::as_str), *Kind::NAMES);
    }
}
