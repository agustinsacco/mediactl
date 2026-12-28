//! Which item of a file belongs to which item of the app.

use std::collections::BTreeSet;

use serde_json::Value;

use super::super::value::compare;
use super::super::{Action, Change, Reason, bad_file};
use super::{Entry, Item, is_single};
use crate::core::error::Result;

/// What an item is called. A release profile can be without a name; those are counted in the order of their content.
pub(super) fn identities(area: &str, items: &[Item]) -> Vec<String> {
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

pub(super) fn is_unnamed(item: &Item) -> bool {
    let name = item.get("name").and_then(Value::as_str);
    name.is_none_or(str::is_empty)
}

/// Gives each release profile of a file that has no name the identity of its counterpart in the app: the one with the
/// same content, or the only one that is left when one is left on each side. The result has the identities of those
/// that could be more than one profile of the app. mediactl does not guess, because it would overwrite the wrong one.
pub(super) fn match_unnamed(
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
pub(super) fn skipped_unnamed(
    area: &str,
    identity: &str,
    item: &Item,
    live: &[Entry<'_>],
) -> Result<Change> {
    for entry in live.iter().filter(|entry| is_unnamed(entry.live)) {
        compare(item, &entry.shown).map_err(|problem| bad_file(area, &problem))?;
    }
    let mut change = Change::new(area, identity, Action::Skip).skipped(Reason::Ambiguous);
    change.warn(
        "It has no name, and it could be more than one profile of the app. Give the profile a name in the app, and the same name in the file",
    );
    Ok(change)
}
