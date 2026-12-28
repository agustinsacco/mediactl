//! The settings of Radarr and Sonarr. In a file, other items are named and never numbered, and the `fields` of a
//! connection are an object of name and value.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::value::{
    Difference, compare, has_private_part, hidden, holds_marker, is_empty, is_marker, is_private,
    marker, normal, restored,
};
use super::{
    Action, Change, Exported, Files, Plan, Reason, STATE_COMMAND, Sent, Target, arr_profile,
    bad_file, object, objects, only_in_app, repeated, split_programs, text, unknown_settings,
};
use crate::adapters::adapter;
use crate::adapters::arr::ArrClient;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::Method;
use crate::core::output::app_words;
use crate::core::runtime::Runtime;

/// In the order of apply: an item comes after the ones that it names.
pub const AREAS: &[&str] = &[
    "tag",
    "customformat",
    "qualityprofile",
    "qualitydefinition",
    "rootfolder",
    "downloadclient",
    "indexer",
    "releaseprofile",
    "delayprofile",
    "notification",
    "config-naming",
    "config-mediamanagement",
    "config-indexer",
    "config-downloadclient",
];

/// Items with `fields`, which connect the app to something. The app tests the connection when it saves one.
const CONNECTIONS: [&str; 3] = ["downloadclient", "indexer", "notification"];

/// A reference by ID, and the area that it points to. 0 is no reference.
const REFERENCES: [(&str, &str); 2] = [
    ("downloadClientId", "downloadclient"),
    ("indexerId", "indexer"),
];

/// The delay profile that always exists has this order. It applies to everything without a tag.
const DEFAULT_ORDER: i64 = i32::MAX as i64;

/// The app connects to the target of the item before it answers, and waits up to 100 s for it.
const SAVE_TIMEOUT: Duration = Duration::from_mins(2);

/// Settings of the item that say where it connects to.
const ADDRESS_NAMES: [&str; 11] = [
    "url", "host", "server", "ssl", "tls", "address", "domain", "endpoint", "proxy", "path", "site",
];

type Item = Map<String, Value>;

fn is_single(area: &str) -> bool {
    area.starts_with("config-")
}

/// `config-naming` is `config/naming`.
fn path_of(area: &str) -> String {
    area.replacen('-', "/", 1)
}

pub struct ArrSettings {
    client: ArrClient,
    live: ArrLive,
}

/// What the app answered, by area. An area with one object is a list of one.
#[derive(Debug, Clone, Default)]
pub struct ArrLive(BTreeMap<&'static str, Vec<Item>>);

/// An item of the app beside its form for a file.
struct Entry<'l> {
    identity: String,
    live: &'l Item,
    shown: Item,
}

impl ArrSettings {
    pub fn read(runtime: &Runtime, service: &Service) -> Result<Self> {
        // Both apps answer the same calls. The settings of one must not go to the other.
        adapter(service.app).check(runtime, service)?;
        let client = ArrClient::new(runtime, service)?;
        let mut live = BTreeMap::new();
        for area in AREAS {
            let request = client.read(&path_of(area));
            let items = if is_single(area) {
                vec![request.json()?]
            } else {
                request.json()?
            };
            live.insert(*area, items);
        }
        Ok(Self {
            client,
            live: ArrLive(live),
        })
    }
}

impl ArrLive {
    #[must_use]
    pub fn new(areas: BTreeMap<&'static str, Vec<Item>>) -> Self {
        Self(areas)
    }

    fn of(&self, area: &str) -> &[Item] {
        self.0.get(area).map_or(&[], Vec::as_slice)
    }

    fn name_of(&self, area: &str, id: &Value) -> Option<&Value> {
        let key = if area == "tag" { "label" } else { "name" };
        self.of(area)
            .iter()
            .find(|item| item.get("id") == Some(id))?
            .get(key)
    }

    fn ids(&self, area: &str) -> Vec<(String, i64)> {
        let key = if area == "tag" { "label" } else { "name" };
        let pair = |item: &Item| {
            Some((
                item.get(key)?.as_str()?.to_owned(),
                item.get("id")?.as_i64()?,
            ))
        };
        self.of(area).iter().filter_map(pair).collect()
    }

