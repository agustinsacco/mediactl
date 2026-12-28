//! `errors`: what went wrong, from every place that knows. Each section stands alone, so one that can't be read never
//! hides another one and is never silence.

mod sections;

use jiff::Timestamp;
use serde_json::{Value, json};

use super::meta::{CommandMeta, Field, Output, Scope, field};
use super::{Limit, ManyServices, problem, problem_text};
use crate::core::app::App;
use crate::core::error::{EXIT_PROBLEMS_FOUND, Error, Result};
use crate::core::output::{Outcome, line, list};
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::time::parse_since;
use crate::logs::Coverage;
use sections::Section;

const DEFAULT_LIMIT: usize = 100;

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
    description: "Show everything that went wrong, grouped and counted: warnings of the apps, stuck and failed downloads, torrent errors, failed encodes, warnings of the guard, errors in the logs, and failed checks. It runs the commands in [checks]. Exits 20 when it finds something, or can't read a part",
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
        "The service, the log source or the check",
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
    field("count", "integer", "How often"),
    field(
        "last_at",
        "string|null",
        "The last time. null for something that is wrong now, or when it is not known",
    ),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    /// How far back: 30m, 24h, 7d, 2026-01-31, or 2026-01-31T18:00:00Z
    #[arg(long, value_name = "TIME", default_value = "24h")]
    since: String,
    #[command(flatten)]
    limit: Limit,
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
    let items = group(join_same_causes(entries));
    let is_complete = read.iter().all(|section| section.problem.is_none());
    let ok = items.is_empty() && is_complete;
    let (items, total) = args.limit.cut(items, DEFAULT_LIMIT);

    let mut data = list(items.iter().map(item).collect(), total);
    data["ok"] = ok.into();
    data["sections"] = read.iter().map(ReadSection::to_value).collect();
    let text = [text(&items, total, is_complete), notes(&read)].concat();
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
    // The sort is stable, so the most frequent line of a log stays the first of that log.
    groups.sort_by_key(|entry| entry.kind);
    groups
}

fn item(entry: &Entry) -> Value {
    json!({
        "service": entry.service,
        "kind": entry.kind.as_str(),
        "message": entry.message,
        "count": entry.count,
        "last_at": entry.last_at.map(|time| time.to_string()),
    })
}

fn text(items: &[Entry], total: usize, is_complete: bool) -> String {
    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|entry| {
            vec![
                entry.kind.as_str().to_owned(),
                entry.service.clone(),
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
    super::rows_text(&rows, total, nothing)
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
