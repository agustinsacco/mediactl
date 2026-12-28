//! Who used the server, from its log. The log is the only place that has requests, so everything here is counted from
//! lines that a stranger can write a part of.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::LazyLock;

use jiff::Timestamp;
use regex::Regex;
use serde_json::{Value, json};

use super::{connect, is_user};
use crate::adapters::plex::PlexClient;
use crate::commands::meta::{
    CommandMeta, Field, OLDEST_AT, Output, PROBLEM, REACHES_SINCE, SINCE_APPLIED, Scope,
    TIME_ZONE_SOURCE, field,
};
use crate::commands::{OneService, SINCE, problem, problem_text};
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::output::{Outcome, line, list};
use crate::core::runtime::{Runtime, in_parallel};
use crate::core::time::parse_since;
use crate::logs::{LogLine, read_plex};

/// The most addresses and items of one user that are listed. Their number is always given.
const MOST_LISTED: usize = 20;
/// Requests to Plex at the same time, for the titles.
const PARALLEL_TITLES: usize = 8;
/// A player reports every 10 seconds. After a longer silence it was not playing.
const LONGEST_GAP_SECONDS: i64 = 60;

pub const META: CommandMeta = CommandMeta {
    name: "plex access",
    description: "Show who used the server, from its log: requests, routes, addresses, items played, relay use and refused requests. The requests that Plex sends to itself do not count",
    mutating: false,
    scope: Scope::One(super::APPS),
    output: Output::List {
        item: ITEM,
        also: &[
            field(
                "relay_connections",
                "integer",
                "How often Plex opened a connection through its relay servers",
            ),
            field(
                "denied",
                "array",
                "Refused requests: address, status (401 or 403), requests. The 20 most frequent",
            ),
            field("denied_total", "integer", "All refused requests"),
            TIME_ZONE_SOURCE,
            SINCE_APPLIED,
            REACHES_SINCE,
            OLDEST_AT,
            PROBLEM,
        ],
    },
    example: &["--since", "2d", "--user", "ann"],
};

const ITEM: &[Field] = &[
    field(
        "user",
        "string|null",
        "null for requests without a user, such as those before a login",
    ),
    field("requests", "integer", "All requests of the user"),
    field("first_at", "string|null", "The first request"),
    field("last_at", "string|null", "The last request"),
    field(
        "routes",
        "object",
        "Requests by route: lan, wan, loopback (the relay, or a proxy on the machine of Plex), other",
    ),
    field(
        "addresses",
        "array",
        "Where the connections came from: address, requests. Behind a proxy it is the address of the proxy. The 20 most frequent",
    ),
    field("address_count", "integer", "All of these addresses"),
    field(
        "forwarded_addresses",
        "array",
        "The clients that a proxy named in X-Forwarded-For: address, requests. A client can invent it. The 20 most frequent",
    ),
    field(
        "forwarded_address_count",
        "integer",
        "All of these addresses",
    ),
    field(
        "played",
        "array",
        "Items: title, rating_key, minutes. The 20 longest",
    ),
    field("played_count", "integer", "All items played"),
];

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(long, value_name = "TIME", help = SINCE, default_value = "24h")]
    since: String,
    /// Only users with this in their name
    #[arg(long, value_name = "NAME")]
    user: Option<String>,
    #[command(flatten)]
    scope: OneService,
}