    fn id_of(&self, area: &str, name: &str) -> Result<i64> {
        let found = self.ids(area).into_iter().find(|(known, _)| known == name);
        found.map(|(_, id)| id).ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                format!("It uses the {area} {name}, which does not exist in the app"),
            )
        })
    }

    fn qualities(&self) -> Vec<&Value> {
        let defined = self
            .of("qualitydefinition")
            .iter()
            .filter_map(|item| item.get("quality"));
        let mut all: Vec<&Value> = defined.collect();
        for profile in self.of("qualityprofile") {
            arr_profile::add_qualities(profile, &mut all);
        }
        all
    }

    /// The items of an area in the order of a file.
    fn entries(&self, area: &str, warnings: &mut BTreeSet<String>) -> Result<Vec<Entry<'_>>> {
        let mut items: Vec<&Item> = self.of(area).iter().collect();
        if area == "delayprofile" {
            items.sort_by_key(|item| item.get("order").and_then(Value::as_i64));
        }
        let shown: Vec<Item> = items
            .iter()
            .enumerate()
            .map(|(place, item)| self.shown(area, item, place, warnings))
            .collect();
        let identities = identities(area, &shown);
        if let Some(name) = repeated(identities.iter().map(String::as_str)) {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!("The app has two items of {area} with the name {name}"),
            )
            .with_hint("Give one of them another name in the app"));
        }
        let mut entries: Vec<Entry<'_>> = identities
            .into_iter()
            .zip(items)
            .zip(shown)
            .map(|((identity, live), shown)| Entry {
                identity,
                live,
                shown,
            })
            .collect();
        if area != "delayprofile" {
            entries.sort_by(|one, other| one.identity.cmp(&other.identity));
        }
        Ok(entries)
    }

    /// The form for a file.
    fn shown(
        &self,
        area: &str,
        item: &Item,
        place: usize,
        warnings: &mut BTreeSet<String>,
    ) -> Item {
        match area {
            "tag" => return only(item, &["label"]),
            "rootfolder" => return only(item, &["path"]),
            "qualityprofile" => {
                let mut item = item.clone();
                item.remove("id");
                return arr_profile::to_file(&item);
            }
            "qualitydefinition" => {
                let mut sizes = only(item, &["title", "minSize", "maxSize", "preferredSize"]);
                let quality = item
                    .get("quality")
                    .map_or(Value::Null, |quality| quality["name"].clone());
                sizes.insert("quality".into(), quality);
                return sizes;
            }
            _ => {}
        }
        let name = item.get("name").and_then(Value::as_str).unwrap_or(area);
        let mut shown = Item::new();
        for (key, value) in item {
            if is_noise(key) {
                continue;
            }
            let value = match key.as_str() {
                "fields" => self.shown_fields(area, name, value, warnings),
                "specifications" => value
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|specification| {
                        let mut part = specification.as_object().cloned().unwrap_or_default();
                        part.retain(|key, _| !is_noise(key));
                        let fields = part.get("fields").cloned().unwrap_or_default();
                        part.insert(
                            "fields".into(),
                            self.shown_fields(area, name, &fields, warnings),
                        );
                        Value::Object(part)
                    })
                    .collect(),
                "tags" => self.labels(name, value, warnings),
                "order" if area == "delayprofile" => {
                    let is_default = value.as_i64() == Some(DEFAULT_ORDER);
                    if is_default {
                        json!("default")
                    } else {
                        json!(place + 1)
                    }
                }
                _ => match REFERENCES.iter().find(|(reference, _)| reference == key) {
                    Some((_, target)) => self.name_of(target, value).cloned().unwrap_or_default(),
                    None => hidden(key, value),
                },
            };
            shown.insert(key.clone(), value);
        }
        shown
    }

    fn labels(&self, name: &str, ids: &Value, warnings: &mut BTreeSet<String>) -> Value {
        let mut labels = Vec::new();
        for id in ids.as_array().into_iter().flatten() {
            match self.name_of("tag", id).and_then(Value::as_str) {
                Some(label) => labels.push(label),
                None => {
                    warnings.insert(format!("{name} has a tag that the app no longer knows"));
                }
            }
        }
        labels.sort_unstable();
        labels.into()
    }

    #[expect(
        clippy::unused_self,
        reason = "it belongs to the other parts of `shown`"
    )]
    fn shown_fields(
        &self,
        area: &str,
        name: &str,
        fields: &Value,
        warnings: &mut BTreeSet<String>,
    ) -> Value {
        let mut shown = Item::new();
        for field in fields.as_array().into_iter().flatten() {
            let Some(key) = field["name"].as_str() else {
                continue;
            };
            let value = if is_secret_field(area, field) {
                marker()
            } else {
                normal(&field["value"])
            };
            if is_marker(&value)
                && !matches!(
                    field["privacy"].as_str(),
                    Some("normal" | "apiKey" | "password" | "userName")
                )
            {
                warnings.insert(format!(
                    "{area} {name}: the app does not say in a known way whether {key} is private, so it is treated as a secret"
                ));
            }
            shown.insert(key.to_owned(), value);
        }
        Value::Object(shown)
    }
}

fn only(item: &Item, keys: &[&str]) -> Item {
    keys.iter()
        .map(|key| {
            (
                (*key).to_owned(),
                normal(item.get(*key).unwrap_or(&Value::Null)),
            )
        })
        .collect()
}

