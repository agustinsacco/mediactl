//! Libraries and the items in them.

use serde::Deserialize;

use super::{PlexClient, container};
use crate::core::error::Result;
use crate::core::http::{Method, segment};

/// A film, an episode, a track or anything else that can be played.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Item {
    /// Gone when the item was deleted.
    pub rating_key: Option<String>,
    pub r#type: Option<String>,
    title: Option<String>,
    parent_index: Option<i64>,
    index: Option<i64>,
    grandparent_title: Option<String>,
    year: Option<i64>,
}

impl Item {
    /// `Show S01E02 Title`, `Artist - Track` or `Film (2020)`.
    #[must_use]
    pub fn full_title(&self) -> Option<String> {
        let title = self.title.as_deref();
        let Some(above) = self.grandparent_title.as_deref() else {
            let title = title?;
            return Some(match self.year {
                Some(year) => format!("{title} ({year})"),
                None => title.to_owned(),
            });
        };
        let title = title.unwrap_or_default();
        let full = match (self.r#type.as_deref(), self.parent_index, self.index) {
            (Some("episode"), Some(season), Some(episode)) => {
                format!("{above} S{season:02}E{episode:02} {title}")
            }
            _ => format!("{above} - {title}"),
        };
        Some(full.trim_end().to_owned())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Library {
    pub key: String,
    pub title: String,
}

#[derive(Deserialize)]
struct Libraries {
    #[serde(rename = "Directory", default)]
    items: Vec<Library>,
}

#[derive(Deserialize)]
struct Metadata {
    #[serde(rename = "Metadata", default)]
    items: Vec<Item>,
}

impl PlexClient {
    pub fn libraries(&self) -> Result<Vec<Library>> {
        Ok(container::<Libraries>(self.read("/library/sections"))?.items)
    }

    /// Starts a scan and does not wait for its end. A write, although Plex wants a GET.
    pub fn scan(&self, library: &Library) -> Result<()> {
        let path = format!("/library/sections/{}/refresh", segment(&library.key));
        self.write(Method::GET, &path)
            .state_command(format!(
                "mediactl api {} /library/sections",
                self.http.name()
            ))
            .send()?
            .reject_web_page("an empty answer")
    }

    pub fn item(&self, rating_key: &str) -> Result<Option<Item>> {
        let path = format!("/library/metadata/{}", segment(rating_key));
        let mut items = container::<Metadata>(self.read(&path))?.items;
        Ok((!items.is_empty()).then(|| items.swap_remove(0)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn a_title_says_which_episode_it_is() {
        let title = |item: Value| {
            serde_json::from_value::<Item>(item)
                .unwrap()
                .full_title()
                .unwrap_or_default()
        };
        for (item, expected) in [
            (
                json!({"type": "episode", "title": "Pilot", "grandparentTitle": "Show", "parentIndex": 1, "index": 2}),
                "Show S01E02 Pilot",
            ),
            (
                json!({"type": "episode", "grandparentTitle": "Show", "parentIndex": 10, "index": 110}),
                "Show S10E110",
            ),
            (
                json!({"type": "track", "title": "Song", "grandparentTitle": "Band", "index": 2}),
                "Band - Song",
            ),
            (
                json!({"type": "movie", "title": "Film", "year": 2020}),
                "Film (2020)",
            ),
            (json!({"type": "movie", "title": "Film"}), "Film"),
            (json!({}), ""),
        ] {
            assert_eq!(title(item), expected);
        }
    }
}