pub fn run(args: &Args, runtime: &Runtime) -> Result<Outcome> {
    let since = parse_since(&args.since, runtime.now(), &runtime.time_zone)?;
    let (service, client) = connect(runtime, args.scope.service.as_deref())?;
    let mut tally = Tally::default();
    let coverage = read_plex(runtime, service, since, &mut |line, about| {
        if about.is_after_answer {
            // The line that says so can be missing.
            tally.own_thread = None;
        }
        if about.is_from_mediactl {
            tally.leave_out(&line);
        } else {
            tally.add(&line);
        }
    })?;
    let mut visitors: Vec<(Option<String>, Visitor)> = tally
        .visitors
        .into_iter()
        .filter(|(name, _)| is_user(name.as_deref(), args.user.as_deref()))
        .collect();
    visitors.sort_by(|a, b| (b.1.requests, &a.0).cmp(&(a.1.requests, &b.0)));

    let titles = titles(&client, &visitors);
    let items: Vec<Value> = visitors
        .iter()
        .map(|(name, visitor)| visitor.to_value(name.as_deref(), &titles.known))
        .collect();
    let denied_total: u64 = tally.denied.values().sum();
    let denied: Vec<Value> = most(&tally.denied)
        .into_iter()
        .map(|((address, status), requests)| {
            json!({ "address": address.map(|address| address.to_string()), "status": status, "requests": requests })
        })
        .collect();

    let mut text: Vec<String> = items.iter().map(shown).collect();
    if items.is_empty() {
        text.push("No requests of users".to_owned());
    }
    text.push(format!("relay_connections={}", tally.relay_connections));
    text.push(format!("denied={denied_total}{}", pairs(&denied, "status")));
    text.extend(coverage.notes());
    if let Some(error) = &titles.problem {
        text.push(problem_text(error));
    }

    let total = items.len();
    let mut data = list(items, total);
    data["relay_connections"] = tally.relay_connections.into();
    data["denied"] = denied.into();
    data["denied_total"] = denied_total.into();
    data["problem"] = problem(&titles.problem.map_or(Ok(()), Err));
    for (name, value) in coverage.fields() {
        data[name] = value;
    }
    Ok(Outcome::new(data, text.join("\n")))
}

#[derive(Default)]
struct Tally {
    visitors: HashMap<Option<String>, Visitor>,
    relay_connections: u64,
    denied: HashMap<(Option<IpAddr>, u16), u64>,
    /// The address that a proxy named, by the request or the thread that logged it, until the request is known.
    forwarded: HashMap<String, Forwarded>,
    /// By thread: the address that was counted when the thread named the user, until its request is known.
    counted: HashMap<String, Forwarded>,
    /// The thread that logged the request of mediactl for this log. What it says next is about that request too, until
    /// Plex has answered it.
    own_thread: Option<String>,
}

#[derive(Default)]
struct Visitor {
    requests: u64,
    first: Option<Timestamp>,
    last: Option<Timestamp>,
    routes: BTreeMap<&'static str, u64>,
    addresses: HashMap<IpAddr, u64>,
    forwarded: HashMap<IpAddr, u64>,
    playing: HashMap<String, Playing>,
}

/// An address that a proxy named.
struct Forwarded {
    address: IpAddr,
    is_counted: bool,
    /// The visitor that it was counted for.
    user: Option<String>,
}

#[derive(Default)]
struct Playing {
    seconds: i64,
    /// The last report that said "playing".
    since: Option<Timestamp>,
}

/// A line of the server log, without its time and level.
struct Message<'t> {
    /// The number of the request if the line has one, else the thread.
    key: String,
    text: &'t str,
}

impl<'t> Message<'t> {
    fn parse(text: &'t str) -> Option<Self> {
        static PARTS: LazyLock<Regex> = LazyLock::new(|| {
            // The time is there when the zone is not known.
            pattern(
                r"^(?:\w{3} +\d{1,2}, \d{4} [\d:.]+ )?\[(\w+)\] [A-Z]+ - (?:\[Req#([0-9a-f]+)\] )?",
            )
        });
        let first = text.lines().next()?;
        let parts = PARTS.captures(first)?;
        let key = match parts.get(2) {
            Some(request) => request_key(request.as_str()),
            None => format!("thread {}", &parts[1]),
        };
        Some(Self {
            key,
            text: &first[parts.get(0)?.end()..],
        })
    }
}

fn request_key(number: &str) -> String {
    format!("request {number}")
}

/// Every pattern in this file goes through here.
fn pattern(text: &str) -> Regex {
    // Invariant: the patterns are constants, and a test uses each of them.
    Regex::new(text).expect("a constant pattern compiles")
}

struct Request<'t> {
    address: Option<IpAddr>,
    route: &'static str,
    path: &'t str,
    number: Option<&'t str>,
    user: Option<&'t str>,
}

