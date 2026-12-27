//! A quality profile with names in place of IDs. The app wants every quality and every custom format in each profile, and
//! gives numbers of its own to the groups.

use serde_json::{Map, Value, json};

use super::bad_file;
use super::value::{normal, same};
use crate::core::error::{Error, ErrorKind, Result};

const AREA: &str = "qualityprofile";
/// The app numbers the groups from here. Lower numbers are qualities.
const FIRST_GROUP: i64 = 1000;

fn quality_name(item: &Value) -> Option<&str> {
    item["quality"]["name"].as_str()
}

fn members(item: &Value) -> &[Value] {
    item["items"].as_array().map_or(&[], Vec::as_slice)
}

/// Adds every quality of this profile that is not known yet.
pub fn add_qualities<'v>(profile: &'v Map<String, Value>, known: &mut Vec<&'v Value>) {
    let items = profile.get("items").and_then(Value::as_array);
    for item in items.into_iter().flatten() {
        for one in std::iter::once(item).chain(members(item)) {
            let is_new = quality_name(one)
                .is_some_and(|name| !known.iter().any(|quality| quality["name"] == name));
            if is_new {
                known.push(&one["quality"]);
            }
        }
    }
}

/// The form for a file.
pub fn to_file(profile: &Map<String, Value>) -> Map<String, Value> {
    let quality =
        |item: &Value| json!({ "quality": quality_name(item), "allowed": item["allowed"] });
    let entry = |item: &Value| {
        if quality_name(item).is_some() {
            return quality(item);
        }
        let below: Vec<Value> = members(item).iter().map(quality).collect();
        json!({ "group": item["name"], "allowed": item["allowed"], "items": below })
    };
    let mut shown = profile.clone();
    let items = shown.get("items").cloned().unwrap_or_default();
    let items = items.as_array().map_or(&[][..], Vec::as_slice);
    let cutoff = items
        .iter()
        .find(|item| {
            let id = if quality_name(item).is_some() {
                &item["quality"]["id"]
            } else {
                &item["id"]
            };
            profile.get("cutoff") == Some(id)
        })
        .and_then(|item| quality_name(item).or_else(|| item["name"].as_str()));
    let mut scores: Vec<(&str, &Value)> = profile
        .get("formatItems")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| Some((item["name"].as_str()?, &item["score"])))
        .collect();
    scores.sort_by_key(|(name, _)| *name);
    let scores: Vec<Value> = scores
        .iter()
        .map(|(name, score)| json!({ "name": name, "score": score }))
        .collect();
    shown.insert("cutoff".into(), cutoff.into());
    shown.insert("items".into(), items.iter().map(entry).collect());
    shown.insert("formatItems".into(), scores.into());
    shown
        .iter()
        .map(|(key, value)| (key.clone(), normal(value)))
        .collect()
}

fn bad(problem: &str) -> Error {
    bad_file(AREA, problem)
}

fn unresolved(kind: &str, name: &str, profile: &str) -> Error {
    Error::new(
        ErrorKind::NotFound,
        format!("The quality profile {profile} uses the {kind} {name}, and it does not exist"),
    )
}

/// The names of the qualities in one entry of a file. Checks its form.
fn names_of(entry: &Value) -> Result<Vec<&str>> {
    let quality = |entry: &Value| {
        entry["allowed"].is_boolean()
            && entry["quality"].is_string()
            && entry.get("items").is_none()
    };
    if quality(entry) {
        return Ok(entry["quality"].as_str().into_iter().collect());
    }
    let below = members(entry);
    let is_group = entry["group"].as_str().is_some_and(|name| !name.is_empty())
        && entry["allowed"].is_boolean()
        && !below.is_empty()
        && below.iter().all(quality);
    if !is_group {
        return Err(bad(
            "each entry of items needs allowed, and a quality or a group with items",
        ));
    }
    Ok(below
        .iter()
        .filter_map(|item| item["quality"].as_str())
        .collect())
}

/// The names of all qualities in a profile of a file, when it has `items`.
fn named_qualities(file: &Map<String, Value>) -> Result<Option<Vec<&str>>> {
    let Some(items) = file.get("items") else {
        return Ok(None);
    };
    let items = items
        .as_array()
        .ok_or_else(|| bad("items must be a list"))?;
    let mut named = Vec::new();
    for entry in items {
        named.extend(names_of(entry)?);
    }
    match super::repeated(named.iter().copied()) {
        Some(twice) => Err(bad(&format!("the quality {twice} is there twice"))),
        None => Ok(Some(named)),
    }
}

fn given_scores(file: &Map<String, Value>) -> Result<Vec<(&str, &Value)>> {
    let Some(given) = file.get("formatItems") else {
        return Ok(Vec::new());
    };
    let score = |item: &'_ Value| item["name"].is_string() && item["score"].is_i64();
    let given = given
        .as_array()
        .filter(|items| items.iter().all(score))
        .ok_or_else(|| {
            bad("formatItems must be a list, and each entry needs a name and a whole score")
        })?;
    let scores: Vec<(&str, &Value)> = given
        .iter()
        .filter_map(|item| Some((item["name"].as_str()?, &item["score"])))
        .collect();
    match super::repeated(scores.iter().map(|(format, _)| *format)) {
        Some(twice) => Err(bad(&format!("the custom format {twice} is there twice"))),
        None => Ok(scores),
    }
}

/// What shows without the app.
pub fn check(file: &Map<String, Value>) -> Result<()> {
    named_qualities(file)?;
    given_scores(file).map(drop)
}