/// Numbers of the database, texts for the user interface, and what the app can do. None of it is a setting.
fn is_noise(key: &str) -> bool {
    key.starts_with("supports")
        || matches!(
            key,
            "id" | "implementationName"
                | "infoLink"
                | "link"
                | "message"
                | "presets"
                | "testCommand"
        )
}

/// A field that the app calls private, or that holds a secret although the app does not say so: a chat address with a
/// token, a cookie, the headers of a webhook. A field without a known privacy is private.
fn is_secret_field(area: &str, field: &Value) -> bool {
    let (name, value) = (field["name"].as_str().unwrap_or_default(), &field["value"]);
    if is_empty(value) {
        return false;
    }
    if field["privacy"] != "normal" || field["type"] == "keyValueList" || is_private(name, value) {
        return true;
    }
    let is_address_with_path = |text: &str| text.contains("://") && has_private_part(text, true);
    area == "notification" && value.as_str().is_some_and(is_address_with_path)
}

/// What an item is called. A release profile can be without a name; those are counted in the order of their content.
fn identities(area: &str, items: &[Item]) -> Vec<String> {
    if is_single(area) {
        return items.iter().map(|_| area.to_owned()).collect();
    }
    let key = match area {
        "tag" => "label",
        "rootfolder" => "path",
        "qualitydefinition" => "quality",
        "delayprofile" => "order",
        _ => "name",
    };
    let name = |item: &Item| match item.get(key) {
        Some(Value::String(name)) => name.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    };
    let content = |item: &Item| Value::Object(item.clone()).to_string();
    let mut unnamed: Vec<String> = items
        .iter()
        .filter(|item| name(item).is_empty())
        .map(content)
        .collect();
    unnamed.sort();
    let mut taken = vec![false; unnamed.len()];
    items
        .iter()
        .map(|item| {
            let name = name(item);
            if !name.is_empty() {
                return name;
            }
            let content = content(item);
            let place =
                (0..unnamed.len()).find(|place| !taken[*place] && unnamed[*place] == content);
            let place = place.unwrap_or_default();
            if let Some(taken) = taken.get_mut(place) {
                *taken = true;
            }
            format!("unnamed {}", place + 1)
        })
        .collect()
}

fn is_unnamed(item: &Item) -> bool {
    let name = item.get("name").and_then(Value::as_str);
    name.is_none_or(str::is_empty)
}

/// Gives each release profile of a file that has no name the identity of its counterpart in the app: the one with the
/// same content, or the only one that is left when one is left on each side. The result has the identities of those
/// that could be more than one profile of the app. mediactl does not guess, because it would overwrite the wrong one.
fn match_unnamed(
    identities: &mut [String],
    items: &[Item],
    live: &[Entry<'_>],
) -> BTreeSet<String> {
    let in_app = || live.iter().filter(|entry| is_unnamed(entry.live));
    let is_same = |item: &Item, entry: &Entry<'_>| {
        compare(item, &entry.shown)
            .is_ok_and(|found| found.changed.is_empty() && found.missing_secrets.is_empty())
    };
    let mut left: Vec<&Entry<'_>> = in_app().collect();
    let mut open = Vec::new();
    for (identity, item) in identities.iter_mut().zip(items) {
        if !is_unnamed(item) {
            continue;
        }
        let fitting: Vec<usize> = (0..left.len())
            .filter(|place| is_same(item, left[*place]))
            .collect();
        // Copies of one profile in the app are the same for the file. Others that fit are not: the item can leave out
        // what makes them differ.
        let is_clear = |first: usize| {
            fitting
                .iter()
                .all(|place| left[*place].shown == left[first].shown)
        };
        match fitting.first() {
            Some(first) if is_clear(*first) => {
                identity.clone_from(&left.remove(*first).identity);
            }
            _ => open.push((identity, item)),
        }
    }
    if let ([(identity, item)], [entry]) = (open.as_mut_slice(), left.as_slice()) {
        // It can also mean a profile that another one of the file was matched with.
        if !in_app().any(|entry| is_same(item, entry)) {
            identity.clone_from(&entry.identity);
            return BTreeSet::new();
        }
    }
    let mut ambiguous = BTreeSet::new();
    for (number, (identity, _)) in (in_app().count() + 1..).zip(open) {
        *identity = format!("unnamed {number}");
        if !left.is_empty() {
            ambiguous.insert(identity.clone());
        }
    }
    ambiguous
}