impl<'t> Request<'t> {
    /// `Request: [192.0.2.7:49822 (WAN)] GET /library (4 live) #563 TLS GZIP Signed-in Token (Ann)`
    fn parse(message: &'t str) -> Option<Self> {
        static REQUEST: LazyLock<Regex> =
            LazyLock::new(|| pattern(r"^Request: \[(\S+) \((.*?)\)\] [A-Z]+ (\S+)(.*)$"));
        static TOKEN: LazyLock<Regex> =
            LazyLock::new(|| pattern(r"Token \(([^()]*(?:\([^()]*\)[^()]*)*)\)"));
        let parts = REQUEST.captures(message)?;
        let rest = parts.get(4)?.as_str();
        let user = TOKEN
            .captures(rest)
            .and_then(|token| token.get(1))
            .map(|name| name.as_str().trim())
            .filter(|name| !name.is_empty());
        Some(Self {
            address: address_of(&parts[1]),
            route: route_of(&parts[2]),
            path: parts.get(3)?.as_str(),
            number: number_of(rest),
            user,
        })
    }

    /// Plex asks itself all the time: its plug-ins, the scanner, and the transcoder that reports its progress.
    fn is_own(&self, is_forwarded: bool) -> bool {
        self.route == "loopback"
            && !is_forwarded
            && (self.user.is_none() || self.path.starts_with("/video/:/transcode/session/"))
    }

    /// The item and whether it plays, when a player reports its progress.
    fn progress(&self) -> Option<(String, bool)> {
        let (path, query) = self.path.split_once('?')?;
        if path != "/:/timeline" {
            return None;
        }
        let value = |name: &str| {
            url::form_urlencoded::parse(query.as_bytes())
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
        };
        let key = value("ratingKey")
            .filter(|key| key.len() <= 20 && key.bytes().all(|byte| byte.is_ascii_digit()))
            .filter(|key| !key.is_empty())?;
        Some((key, value("state").as_deref() == Some("playing")))
    }
}

fn number_of(rest: &str) -> Option<&str> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(?: \(\d+ live\))? #([0-9a-f]+)"));
    Some(NUMBER.captures(rest)?.get(1)?.as_str())
}

fn route_of(network: &str) -> &'static str {
    let is = |word: &str| network.to_ascii_lowercase().contains(word);
    if is("loopback") {
        "loopback"
    } else if is("wan") {
        "wan"
    } else if is("subnet") || is("lan") {
        "lan"
    } else {
        "other"
    }
}

/// Reads `192.0.2.1`, `192.0.2.1:80`, `2001:db8::1`, `[2001:db8::1]` and `[2001:db8::1]:80`.
fn address_of(text: &str) -> Option<IpAddr> {
    let text = text.trim().trim_matches('"');
    let bare = text.trim_start_matches('[').trim_end_matches(']');
    text.parse::<SocketAddr>()
        .map(|address| address.ip())
        .or_else(|_| bare.parse())
        .ok()
        .map(|address: IpAddr| address.to_canonical())
}

static COMPLETED: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^Completed: \[(\S+)\] (\d{3}) [A-Z]+ \S+(.*)$"));

