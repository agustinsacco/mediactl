//! Builds the address of a request. It never leaves the origin and the path of the service.

use std::borrow::Cow;

use url::Url;

use super::super::error::{Error, Result};

/// Percent-encodes text from outside, so that it is one segment of a path.
#[must_use]
pub fn segment(text: &str) -> String {
    text.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-_~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// Joins a path to the service address. The result is always below that address.
pub fn build_url(base: &Url, path: &str, query: &[(Cow<'static, str>, String)]) -> Result<Url> {
    let (path, raw_query) = match path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (path, None),
    };
    check_path(path)?;
    let prefix = base.path().trim_end_matches('/');
    let relative = path.trim_start_matches('/');
    let mut url = base.clone();
    // An empty path is the service address itself. A slash at the end would break an RPC address.
    if !relative.is_empty() || prefix.is_empty() {
        url.set_path(&format!("{prefix}/{relative}"));
    }
    url.set_query(raw_query.filter(|query| !query.is_empty()));
    if !query.is_empty() {
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(name, value)| (name.as_ref(), value)));
    }
    let is_below = url.path() == prefix || url.path().starts_with(&format!("{prefix}/"));
    if url.origin() != base.origin() || !is_below {
        return Err(outside());
    }
    Ok(url)
}

/// Refuses a path that names another server or a directory above, also in encoded form.
pub fn check_path(path: &str) -> Result<()> {
    // A scheme starts with a letter. Paths of Plex start with a colon, for example `:/prefs`.
    let has_scheme = path.starts_with(|first: char| first.is_ascii_alphabetic())
        && path
            .split(['/', '?'])
            .next()
            .is_some_and(|first| first.contains(':'));
    if has_scheme || path.starts_with("//") {
        return Err(outside());
    }
    // The app decodes the path too, so the decoded form counts. Twice, for a proxy that decodes it first.
    let mut decoded = path.as_bytes().to_vec();
    for _ in 0..3 {
        if decoded
            .iter()
            .any(|byte| *byte == b'\\' || byte.is_ascii_control())
        {
            return Err(outside());
        }
        if decoded
            .split(|byte| *byte == b'/')
            .any(|part| part == b"..")
        {
            return Err(outside());
        }
        decoded = percent_decode(&decoded);
    }
    Ok(())
}

fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    let digit = |byte: Option<&u8>| byte.and_then(|byte| char::from(*byte).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut position = 0;
    while position < bytes.len() {
        if bytes[position] == b'%'
            && let (Some(high), Some(low)) = (
                digit(bytes.get(position + 1)),
                digit(bytes.get(position + 2)),
            )
            && let Ok(byte) = u8::try_from(high * 16 + low)
        {
            out.push(byte);
            position += 3;
        } else {
            out.push(bytes[position]);
            position += 1;
        }
    }
    out
}

fn outside() -> Error {
    Error::usage("The path must stay below the address of the service")
        .with_hint("Example: mediactl api radarr system/status")
}

#[cfg(test)]
mod tests {
    use super::super::super::error::ErrorKind;
    use super::*;
    use proptest::prelude::*;

    fn joined(base: &str, path: &str) -> Result<String> {
        build_url(&Url::parse(base).unwrap(), path, &[]).map(|url| url.to_string())
    }

    #[test]
    fn a_path_is_below_the_address() {
        for (base, path, expected) in [
            (
                "http://h:1/radarr",
                "/api/v3/x?a=1&b=%20",
                "http://h:1/radarr/api/v3/x?a=1&b=%20",
            ),
            ("http://h:1/radarr", "api", "http://h:1/radarr/api"),
            (
                "http://h:9091/transmission/rpc",
                "",
                "http://h:9091/transmission/rpc",
            ),
            ("http://h:1", "", "http://h:1/"),
            ("http://h:1", "a b#c", "http://h:1/a%20b%23c"),
            (
                "http://h:1",
                "x?u=http://e/../y",
                "http://h:1/x?u=http://e/../y",
            ),
            ("http://[2001:db8::1]:1", "x", "http://[2001:db8::1]:1/x"),
            ("http://h:1", ":/prefs", "http://h:1/:/prefs"),
            (
                "http://h:1/plex",
                "/:/prefs?a=b:c",
                "http://h:1/plex/:/prefs?a=b:c",
            ),
            (
                "http://h:1",
                "://evil.example/x",
                "http://h:1/://evil.example/x",
            ),
        ] {
            assert_eq!(joined(base, path).unwrap(), expected);
        }
    }

    #[test]
    fn a_path_that_leaves_the_address_is_a_usage_error() {
        for path in [
            "http://evil.example/",
            "HTTP:evil",
            "//evil.example/x",
            "\\\\evil\\x",
            "/\\evil",
            "../../admin",
            "a/../../b",
            "%2e%2e/admin",
            ".%2E/admin",
            "%252e%252e/admin",
            "..%2fadmin",
            "a%5c..%5cb",
            ".\t./x",
            "x\n",
            "%0d%0aX: y",
        ] {
            assert_eq!(
                joined("http://h:1/radarr", path).unwrap_err().kind,
                ErrorKind::Usage,
                "{path}"
            );
        }
    }

    #[test]
    fn a_segment_is_one_segment() {
        assert_eq!(segment("a/b?c#d é"), "a%2Fb%3Fc%23d%20%C3%A9");
        assert!(joined("http://h", &segment("..")).is_err());
    }

    proptest! {
        #[test]
        fn no_path_leaves_the_origin(path in r"[a-z./\\%:?#@25eEfF \t]{0,24}", query in ".{0,10}") {
            for base in ["http://h:1/radarr", "https://h"] {
                let base = Url::parse(base).unwrap();
                if let Ok(url) = build_url(&base, &path, &[("q".into(), query.clone())]) {
                    prop_assert_eq!(url.origin(), base.origin());
                    prop_assert!(url.path().starts_with(base.path()), "{}", url);
                    prop_assert!(url.username().is_empty() && url.password().is_none());
                }
            }
        }
    }
}
