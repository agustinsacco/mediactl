//! Turns a planned change into what the app takes, and saves it.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Value, json};

use super::super::value::{is_marker, restored};
use super::super::{
    Action, Change, Exported, Files, Plan, STATE_COMMAND, Sent, Target, arr_profile,
};
use super::{AREAS, ArrLive, ArrSettings, CONNECTIONS, Entry, Item, REFERENCES, is_noise, path_of};
use crate::adapters::arr::confirm;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::Method;
use crate::core::output::{app_words, without_links};
use crate::core::runtime::Runtime;

impl ArrLive {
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

/// The specifications of a file with the app's own secrets in place of the markers.
pub(super) fn restored_specifications(wanted: &Value, now: &Entry<'_>) -> Option<Value> {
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

/// The app connects to the target of the item before it answers, and waits up to 100 s for it.
const SAVE_TIMEOUT: Duration = Duration::from_mins(2);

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
            confirm(&answer)?;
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
            words: app_words(
                &without_links(&words.join("; "), self.client.redactor()),
                self.client.redactor(),
            ),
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