impl Tally {
    fn add(&mut self, line: &LogLine) {
        static AUTHENTICATED: LazyLock<Regex> =
            LazyLock::new(|| pattern(r"^Auth: authenticated user \d+ as (.+)$"));
        static FORWARDED: LazyLock<Regex> =
            LazyLock::new(|| pattern(r"X-Forwarded-For: ([^,\s]+)"));

        let Some(message) = Message::parse(&line.text) else {
            return;
        };
        let is_of_own_thread = self.own_thread.as_ref() == Some(&message.key);
        if let Some(request) = Request::parse(message.text) {
            if is_of_own_thread {
                self.own_thread = None;
            }
            self.request(&message.key, &request, line);
        } else if let Some(parts) = COMPLETED.captures(message.text) {
            // Its line is not always there, for example when the log starts in the middle of a request.
            let named =
                number_of(&parts[3]).and_then(|number| self.forwarded.remove(&request_key(number)));
            if let Ok(status @ (401 | 403)) = parts[2].parse::<u16>() {
                let address = named
                    .map(|named| named.address)
                    .or_else(|| address_of(&parts[1]));
                *self.denied.entry((address, status)).or_default() += 1;
            }
        } else if is_of_own_thread {
            // The address and the user of mediactl itself.
        } else if let Some(parts) = AUTHENTICATED.captures(message.text) {
            let user = Some(parts[1].trim().to_owned());
            self.count_forwarded(&message.key, user);
            if let Some(forwarded) = self.forget_thread(&message.key) {
                self.counted.insert(message.key, forwarded);
            }
        } else if let Some(parts) = FORWARDED.captures(message.text) {
            // The first one is the client. Each proxy adds its own at the end.
            if let Some(address) = address_of(&parts[1]) {
                let forwarded = Forwarded {
                    address,
                    is_counted: false,
                    user: None,
                };
                self.forwarded.insert(message.key, forwarded);
            }
        } else if message.text.contains("PlexRelay]") && message.text.contains("Allocated port") {
            self.relay_connections += 1;
        }
    }

    /// A thread takes the next request at once, and that one is of somebody else.
    fn forget_thread(&mut self, key: &str) -> Option<Forwarded> {
        key.starts_with("thread ")
            .then(|| self.forwarded.remove(key))
            .flatten()
    }

    /// Takes the line about the request of mediactl for this log. Reading the log is no use of the server, so an
    /// address that an earlier line named for it does not count either.
    fn leave_out(&mut self, line: &LogLine) {
        let Some(message) = Message::parse(&line.text) else {
            return;
        };
        if COMPLETED.is_match(message.text) {
            // mediactl sends its second request after this, so no other one is open.
            self.own_thread = None;
        }
        let Some(request) = Request::parse(message.text) else {
            return;
        };
        let by_number = request
            .number
            .and_then(|number| self.forwarded.remove(&request_key(number)));
        let by_thread = [
            self.forwarded.remove(&message.key),
            self.counted.remove(&message.key),
        ];
        self.own_thread = Some(message.key);
        for forwarded in by_thread.into_iter().chain([by_number]).flatten() {
            if forwarded.is_counted {
                self.discount(&forwarded);
            }
        }
    }

    fn discount(&mut self, forwarded: &Forwarded) {
        let Some(visitor) = self.visitors.get_mut(&forwarded.user) else {
            return;
        };
        if let Some(count) = visitor.forwarded.get_mut(&forwarded.address) {
            *count -= 1;
        }
        visitor.forwarded.retain(|_, count| *count > 0);
        if visitor.requests == 0 && visitor.forwarded.is_empty() {
            self.visitors.remove(&forwarded.user);
        }
    }

    /// Counts the address once, whichever line names the user first.
    fn count_forwarded(&mut self, key: &str, user: Option<String>) {
        if let Some(forwarded) = self.forwarded.get_mut(key).filter(|it| !it.is_counted) {
            forwarded.is_counted = true;
            forwarded.user.clone_from(&user);
            let visitor = self.visitors.entry(user).or_default();
            *visitor.forwarded.entry(forwarded.address).or_default() += 1;
        }
    }

    fn request(&mut self, thread: &str, request: &Request<'_>, line: &LogLine) {
        // The number of the request is on its last line too, and the thread is not.
        let key = request
            .number
            .map_or_else(|| thread.to_owned(), request_key);
        self.counted.remove(thread);
        if let Some(forwarded) = self.forwarded.remove(thread) {
            self.forwarded.insert(key.clone(), forwarded);
        }
        let is_forwarded = self.forwarded.contains_key(&key);
        if request.is_own(is_forwarded) {
            return;
        }
        let user = request.user.map(str::to_owned);
        self.count_forwarded(&key, user.clone());
        self.forget_thread(&key);
        let visitor = self.visitors.entry(user).or_default();
        visitor.requests += 1;
        visitor.first = visitor.first.or(line.time);
        visitor.last = line.time.or(visitor.last);
        *visitor.routes.entry(request.route).or_default() += 1;
        if let Some(address) = request.address {
            *visitor.addresses.entry(address).or_default() += 1;
        }
        if let Some((key, is_playing)) = request.progress() {
            let playing = visitor.playing.entry(key).or_default();
            playing.report(line.order, is_playing);
        }
    }
}