/// Resolves the names in a profile of a file, and adds what it does not name but the app needs: qualities that are new
/// in this version are not allowed, and custom formats keep the score that they have.
pub fn completed(
    file: &Map<String, Value>,
    live: Option<&Map<String, Value>>,
    qualities: &[&Value],
    formats: &[&str],
) -> Result<Map<String, Value>> {
    let name = file.get("name").and_then(Value::as_str).unwrap_or_default();
    let mut wanted = file.clone();
    let known = |quality: &str| qualities.iter().any(|item| item["name"] == quality);
    if let Some(named) = named_qualities(file)? {
        if let Some(quality) = named.iter().find(|quality| !known(quality)) {
            return Err(unresolved("quality", quality, name));
        }
        let missing = qualities
            .iter()
            .filter(|quality| !named.iter().any(|name| quality["name"] == *name))
            .map(|quality| json!({ "quality": quality["name"], "allowed": false }));
        wanted.insert(
            "items".into(),
            missing
                .chain(members(&Value::Object(file.clone())).iter().cloned())
                .collect(),
        );
    } else if live.is_none() {
        return Err(bad(&format!("{name} has no items")));
    }
    if let Some(cutoff) = wanted.get("cutoff") {
        let items = wanted.get("items").or_else(|| live?.get("items"));
        let is_there = items.and_then(Value::as_array).is_some_and(|items| {
            items
                .iter()
                .any(|item| item["quality"] == *cutoff || item["group"] == *cutoff)
        });
        if !cutoff.is_string() || !is_there {
            return Err(unresolved(
                "cutoff",
                cutoff.as_str().unwrap_or("that is no text"),
                name,
            ));
        }
    }
    let before = live.and_then(|live| live.get("formatItems")?.as_array());
    let mut scores: Vec<(&str, Value)> = Vec::new();
    for (format, score) in given_scores(file)? {
        if !formats.contains(&format) {
            return Err(unresolved("custom format", format, name));
        }
        // The app gives a format that the profile does not have yet the score 0 by itself.
        let mut known = before.into_iter().flatten();
        if live.is_none() || *score != 0 || known.any(|item| item["name"] == format) {
            scores.push((format, score.clone()));
        }
    }
    for item in before.into_iter().flatten() {
        if let Some(format) = item["name"].as_str()
            && !scores.iter().any(|(name, _)| *name == format)
        {
            scores.push((format, item["score"].clone()));
        }
    }
    scores.sort_by_key(|(format, _)| *format);
    let scores = scores
        .iter()
        .map(|(name, score)| json!({ "name": name, "score": score }));
    wanted.insert("formatItems".into(), scores.collect());
    Ok(wanted)
}

/// The form for the app, over what it has now. `formats` are all custom formats with their IDs.
pub fn to_app(
    wanted: &Map<String, Value>,
    live: Option<&Map<String, Value>>,
    qualities: &[&Value],
    formats: &[(String, i64)],
) -> Option<Map<String, Value>> {
    let mut profile = live.cloned().unwrap_or_default();
    // A part that does not change is taken from the app, in the form for a file too.
    let mut all = live.map(to_file).unwrap_or_default();
    for (key, value) in wanted {
        all.insert(key.clone(), value.clone());
        profile.insert(key.clone(), value.clone());
    }
    let groups: Vec<(&str, i64)> = live
        .and_then(|live| live.get("items")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| Some((item["name"].as_str()?, item["id"].as_i64()?)))
        .collect();
    let mut next = groups
        .iter()
        .map(|(_, id)| id + 1)
        .max()
        .unwrap_or(FIRST_GROUP)
        .max(FIRST_GROUP);
    let quality = |entry: &Value| {
        let quality = qualities
            .iter()
            .find(|item| item["name"] == entry["quality"])?;
        Some(json!({ "quality": quality, "items": [], "allowed": entry["allowed"] }))
    };
    let mut items = Vec::new();
    let mut cutoff = None;
    for entry in all.get("items")?.as_array()? {
        let (item, id) = if let Some(name) = entry["group"].as_str() {
            let id = groups.iter().find(|(group, _)| *group == name).map_or_else(
                || {
                    next += 1;
                    next - 1
                },
                |(_, id)| *id,
            );
            let below = members(entry)
                .iter()
                .map(quality)
                .collect::<Option<Vec<_>>>()?;
            (
                json!({ "name": name, "items": below, "allowed": entry["allowed"], "id": id }),
                Value::from(id),
            )
        } else {
            let item = quality(entry)?;
            let id = item["quality"]["id"].clone();
            (item, id)
        };
        let name = entry.get("group").or_else(|| entry.get("quality"));
        if cutoff.is_none() && name == all.get("cutoff") {
            cutoff = Some(id);
        }
        items.push(item);
    }
    let scores = all.get("formatItems").and_then(Value::as_array);
    let score = |name: &str| {
        let mut items = scores.into_iter().flatten();
        items
            .find(|item| item["name"] == name)
            .map_or(json!(0), |item| item["score"].clone())
    };
    let scores: Vec<Value> = formats
        .iter()
        .map(|(name, id)| json!({ "format": id, "name": name, "score": score(name) }))
        .collect();
    profile.insert("items".into(), items.into());
    profile.insert("formatItems".into(), scores.into());
    // A profile without a cutoff in the file and in the app has nothing to resolve.
    if let Some(cutoff) = cutoff {
        profile.insert("cutoff".into(), cutoff);
    } else if !same(all.get("cutoff").unwrap_or(&Value::Null), &Value::Null) {
        return None;
    }
    Some(profile)
}
