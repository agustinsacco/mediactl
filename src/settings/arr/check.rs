//! What can be wrong in the files, found before an app is asked, and references to items that nobody has.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use super::super::value::is_marker;
use super::super::{Files, bad_file, object, objects, repeated, text};
use super::identity::identities;
use super::{AREAS, ArrLive, CONNECTIONS, Item, REFERENCES, arr_profile, is_single};
use crate::core::error::{Error, ErrorKind, Result};

/// An item of a file, checked for its form.
pub(super) fn checked(area: &str, item: &Item) -> Result<Item> {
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
pub(super) const KIND_NAMES: [&str; 2] = ["implementation", "configContract"];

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
pub(super) fn checked_lists(files: &Files) -> Result<BTreeMap<&'static str, Vec<Item>>> {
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
pub(super) struct Names<'p> {
    pub(super) live: &'p ArrLive,
    pub(super) files: &'p BTreeMap<&'static str, Vec<Item>>,
}

impl Names<'_> {
    pub(super) fn all(&self, area: &str) -> Vec<String> {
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

    pub(super) fn check(&self, area: &str, item: &Item, identity: &str) -> Result<()> {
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
