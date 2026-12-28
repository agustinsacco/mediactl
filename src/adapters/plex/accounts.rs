//! Who may use the server: the accounts that the server knows, and the shares that plex.tv knows.

use jiff::Timestamp;
use serde::Deserialize;

use super::{Identity, PlexClient, container};
use crate::core::app::Field;
use crate::core::config::Service;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::http::segment;
use crate::core::runtime::Runtime;
use crate::core::secret::Secret;

#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    pub id: i64,
    #[serde(default)]
    pub name: String,
}

#[derive(Deserialize)]
struct Accounts {
    #[serde(rename = "Account", default)]
    items: Vec<Account>,
}

/// Somebody that the owner shares libraries with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub user: String,
    /// The same number as `Account::id`. An invitation to an e-mail address has none.
    pub user_id: Option<i64>,
    pub invited_at: Option<Timestamp>,
    /// `None` while the invitation is pending.
    pub accepted_at: Option<Timestamp>,
}

impl PlexClient {
    pub fn accounts(&self) -> Result<Vec<Account>> {
        Ok(container::<Accounts>(self.read("/accounts"))?.items)
    }

    /// The number by which plex.tv knows this server.
    pub fn machine_id(&self) -> Result<String> {
        let identity: Identity = container(self.read("/identity"))?;
        identity.machine_identifier.ok_or_else(|| {
            Error::new(
                ErrorKind::BadResponse,
                format!("{} did not tell its machine identifier", self.http.name()),
            )
        })
    }
}

/// Asks plex.tv. This is the only request of mediactl that leaves the configured addresses, and it carries only the
/// token: `http_to` gives a client without the headers and the proxy of the service.
pub fn shares(runtime: &Runtime, service: &Service, machine_id: &str) -> Result<Vec<Share>> {
    let token = runtime.required_secret(service, Field::Token)?;
    let answer = runtime
        .http_to(service, &runtime.plex_tv)?
        .with_secret_header("X-Plex-Token", &token)?
        .read(format!(
            "/api/servers/{}/shared_servers",
            segment(machine_id)
        ))
        .secret_header("Accept", &Secret::visible("application/xml"))
        .send()?;
    parse_shares(&answer.text()).ok_or_else(|| {
        Error::new(
            ErrorKind::BadResponse,
            "plex.tv did not answer with a list of shares",
        )
    })
}

fn parse_shares(xml: &str) -> Option<Vec<Share>> {
    let document = roxmltree::Document::parse(xml).ok()?;
    let root = document.root_element();
    if !root.has_tag_name("MediaContainer") {
        return None;
    }
    let shares = root
        .children()
        .filter(|node| node.has_tag_name("SharedServer"));
    let shares = shares.map(|node| {
        // The element also has an access token of the guest. It is not read.
        let number = |name: &str| {
            node.attribute(name)
                .and_then(|text| text.parse::<i64>().ok())
        };
        let time = |name: &str| {
            let seconds = number(name).filter(|seconds| *seconds > 0)?;
            Timestamp::from_second(seconds).ok()
        };
        let name = ["username", "email"]
            .iter()
            .find_map(|name| node.attribute(*name).filter(|text| !text.is_empty()));
        Share {
            user: name.unwrap_or_default().to_owned(),
            user_id: number("userID").filter(|id| *id > 0),
            invited_at: time("invitedAt"),
            accepted_at: time("acceptedAt"),
        }
    });
    Some(shares.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_is_accepted_or_pending() {
        let shares = parse_shares(
            r#"<?xml version="1.0"?><MediaContainer friendlyName="x">
<SharedServer id="1" username="Ann &amp; Co" email="a@example.com" userID="7" accessToken="t" acceptedAt="1700000000" invitedAt="1690000000"><Section id="1"/></SharedServer>
<SharedServer id="2" username="" email="b@example.com" userID="" acceptedAt="0" invitedAt="1690000000"/>
</MediaContainer>"#,
        )
        .unwrap();
        assert_eq!(
            shares[0],
            Share {
                user: "Ann & Co".to_owned(),
                user_id: Some(7),
                invited_at: Timestamp::from_second(1_690_000_000).ok(),
                accepted_at: Timestamp::from_second(1_700_000_000).ok(),
            }
        );
        assert_eq!(shares[1].user, "b@example.com");
        assert_eq!((shares[1].user_id, shares[1].accepted_at), (None, None));
        assert_eq!(parse_shares("<MediaContainer/>"), Some(Vec::new()));
        for other in ["", "{}", "<html/>", "<MediaContainer>"] {
            assert_eq!(parse_shares(other), None, "{other}");
        }
    }
}