/// A release profile that could be more than one of the app. A wrong type in it is still a mistake in the file.
fn skipped_unnamed(area: &str, identity: &str, item: &Item, live: &[Entry<'_>]) -> Result<Change> {
    for entry in live.iter().filter(|entry| is_unnamed(entry.live)) {
        compare(item, &entry.shown).map_err(|problem| bad_file(area, &problem))?;
    }
    let mut change = Change::new(area, identity, Action::Skip).skipped(Reason::Ambiguous);
    change.warn(
        "It has no name, and it could be more than one profile of the app. Give the profile a name in the app, and the same name in the file",
    );
    Ok(change)
}

fn is_address(name: &str, before: &Value, after: &Value) -> bool {
    let lower = name.to_ascii_lowercase();
    // `ports` would also match `imported`.
    lower == "port"
        || name.ends_with("Port")
        || ADDRESS_NAMES.iter().any(|word| lower.contains(word))
        || [before, after].into_iter().any(looks_like_address)
}

fn looks_like_address(value: &Value) -> bool {
    value.as_str().is_some_and(|text| {
        let host = text.split([':', '/']).next().unwrap_or_default();
        let is_host = host.contains('.')
            && host.split('.').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            });
        text.contains("://") || is_host
    })
}

/// An item of a file, checked for its form.
fn checked(area: &str, item: &Item) -> Result<Item> {
    let mut item = item.clone();
    let wrong = |problem: &str| bad_file(area, problem);
    match area {
        "tag" => {
            // The app keeps labels in lower case.
            let label = text(area, &item, "label")?.to_lowercase();
            item.insert("label".into(), label.into());
        }
        "rootfolder" => {
            text(area, &item, "path")?;
        }
        "qualitydefinition" => {
            text(area, &item, "quality")?;
        }
        "delayprofile" => {}
        "releaseprofile" => {
            if !item
                .get("name")
                .is_none_or(|name| name.is_string() || name.is_null())
            {
                return Err(wrong("name must be a text"));
            }
        }
        _ => {
            text(area, &item, "name")?;
        }
    }
    if CONNECTIONS.contains(&area) {
        text(area, &item, "implementation")?;
        check_kind(&item).map_err(|problem| wrong(&problem))?;
        let is_value = |value: &Value| {
            let is_scalar = |value: &Value| !value.is_array() && !value.is_object();
            is_scalar(value)
                || is_marker(value)
                || value
                    .as_array()
                    .is_some_and(|items| items.iter().all(is_scalar))
        };
        let fields = item.get("fields").and_then(Value::as_object);
        if !fields.is_some_and(|fields| fields.values().all(is_value)) {
            return Err(wrong("fields must be an object of names and simple values"));
        }
    }
    for (key, _) in REFERENCES {
        if !item
            .get(key)
            .is_none_or(|name| name.is_string() || name.is_null())
        {
            return Err(wrong(&format!("{key} must be a name")));
        }
    }
    if let Some(tags) = item.get_mut("tags") {
        let labels = tags.as_array().and_then(|tags| {
            tags.iter()
                .map(|tag| Some(tag.as_str()?.to_lowercase()))
                .collect::<Option<BTreeSet<_>>>()
        });
        *tags = labels
            .ok_or_else(|| wrong("tags must be a list of labels"))?
            .into_iter()
            .collect();
    }
    Ok(item)
}

/// The names that say what kind of connection it is.
const KIND_NAMES: [&str; 2] = ["implementation", "configContract"];

/// The app may ignore the case of a key, and case and invisible characters in a kind. Then a file could name a kind that
/// runs a program without mediactl noticing, so only the plain spelling counts.
fn check_kind(item: &Item) -> std::result::Result<(), String> {
    for name in KIND_NAMES {
        let other = |key: &&String| *key != name && key.eq_ignore_ascii_case(name);
        if item.keys().any(|key| other(&key)) {
            return Err(format!("{name} has another spelling"));
        }
        let is_plain = |value: &Value| {
            value.is_null()
                || value
                    .as_str()
                    .is_some_and(|text| text.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        };
        if !item.get(name).is_none_or(is_plain) {
            return Err(format!("{name} can have only letters and digits"));
        }
    }
    Ok(())
}

/// The order in a file has to be 1, 2, 3, because the app numbers new profiles itself.
fn check_orders(items: &[Item]) -> Result<()> {
    let mut orders: Vec<u64> = Vec::new();
    for item in items {
        match item.get("order") {
            Some(Value::String(text)) if text == "default" => {}
            Some(Value::Number(number)) if number.is_u64() => orders.extend(number.as_u64()),
            _ => {
                return Err(bad_file(
                    "delayprofile",
                    "order must be a number or \"default\"",
                ));
            }
        }
    }
    orders.sort_unstable();
    if orders.iter().zip(1..).any(|(order, place)| *order != place) {
        return Err(bad_file(
            "delayprofile",
            "the orders must be 1, 2, 3 and so on",
        ));
    }
    Ok(())
}

/// The items of each area that is a list, checked for everything that shows without the app.
fn checked_lists(files: &Files) -> Result<BTreeMap<&'static str, Vec<Item>>> {
    let mut lists = BTreeMap::new();
    for area in AREAS.iter().filter(|area| !is_single(area)) {
        let Some(content) = files.get(*area) else {
            continue;
        };
        let items = objects(area, content)?.into_iter();
        let items: Vec<Item> = items
            .map(|item| checked(area, item))
            .collect::<Result<_>>()?;
        if let Some(name) = repeated(identities(area, &items).iter().map(String::as_str)) {
            return Err(bad_file(area, &format!("{name} is there twice")));
        }
        match *area {
            "delayprofile" => check_orders(&items)?,
            "qualityprofile" => items.iter().try_for_each(arr_profile::check)?,
            _ => {}
        }
        lists.insert(*area, items);
    }
    Ok(lists)
}