impl Playing {
    fn report(&mut self, now: Timestamp, is_playing: bool) {
        if let Some(before) = self.since {
            let gap = now.as_second() - before.as_second();
            if (0..=LONGEST_GAP_SECONDS).contains(&gap) {
                self.seconds += gap;
            }
        }
        self.since = is_playing.then_some(now);
    }
}

impl Visitor {
    fn to_value(&self, user: Option<&str>, titles: &HashMap<String, String>) -> Value {
        let time = |time: Option<Timestamp>| time.map(|time| time.to_string());
        let route = |name| self.routes.get(name).copied().unwrap_or(0);
        let played: Vec<Value> = self
            .played()
            .into_iter()
            .take(MOST_LISTED)
            .map(|(key, seconds)| {
                #[expect(clippy::cast_precision_loss, reason = "it is rounded anyway")]
                let minutes = (seconds as f64 / 6.0).round() / 10.0;
                json!({ "title": titles.get(key), "rating_key": key, "minutes": minutes })
            })
            .collect();
        json!({
            "user": user,
            "requests": self.requests,
            "first_at": time(self.first),
            "last_at": time(self.last),
            "routes": {
                "lan": route("lan"),
                "wan": route("wan"),
                "loopback": route("loopback"),
                "other": route("other"),
            },
            "addresses": address_list(&self.addresses),
            "address_count": self.addresses.len(),
            "forwarded_addresses": address_list(&self.forwarded),
            "forwarded_address_count": self.forwarded.len(),
            "played": played,
            "played_count": self.played().len(),
        })
    }

    /// The items that ran, the longest first.
    fn played(&self) -> Vec<(&str, i64)> {
        let mut played: Vec<(&str, i64)> = self
            .playing
            .iter()
            .filter(|(_, playing)| playing.seconds > 0)
            .map(|(key, playing)| (key.as_str(), playing.seconds))
            .collect();
        played.sort_by(|a, b| (b.1, a.0).cmp(&(a.1, b.0)));
        played
    }
}

fn address_list(addresses: &HashMap<IpAddr, u64>) -> Vec<Value> {
    most(addresses)
        .into_iter()
        .map(|(address, requests)| json!({ "address": address.to_string(), "requests": requests }))
        .collect()
}

/// The most frequent first.
fn most<K: Ord>(counts: &HashMap<K, u64>) -> Vec<(&K, u64)> {
    let mut sorted: Vec<(&K, u64)> = counts.iter().map(|(key, count)| (key, *count)).collect();
    sorted.sort_by(|a, b| (b.1, a.0).cmp(&(a.1, b.0)));
    sorted.truncate(MOST_LISTED);
    sorted
}

struct Titles {
    known: HashMap<String, String>,
    /// Why some are missing. An item that was deleted is no problem.
    problem: Option<Error>,
}

fn titles(client: &PlexClient, visitors: &[(Option<String>, Visitor)]) -> Titles {
    let mut keys: Vec<&str> = visitors
        .iter()
        .flat_map(|(_, visitor)| visitor.played().into_iter().take(MOST_LISTED))
        .map(|(key, _)| key)
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let mut titles = Titles {
        known: HashMap::new(),
        problem: None,
    };
    for some in keys.chunks(PARALLEL_TITLES) {
        for (key, item) in some.iter().zip(in_parallel(some, |key| client.item(key))) {
            match item {
                Ok(item) => {
                    let title = item.and_then(|item| item.full_title());
                    titles
                        .known
                        .extend(title.map(|title| ((*key).to_owned(), title)));
                }
                Err(error) if error.kind == ErrorKind::NotFound => {}
                Err(error) => titles.problem = Some(error),
            }
        }
        // The next ones would fail the same way, and each can take the whole time limit.
        if titles.problem.is_some() {
            break;
        }
    }
    titles
}

