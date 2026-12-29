//! What a command promises to programs. `mediactl schema` combines it with the clap definition.

use crate::core::app::App;
use crate::logs::ZoneSource;

#[derive(Debug, Clone, Copy)]
pub struct CommandMeta {
    /// The full path, for example `secret set`.
    pub name: &'static str,
    /// Also the text of `--help`.
    pub description: &'static str,
    /// Whether mediactl itself changes an app, or a file outside its cache and state directories.
    /// `false` is a promise: an agent may run the command without asking.
    pub mutating: bool,
    pub scope: Scope,
    pub output: Output,
    /// The arguments of one correct call, after the name.
    pub example: &'static [&'static str],
}

/// Which services a command works on. See "Service selection" in the design.
#[derive(Debug, Clone, Copy)]
pub enum Scope {
    /// The caller chooses no service. The command uses none, or all that it needs.
    None,
    One(&'static [App]),
    Many(&'static [App]),
}

#[derive(Debug, Clone, Copy)]
pub enum Output {
    /// These fields.
    Object(&'static [Field]),
    /// `{"items", "total", "truncated"}`. `item` describes one item, `also` the other fields beside `items`.
    List {
        item: &'static [Field],
        also: &'static [Field],
    },
    /// These fields, but the result is a text for another program. It is printed as text also in a pipe, unless
    /// `--json` or `--output json` is given.
    Document(&'static [Field]),
    /// The description says what it is.
    Any,
}

/// A field that is always there. A value that is missing is `null`.
#[derive(Debug, Clone, Copy)]
pub struct Field {
    pub name: &'static str,
    pub kind: &'static str,
    pub description: &'static str,
    /// The only values that it can have. The redactor never hides them.
    pub values: &'static [&'static str],
}

/// `kind` is a JSON type, or two with `|` between them.
pub const fn field(name: &'static str, kind: &'static str, description: &'static str) -> Field {
    Field {
        name,
        kind,
        description,
        values: &[],
    }
}

impl Field {
    #[must_use]
    pub const fn one_of(mut self, values: &'static [&'static str]) -> Self {
        self.values = values;
        self
    }
}

pub const PROBLEM: Field = field(
    "problem",
    "object|null",
    "What is wrong: kind, message, hint",
);
pub const CHANGED: Field = field("changed", "boolean", "Whether this run changed something");

/// For a command whose result can say that a part of it is not known.
pub const CHANGED_IF_KNOWN: Field = field(
    "changed",
    "boolean|null",
    "Whether this run changed something. null: a change was sent, and nobody knows whether it happened",
);

/// How far a log goes back. Every result that comes from a log has these four.
pub const TIME_ZONE_SOURCE: Field = field(
    "time_zone_source",
    "string|null",
    "Where the zone of the log times comes from. derived: worked out from a local time of the app, so lines from before a change of daylight saving time are one hour off. null: not known",
)
.one_of(ZoneSource::NAMES);
pub const SINCE_APPLIED: Field = field(
    "since_applied",
    "boolean",
    "false: the lines can be older than --since, because their time is not known",
);
pub const REACHES_SINCE: Field = field(
    "reaches_since",
    "boolean|null",
    "false: the log starts after --since, so something can be missing. null: not known",
);
pub const OLDEST_AT: Field = field(
    "oldest_at",
    "string|null",
    "The time of the oldest line that was found in the log",
);

impl Output {
    /// Every field, wherever it is.
    pub fn fields(&self) -> impl Iterator<Item = &'static Field> {
        let (item, also): (&'static [Field], &'static [Field]) = match *self {
            Self::Object(fields) | Self::Document(fields) => (fields, &[]),
            Self::List { item, also } => (item, also),
            Self::Any => (&[], &[]),
        };
        item.iter().chain(also)
    }
}