pub fn check(files: &Files) -> Result<()> {
    for (area, content) in files.iter().filter(|(area, _)| is_single(area)) {
        object(area, content)?;
    }
    checked_lists(files).map(drop)
}

/// Finds each name that an item uses, in the app or in the files.
struct Names<'p> {
    live: &'p ArrLive,
    files: &'p BTreeMap<&'static str, Vec<Item>>,
}

impl Names<'_> {
    fn all(&self, area: &str) -> Vec<String> {
        let key = if area == "tag" { "label" } else { "name" };
        let in_files = self.files.get(area).into_iter().flatten();
        let in_files = in_files.filter_map(|item| Some(item.get(key)?.as_str()?.to_owned()));
        let mut names: Vec<String> = self
            .live
            .ids(area)
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.extend(in_files);
        names
    }

    fn check(&self, area: &str, item: &Item, identity: &str) -> Result<()> {
        let missing = |target: &str, name: &str| {
            Error::new(
                ErrorKind::NotFound,
                format!(
                    "{area} {identity} uses the {target} {name}, and it is not in the app or in the files"
                ),
            )
        };
        let tags = self.all("tag");
        for tag in item
            .get("tags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !tags.iter().any(|known| known == tag) {
                return Err(missing("tag", tag));
            }
        }
        for (key, target) in REFERENCES {
            match item.get(key) {
                Some(Value::String(name)) if !self.all(target).contains(name) => {
                    return Err(missing(target, name));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl ArrLive {
    pub fn export(&self) -> Result<Exported> {
        let mut warnings = BTreeSet::new();
        let mut files = Files::new();
        for area in AREAS {
            let mut shown = self
                .entries(area, &mut warnings)?
                .into_iter()
                .map(|entry| Value::Object(entry.shown));
            let content = if is_single(area) {
                shown.next().unwrap_or_default()
            } else {
                shown.collect()
            };
            files.insert((*area).to_owned(), content);
        }
        Ok(Exported {
            files,
            warnings: warnings.into_iter().collect(),
        })
    }

    pub fn plan(&self, runtime: &Runtime, files: &Files) -> Result<Plan> {
        let checked_files = checked_lists(files)?;
        let names = Names {
            live: self,
            files: &checked_files,
        };
        let mut plan = Plan::default();
        for area in AREAS {
            if is_single(area) {
                if let Some(content) = files.get(*area) {
                    self.plan_single(area, object(area, content)?, &mut plan)?;
                }
                continue;
            }
            let Some(items) = checked_files.get(area) else {
                continue;
            };
            let mut identities = identities(area, items);
            let live = self.entries(area, &mut BTreeSet::new())?;
            let ambiguous = if *area == "releaseprofile" {
                match_unnamed(&mut identities, items, &live)
            } else {
                BTreeSet::new()
            };
            let in_files: Vec<&str> = identities.iter().map(String::as_str).collect();
            let in_app = live.iter().map(|entry| entry.identity.as_str());
            plan.warnings.extend(only_in_app(area, in_app, &in_files));
            let mut pairs: Vec<(&String, &Item)> = identities.iter().zip(items).collect();
            if *area == "delayprofile" {
                // The app appends a new one, so they are made in their order.
                pairs.sort_by_key(|(_, item)| item.get("order").and_then(Value::as_u64));
            }
            for (identity, item) in pairs {
                names.check(area, item, identity)?;
                if ambiguous.contains(identity) {
                    plan.changes
                        .push(skipped_unnamed(area, identity, item, &live)?);
                    continue;
                }
                let now = live.iter().find(|entry| entry.identity == *identity);
                let change = self.plan_item(
                    runtime,
                    area,
                    identity,
                    item,
                    now,
                    &names,
                    &mut plan.warnings,
                )?;
                plan.changes.extend(change);
            }
        }
        Ok(plan)
    }

    fn plan_single(&self, area: &str, file: &Item, plan: &mut Plan) -> Result<()> {
        let live = self.entries(area, &mut BTreeSet::new())?;
        let Some(now) = live.first() else {
            return Ok(());
        };
        let found = compare(file, &now.shown).map_err(|problem| bad_file(area, &problem))?;
        plan.warnings.extend(unknown_settings(area, &found.unknown));
        if !found.missing_secrets.is_empty() {
            let mut change = Change::new(area, area, Action::Skip).skipped(Reason::SecretNeeded);
            change.fields = found.missing_secrets;
            plan.changes.push(change);
        }
        plan.changes
            .extend(split_programs(area, area, found.changed));
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "each is a different part of one comparison"
    )]
    fn plan_item(
        &self,
        runtime: &Runtime,
        area: &str,
        identity: &str,
        file: &Item,
        now: Option<&Entry<'_>>,
        names: &Names<'_>,
        warnings: &mut Vec<String>,
    ) -> Result<Option<Change>> {
        let mut file = file.clone();
        if area == "qualityprofile" {
            let formats = names.all("customformat");
            let formats: Vec<&str> = formats.iter().map(String::as_str).collect();
            file = arr_profile::completed(
                &file,
                now.map(|now| &now.shown),
                &self.qualities(),
                &formats,
            )?;
        }
        let is_program = is_program(&file) || now.is_some_and(|now| is_program(now.live));
        let Some(now) = now else {
            // A size belongs to a quality of the app, and the last delay profile always exists.
            if area == "qualitydefinition" || (area == "delayprofile" && identity == "default") {
                return Ok(Some(
                    Change::new(area, identity, Action::Skip).skipped(Reason::UnknownItem),
                ));
            }
            let mut change = Change::create(area, identity, file);
            change.runs_program = is_program;
            return Self::with_secrets(runtime, change, None).map(Some);
        };
        if file
            .get("implementation")
            .is_some_and(|kind| now.shown.get("implementation") != Some(kind))
        {
            return Ok(Some(
                Change::new(area, identity, Action::Skip).skipped(Reason::DifferentType),
            ));
        }
        let fields = file.remove("fields");
        let mut live = now.shown.clone();
        let live_fields = live.remove("fields");
        let place = format!("{area} {identity}");
        let bad = |problem: String| bad_file(area, &format!("{identity}: {problem}"));
        let mut found = compare(&file, &live).map_err(bad)?;
        warnings.extend(unknown_settings(&place, &found.unknown));
        let mut in_fields = Difference::default();
        if let (Some(Value::Object(fields)), Some(Value::Object(live_fields))) =
            (&fields, &live_fields)
        {
            in_fields = compare(fields, live_fields).map_err(bad)?;
            warnings.extend(unknown_settings(&place, &in_fields.unknown));
        }
        if found.changed.is_empty()
            && in_fields.changed.is_empty()
            && in_fields.missing_secrets.is_empty()
        {
            return Ok(None);
        }
        let changed_fields: Vec<String> = in_fields
            .changed
            .keys()
            .chain(&in_fields.missing_secrets)
            .cloned()
            .collect();
        if !changed_fields.is_empty() {
            for name in in_fields.missing_secrets {
                in_fields.changed.insert(name, marker());
            }
            found
                .changed
                .insert("fields".into(), Value::Object(in_fields.changed));
        }
        let mut change = Change::update(area, identity, found.changed);
        change.fields.retain(|name| name != "fields");
        change.fields.extend(changed_fields);
        change.runs_program = is_program;
        change.id = now.live.get("id").cloned();
        Self::with_secrets(runtime, change, Some(now)).map(Some)
    }

    /// Decides for each secret of the item where it comes from. When the address changes, the secret that the app has
    /// belongs to the old one, so the item is treated like a new one.
    fn with_secrets(
        runtime: &Runtime,
        mut change: Change,
        now: Option<&Entry<'_>>,
    ) -> Result<Change> {
        if let Some(specifications) = change
            .wanted
            .get("specifications")
            .filter(|value| holds_marker(value))
        {
            let is_known =
                now.is_some_and(|now| restored_specifications(specifications, now).is_some());
            return Ok(if is_known {
                change
            } else {
                change.skipped(Reason::SecretNeeded)
            });
        }
        let changed = match change.wanted.get("fields") {
            Some(Value::Object(fields)) => fields.clone(),
            _ => return Ok(change),
        };
        let empty = Item::new();
        let before = now
            .and_then(|now| now.shown.get("fields")?.as_object())
            .unwrap_or(&empty);
        let mut all = before.clone();
        all.extend(changed.clone());
        let is_moved = now.is_some()
            && changed.iter().any(|(name, value)| {
                is_address(name, before.get(name).unwrap_or(&Value::Null), value)
            });
        let needed: Vec<&String> = all
            .iter()
            .filter(|(name, value)| is_marker(value) && (is_moved || changed.contains_key(*name)))
            .map(|(name, _)| name)
            .collect();
        let implementation = change
            .wanted
            .get("implementation")
            .or_else(|| now?.shown.get("implementation"));
        let implementation = implementation
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let mut missing = Vec::new();
        for name in needed {
            match super::fill::fill(runtime, &change.area, &implementation, &all, name)? {
                Some(filled) => {
                    change
                        .warnings
                        .push(format!("{name} is filled from {}", filled.from));
                    change.fill.push((name.clone(), filled.secret));
                }
                None => missing.push(name.as_str()),
            }
        }
        if missing.is_empty() {
            if is_moved && !change.fill.is_empty() {
                change.warn(
                    "The address changes. The secret of the old address is not sent to the new one",
                );
            }
            return Ok(change);
        }
        let text = if is_moved {
            format!(
                "The address changes, and the app's {} belongs to the old one. Change it in the app",
                missing.join(", ")
            )
        } else {
            format!(
                "Nothing gives {}. Add the item in the app",
                missing.join(", ")
            )
        };
        change.warn(text);
        change.fill.clear();
        Ok(change.skipped(Reason::SecretNeeded))
    }

    /// The body of the request, with IDs in place of names. `Err` when an item that it names was not made.
    fn body(&self, change: &Change) -> Result<Item> {
        let area = change.area.as_str();
        let entries = self.entries(area, &mut BTreeSet::new())?;
        let now = entries
            .iter()
            .find(|entry| match &change.id {
                Some(id) => entry.live.get("id") == Some(id),
                None => entry.identity == change.item,
            })
            .filter(|_| change.action == Action::Update);
        let stale = || {
            Error::internal(format!(
                "The plan for {area} {} does not fit the app",
                change.item
            ))
        };
        if change.action == Action::Update && now.is_none() {
            return Err(stale());
        }
        if area == "qualityprofile" {
            let live = now.map(|now| now.live);
            let formats = self.ids("customformat");
            for format in change
                .wanted
                .get("formatItems")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                self.id_of("customformat", format["name"].as_str().unwrap_or_default())?;
            }
            return arr_profile::to_app(&change.wanted, live, &self.qualities(), &formats)
                .ok_or_else(stale);
        }
        let mut body = now.map(|now| now.live.clone()).unwrap_or_default();
        for (key, value) in &change.wanted {
            let value = match key.as_str() {
                "tags" => {
                    let labels = value
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str);
                    labels
                        .map(|label| self.id_of("tag", label))
                        .collect::<Result<Vec<_>>>()?
                        .into()
                }
                "fields" => app_fields(value, &change.fill, body.get("fields")),
                "specifications" => {
                    let value = match now {
                        Some(now) => restored_specifications(value, now).ok_or_else(stale)?,
                        None => value.clone(),
                    };
                    value
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(app_specification)
                        .collect()
                }
                // These two only identify the item, and the app has its own value.
                "quality" if area == "qualitydefinition" => continue,
                "order" if area == "delayprofile" && now.is_some() => continue,
                _ => match REFERENCES.iter().find(|(reference, _)| reference == key) {
                    Some((_, target)) => match value.as_str() {
                        Some(name) => self.id_of(target, name)?.into(),
                        None => json!(0),
                    },
                    None => value.clone(),
                },
            };
            body.insert(key.clone(), value);
        }
        Ok(body)
    }
}