fn shown(item: &Value) -> String {
    let mut lines = vec![format!(
        "{}  requests={}  first={}  last={}",
        line(item["user"].as_str().unwrap_or("(no user)")),
        item["requests"],
        item["first_at"].as_str().unwrap_or("?"),
        item["last_at"].as_str().unwrap_or("?"),
    )];
    let routes: Vec<String> = item["routes"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, count)| **count != json!(0))
        .map(|(name, count)| format!("{name}={count}"))
        .collect();
    lines.push(format!("    routes: {}", routes.join(" ")));
    for (name, key, count) in [
        ("addresses", "addresses", "address_count"),
        (
            "forwarded for",
            "forwarded_addresses",
            "forwarded_address_count",
        ),
    ] {
        let list = item[key].as_array().map(Vec::as_slice).unwrap_or_default();
        if !list.is_empty() {
            let more = cut_note(list.len(), &item[count]);
            lines.push(format!("    {name}{}{more}", pairs(list, "requests")));
        }
    }
    let played = item["played"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for entry in played {
        let title = entry["title"].as_str().map_or_else(
            || format!("item {}", entry["rating_key"].as_str().unwrap_or_default()),
            line,
        );
        lines.push(format!("    played {title}  {} min", entry["minutes"]));
    }
    let more = cut_note(played.len(), &item["played_count"]);
    if !more.is_empty() {
        lines.push(format!("    played{more}"));
    }
    lines.join("\n")
}

/// `: 192.0.2.7 (12), 192.0.2.8 (3)`, or with the status: `: 192.0.2.7 401 (12)`.
fn pairs(list: &[Value], detail: &str) -> String {
    let parts: Vec<String> = list
        .iter()
        .map(|entry| {
            let status = if detail == "status" {
                format!(" {}", entry["status"])
            } else {
                String::new()
            };
            let address = entry["address"].as_str().unwrap_or("?");
            format!("{address}{status} ({})", entry["requests"])
        })
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(": {}", parts.join(", "))
    }
}

