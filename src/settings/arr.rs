//! The settings of Radarr and Sonarr. In a file, other items are named and never numbered, and the `fields` of a
//! connection are an object of name and value.

mod check;
mod identity;
mod write;

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

pub use self::check::check;
use self::check::{KIND_NAMES, Names, checked_lists};
use self::identity::{identities, match_unnamed, skipped_unnamed};
use self::write::restored_specifications;
use super::value::{
    Difference, compare, has_private_part, hidden, holds_marker, is_empty, is_marker, is_private,
    marker, normal,
};
use super::{
    Action, Change, Exported, Files, Plan, Reason, arr_profile, bad_file, object, only_in_app,
    repeated, runs_program, split, unknown_settings,
};
use crate::adapters::adapter;
use crate::adapters::arr::ArrClient;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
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
        // The settings of its own login and its certificates are in none of the areas.
        plan.changes
            .extend(split(area, area, found.changed, runs_program, |_| false));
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
}

/// A connection of the kind that runs a program on the app's host.
fn is_program(item: &Item) -> bool {
    let kinds = KIND_NAMES
        .iter()
        .filter_map(|name| item.get(*name)?.as_str());
    kinds.into_iter().any(runs_program)
}