/// A connection of the kind that runs a program on the app's host.
fn is_program(item: &Item) -> bool {
    let kinds = KIND_NAMES
        .iter()
        .filter_map(|name| item.get(*name)?.as_str());
    kinds.into_iter().any(super::runs_program)
}

/// The specifications of a file with the app's own secrets in place of the markers.
fn restored_specifications(wanted: &Value, now: &Entry<'_>) -> Option<Value> {
    let plain: Value = now
        .live
        .get("specifications")?
        .as_array()?
        .iter()
        .map(|specification| {
            let mut part = specification.as_object().cloned().unwrap_or_default();
            part.retain(|key, _| !is_noise(key));
            let fields: Item = part
                .get("fields")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|field| {
                    Some((field["name"].as_str()?.to_owned(), field["value"].clone()))
                })
                .collect();
            part.insert("fields".into(), Value::Object(fields));
            Value::Object(part)
        })
        .collect();
    restored(wanted, now.shown.get("specifications")?, &plain)
}

fn app_specification(part: &Value) -> Value {
    let mut part = part.clone();
    part["fields"] = app_fields(&part["fields"], &[], None);
    part
}

/// The `fields` of the app. Over `live`, only what changes is touched, so a masked value goes back exactly as it came.
fn app_fields(
    wanted: &Value,
    fill: &[(String, crate::core::secret::Secret)],
    live: Option<&Value>,
) -> Value {
    let filled = |name: &str| {
        fill.iter()
            .find(|(field, _)| field == name)
            .map(|(_, secret)| Value::from(secret.expose()))
    };
    let set = |field: &mut Value, value: Option<Value>| {
        // The app leaves out a value that is null, and reads it in the same way.
        if let (Some(fields), Some(value)) = (field.as_object_mut(), value) {
            if value.is_null() {
                fields.remove("value");
            } else {
                fields.insert("value".into(), value);
            }
        }
    };
    let Some(live) = live.and_then(Value::as_array) else {
        let fields = wanted
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, value)| {
                let mut field = json!({ "name": name });
                set(&mut field, filled(name).or_else(|| Some(value.clone())));
                field
            });
        return fields.collect();
    };
    let mut fields = live.clone();
    for field in &mut fields {
        let name = field["name"].as_str().unwrap_or_default().to_owned();
        let new = wanted.get(&name).filter(|value| !is_marker(value)).cloned();
        set(field, filled(&name).or(new));
    }
    fields.into()
}