fn cut_note(shown: usize, all: &Value) -> String {
    match all.as_u64() {
        Some(all) if all > shown as u64 => format!(" and {} more", all - shown as u64),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tally(lines: &[(&str, &str)]) -> Tally {
        let mut tally = Tally::default();
        for (time, text) in lines {
            let time: Timestamp = format!("2026-06-15T{time}Z").parse().unwrap();
            tally.add(&LogLine {
                time: Some(time),
                order: time,
                level: None,
                text: (*text).to_owned(),
                is_cut: false,
            });
        }
        tally
    }

    fn user<'t>(tally: &'t Tally, name: &str) -> &'t Visitor {
        &tally.visitors[&Some(name.to_owned())]
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn a_request_line_is_understood() {
        for (line, address, route, user) in [
            (
                "Request: [172.30.99.1:49822 (Allowed Network (Subnet))] GET /x (4 live) #563",
                Some("172.30.99.1"),
                "lan",
                None,
            ),
            (
                "Request: [[2001:db8::7]:49822 (WAN)] GET /x (4 live) #563 TLS GZIP Signed-in Token (Ann (kids))",
                Some("2001:db8::7"),
                "wan",
                Some("Ann (kids)"),
            ),
            (
                "Request: [[::ffff:192.0.2.9]:1 (Subnet)] GET /x (4 live) #5 Token (Bob) (range: bytes=0-)",
                Some("192.0.2.9"),
                "lan",
                Some("Bob"),
            ),
            (
                "Request: [127.0.0.1:38248 (Loopback)] GET /x (3 live) #4 GZIP Token ()",
                Some("127.0.0.1"),
                "loopback",
                None,
            ),
            ("Request: [? (Strange)] GET /x", None, "other", None),
        ] {
            let request = Request::parse(line).unwrap();
            assert_eq!(request.address, address.map(ip), "{line}");
            assert_eq!((request.route, request.user), (route, user), "{line}");
        }
        assert!(
            Request::parse("Request: didn't get any data from [::1]:38228: End of file").is_none()
        );
    }

    #[test]
    fn plex_itself_is_not_a_user() {
        let found = tally(&[
            (
                "10:00:00",
                "[1] DEBUG - Request: [127.0.0.1:1 (Loopback)] GET /identity (3 live) #3",
            ),
            (
                "10:00:01",
                "[1] DEBUG - Request: [[::1]:1 (Loopback)] GET /x (3 live) #4 GZIP Token ()",
            ),
            (
                "10:00:02",
                "[1] DEBUG - Request: [127.0.0.1:1 (Loopback)] PUT /video/:/transcode/session/a/b/progress (3 live) #5 Token (Ann)",
            ),
        ]);
        assert!(found.visitors.is_empty());
        // The relay and a proxy on the same machine come from there too.
        let found = tally(&[
            (
                "10:00:00",
                "[1] DEBUG - Request: [127.0.0.1:1 (Loopback)] GET /x (3 live) #6 Token (Ann)",
            ),
            (
                "10:00:01",
                "[2] DEBUG - [Req#7] X-Forwarded-For: 203.0.113.5",
            ),
            (
                "10:00:01",
                "[2] DEBUG - Request: [127.0.0.1:1 (Loopback)] GET /x (3 live) #7",
            ),
        ]);
        assert_eq!(user(&found, "Ann").routes["loopback"], 1);
        assert_eq!(found.visitors[&None].forwarded[&ip("203.0.113.5")], 1);
    }

    #[test]
    fn the_address_behind_a_proxy_belongs_to_the_right_request() {
        let found = tally(&[
            (
                "10:00:00",
                "[1] DEBUG - X-Forwarded-For: 203.0.113.5, 192.0.2.1",
            ),
            ("10:00:00", "[2] DEBUG - X-Forwarded-For: [2001:db8::9]:443"),
            ("10:00:00", "[1] DEBUG - Auth: authenticated user 7 as Ann"),
            (
                "10:00:00",
                "[2] DEBUG - Request: [192.0.2.1:5 (WAN)] GET /x (2 live) #a1 Token (Bob)",
            ),
            // This thread has a new request, without a proxy.
            (
                "10:00:01",
                "[1] DEBUG - Request: [192.0.2.44:5 (Subnet)] GET /x (2 live) #a2 Token (Cy)",
            ),
            ("10:00:01", "[1] DEBUG - X-Forwarded-For: not-an-address"),
            // With the number of the request, in the other order.
            (
                "10:00:02",
                "[4] DEBUG - [Req#a3] X-Forwarded-For: 203.0.113.6",
            ),
            (
                "10:00:02",
                "[5] DEBUG - Request: [192.0.2.1:5 (WAN)] GET /x (2 live) #a3 Token (Di)",
            ),
            (
                "10:00:02",
                "[6] DEBUG - [Req#a3] Auth: authenticated user 9 as Di",
            ),
        ]);
        assert_eq!(
            user(&found, "Ann").forwarded,
            [(ip("203.0.113.5"), 1)].into()
        );
        assert_eq!(
            user(&found, "Bob").forwarded,
            [(ip("2001:db8::9"), 1)].into()
        );
        assert_eq!(
            user(&found, "Di").forwarded,
            [(ip("203.0.113.6"), 1)].into()
        );
        assert!(user(&found, "Cy").forwarded.is_empty());
        assert_eq!(user(&found, "Cy").addresses, [(ip("192.0.2.44"), 1)].into());
    }

    #[test]
    fn the_request_for_the_log_leaves_nothing_behind() {
        let time: Timestamp = "2026-06-15T10:00:00Z".parse().unwrap();
        let line = |text: &str| LogLine {
            time: Some(time),
            order: time,
            level: None,
            text: text.to_owned(),
            is_cut: false,
        };
        let forwarded = "[1] DEBUG - X-Forwarded-For: 203.0.113.5";
        let numbered = "[1] DEBUG - [Req#b1] X-Forwarded-For: 203.0.113.5";
        let user = "[1] DEBUG - Auth: authenticated user 7 as Ann";
        let numbered_user = "[1] DEBUG - [Req#b1] Auth: authenticated user 7 as Ann";
        let own = "[1] DEBUG - Request: [192.0.2.1:5 (WAN)] GET /diagnostics/logs?mediactl=1 (2 live) #b1 Token (Ann)";
        for (before, after) in [
            (&[][..], &[][..]),
            (&[forwarded], &[numbered_user]),
            (&[forwarded, user], &[]),
            (&[numbered], &[numbered_user]),
            (&[numbered, numbered_user], &[]),
            // The line of the proxy can also come last.
            (&[], &[forwarded, user]),
            (&[user], &[forwarded, user]),
        ] {
            let mut tally = Tally::default();
            for text in before {
                tally.add(&line(text));
            }
            tally.leave_out(&line(own));
            for text in after {
                tally.add(&line(text));
            }
            assert_eq!(tally.visitors.len(), 0, "{before:?} {after:?}");
        }
        // The same address and user in another request stay.
        let mut tally = Tally::default();
        let other = own.replace("b1", "b2");
        for text in [forwarded, user, &other, forwarded, user] {
            tally.add(&line(text));
        }
        tally.leave_out(&line(own));
        let ann = &tally.visitors[&Some("Ann".to_owned())];
        assert_eq!((ann.requests, ann.forwarded[&ip("203.0.113.5")]), (1, 1));
    }

    #[test]
    fn a_refused_request_has_the_address_of_the_client() {
        let found = tally(&[
            ("10:00:00", "[1] DEBUG - X-Forwarded-For: 203.0.113.5"),
            (
                "10:00:00",
                "[1] DEBUG - Request: [192.0.2.1:5 (WAN)] GET /x (2 live) #a1",
            ),
            (
                "10:00:00",
                "[3] DEBUG - Completed: [192.0.2.1:5] 401 GET /x (2 live) #a1 0ms 100 bytes",
            ),
            (
                "10:00:01",
                "[3] DEBUG - Completed: [192.0.2.1:5] 401 GET /x (2 live) #a1 0ms 100 bytes",
            ),
            (
                "10:00:01",
                "[3] DEBUG - Completed: [[2001:db8::7]:5] 403 GET /x (2 live) #a3 0ms",
            ),
            (
                "10:00:01",
                "[3] DEBUG - Completed: [192.0.2.1:5] 404 GET /x (2 live) #a4 0ms",
            ),
        ]);
        let expected = [
            ((Some(ip("203.0.113.5")), 401), 1),
            ((Some(ip("192.0.2.1")), 401), 1),
            ((Some(ip("2001:db8::7")), 403), 1),
        ];
        assert_eq!(found.denied, expected.into());
    }

    #[test]
    fn minutes_are_the_time_between_reports_of_playing() {
        let report = |time: &'static str, state: &str, key: &str| {
            (
                time,
                format!(
                    "[1] DEBUG - Request: [192.0.2.7:5 (WAN)] GET /:/timeline?ratingKey={key}&state={state}&time=1 (2 live) #1 Token (Ann)"
                ),
            )
        };
        let lines = [
            report("10:00:00", "playing", "5"),
            report("10:00:10", "playing", "5"),
            report("10:00:40", "paused", "5"),
            report("10:00:50", "paused", "5"),
            report("10:01:00", "playing", "5"),
            // The player was off for an hour.
            report("11:01:00", "playing", "5"),
            report("11:01:20", "stopped", "5"),
            report("11:02:00", "playing", "../x"),
            report("11:02:10", "playing", "../x"),
            report("11:03:00", "playing", "6"),
        ];
        let lines: Vec<(&str, &str)> = lines
            .iter()
            .map(|(time, text)| (*time, text.as_str()))
            .collect();
        assert_eq!(user(&tally(&lines), "Ann").played(), [("5", 60)]);
    }

    #[test]
    fn the_relay_is_counted() {
        let found = tally(&[
            (
                "10:00:00",
                "[1] INFO - [PlexRelay] Allocated port 21456 for remote forward",
            ),
            ("10:00:01", "[1] INFO - [PlexRelay] Connected"),
            (
                "10:00:02",
                "[1] DEBUG - Request: [192.0.2.7:5 (WAN)] GET /PlexRelay]Allocated%20port (2 live) #1 Token (Ann)",
            ),
        ]);
        assert_eq!(found.relay_connections, 1);
    }
}