/// Whether the app would connect to the target of the item, and so test it.
fn is_enabled(body: &Item) -> bool {
    body.iter()
        .any(|(key, value)| is_switch(key) && value.as_bool() == Some(true))
}

/// A connection for notices has no switch of its own. It is off when it reacts to nothing.
fn is_switch(key: &str) -> bool {
    let reacts = key
        .strip_prefix("on")
        .is_some_and(|rest| rest.starts_with(|first: char| first.is_ascii_uppercase()));
    reacts
        || matches!(
            key,
            "enable" | "enableRss" | "enableAutomaticSearch" | "enableInteractiveSearch"
        )
}

fn disabled(body: &Item) -> Item {
    let off = |(key, value): (&String, &Value)| {
        let value = if is_switch(key) && value.is_boolean() {
            false.into()
        } else {
            value.clone()
        };
        (key.clone(), value)
    };
    body.iter().map(off).collect()
}

enum Saved {
    Item(Item),
    /// The app's own words. `is_warning`: it saves the item when it is asked to do so anyway.
    Refused {
        words: String,
        is_warning: bool,
    },
}

impl ArrSettings {
    fn save(&self, change: &Change, body: &Item, force: bool) -> Result<Saved> {
        let area = &change.area;
        let path = path_of(area);
        let (method, path) = match (change.action, body.get("id")) {
            (Action::Update, Some(id)) => (Method::PUT, format!("{path}/{id}")),
            _ => (Method::POST, path),
        };
        let mut request = self
            .client
            .write(method, &path)
            .json_body(body)
            .state_command(STATE_COMMAND)
            .accept_status(&[400]);
        if CONNECTIONS.contains(&area.as_str()) {
            request = request.timeout(SAVE_TIMEOUT);
        }
        if force {
            request = request.query("forceSave", true);
        }
        let answer = request.send()?;
        if answer.status != 400 {
            // An empty answer is a success too.
            return Ok(Saved::Item(answer.json().unwrap_or_else(|_| body.clone())));
        }
        let problems: Value = answer.json().unwrap_or_default();
        let list = problems.as_array().map_or(&[][..], Vec::as_slice);
        let mut words: Vec<&str> = list
            .iter()
            .filter_map(|item| item["errorMessage"].as_str())
            .collect();
        words.extend(problems["message"].as_str());
        Ok(Saved::Refused {
            words: app_words(&words.join("; ")),
            is_warning: !list.is_empty() && list.iter().all(|item| item["isWarning"] == true),
        })
    }

    fn remember(&mut self, change: &Change, mut item: Item) {
        let area = AREAS.iter().find(|area| **area == change.area);
        let Some(items) = area.and_then(|area| self.live.0.get_mut(area)) else {
            return;
        };
        let id = item.get("id").cloned();
        match items
            .iter_mut()
            .find(|known| id.is_some() && known.get("id") == id.as_ref())
        {
            Some(known) => {
                // An answer can be shorter than the item.
                known.append(&mut item);
            }
            None => items.push(item),
        }
    }
}

impl Target for ArrSettings {
    fn export(&self) -> Result<Exported> {
        self.live.export()
    }

    fn plan(&self, runtime: &Runtime, files: &Files) -> Result<Plan> {
        self.live.plan(runtime, files)
    }

    fn send(&mut self, _runtime: &Runtime, change: &Change) -> Result<Sent> {
        let mut body = self.live.body(change)?;
        let refused =
            |words: &str| Error::new(ErrorKind::Rejected, format!("The app refused it: {words}"));
        let mut saved = self.save(change, &body, false)?;
        if let Saved::Refused {
            is_warning: true, ..
        } = saved
        {
            saved = self.save(change, &body, true)?;
        }
        let mut sent = Sent::Done;
        if let Saved::Refused { words, .. } = &saved {
            if !CONNECTIONS.contains(&change.area.as_str()) || !is_enabled(&body) {
                return Err(refused(words));
            }
            sent = Sent::Disabled(refused(words));
            body = disabled(&body);
            saved = self.save(change, &body, true)?;
        }
        match saved {
            Saved::Item(item) => {
                self.remember(change, item);
                Ok(sent)
            }
            Saved::Refused { words, .. } => Err(refused(&words)),
        }
    }
}
