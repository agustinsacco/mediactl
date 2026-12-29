//! What went wrong on the way to an app and back, as an error for the user.

use std::borrow::Cow;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use super::super::error::{Error, ErrorKind};
use super::Access;

pub(super) struct Failure {
    pub(super) error: Error,
    /// A read can be tried again.
    pub(super) is_transient: bool,
}

impl Failure {
    pub(super) fn fatal(error: Error) -> Self {
        Self {
            error,
            is_transient: false,
        }
    }
}

/// What a message about a failed request needs. A body can fail after its request is gone.
pub(super) struct FailureContext {
    pub(super) name: Arc<str>,
    pub(super) origin: String,
    pub(super) host: Option<String>,
    pub(super) access: Access,
    pub(super) timeout: Duration,
    pub(super) body_limit: u64,
    pub(super) state_command: Option<Cow<'static, str>>,
}

impl FailureContext {
    /// `sent`: bytes of the request left this machine, so a write may have happened.
    pub(super) fn failure(&self, error: &ureq::Error, sent: bool) -> Failure {
        let name = &self.name;
        if let ureq::Error::BodyExceedsLimit(_) = error {
            return Failure::fatal(Error::new(
                ErrorKind::BadResponse,
                format!(
                    "The answer of {name} is larger than {} MiB",
                    self.body_limit >> 20
                ),
            ));
        }
        if sent && self.access == Access::Write {
            let reason = match error {
                ureq::Error::Timeout(_) => format!("no answer within {}", self.shown_timeout()),
                _ => "the connection ended without an answer".to_owned(),
            };
            return Failure::fatal(self.unknown_outcome(&reason));
        }
        match error {
            ureq::Error::Timeout(_) => Failure::fatal(Error::new(
                ErrorKind::Timeout,
                format!(
                    "{name} did not answer within {} ({})",
                    self.shown_timeout(),
                    self.origin
                ),
            )),
            ureq::Error::Rustls(error) => Failure::fatal(self.tls_error(error)),
            ureq::Error::Io(error) => match tls_cause(error) {
                Some(cause) => Failure::fatal(self.tls_error(cause)),
                None => self.connection_failure(error),
            },
            ureq::Error::HostNotFound => Failure::fatal(self.unknown_host()),
            ureq::Error::ConnectProxyFailed(_) => Failure::fatal(Error::new(
                ErrorKind::Unreachable,
                format!("The proxy of {name} did not connect to it"),
            )),
            _ => Failure::fatal(Error::new(
                ErrorKind::BadResponse,
                format!("{name} did not answer with valid HTTP ({})", self.origin),
            )),
        }
    }

    pub(super) fn connection_failure(&self, error: &io::Error) -> Failure {
        let is_transient = matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof
        );
        // A failed lookup has no code of the operating system, and no kind that can be matched.
        if !is_transient && error.raw_os_error().is_none() {
            return Failure::fatal(self.unknown_host());
        }
        Failure {
            error: Error::new(
                ErrorKind::Unreachable,
                format!(
                    "Cannot connect to {} at {}: {}",
                    self.name,
                    self.origin,
                    error.kind()
                ),
            )
            .with_hint(
                "Check the url, and that the app is running and reachable from this machine.",
            ),
            is_transient,
        }
    }

    pub(super) fn unknown_host(&self) -> Error {
        Error::new(
            ErrorKind::Unreachable,
            format!("Cannot find the host of {} ({})", self.name, self.origin),
        )
        // The libc of the static Linux build asks only DNS servers. glibc and macOS can know .local names.
        .with_hint(host_hint(self.host.as_deref(), !cfg!(target_env = "musl")))
    }

    pub(super) fn tls_error(&self, error: &rustls::Error) -> Error {
        use rustls::CertificateError::{NotValidForName, NotValidForNameContext, UnknownIssuer};
        let problem = match error {
            rustls::Error::InvalidCertificate(NotValidForName | NotValidForNameContext { .. }) => {
                "is for another name"
            }
            rustls::Error::InvalidCertificate(UnknownIssuer) => "is not trusted",
            rustls::Error::InvalidCertificate(_) => "is not valid",
            _ => {
                return Error::new(
                    ErrorKind::BadResponse,
                    format!("{} did not answer with TLS ({})", self.name, self.origin),
                )
                .with_hint("If the app has no HTTPS on this port, use http:// in the url.");
            }
        };
        Error::new(
            ErrorKind::Tls,
            format!(
                "The certificate of {} {problem} ({})",
                self.name, self.origin
            ),
        )
        .with_hint("For a private certificate authority, set ca_file in the config.")
    }

    pub(super) fn unknown_outcome(&self, reason: &str) -> Error {
        Error::new(
            ErrorKind::UnknownOutcome,
            format!(
                "A change was sent to {}, but the result is not known: {reason}",
                self.name
            ),
        )
        .with_hint(self.state_command.as_ref().map_or_else(
            || format!("Look in {} before you try again.", self.name),
            |command| format!("Look before you try again: {command}"),
        ))
    }

    pub(super) fn shown_timeout(&self) -> String {
        format!("{} s", self.timeout.as_secs_f64())
    }
}

fn tls_cause(error: &io::Error) -> Option<&rustls::Error> {
    error.get_ref()?.downcast_ref()
}

fn host_hint(host: Option<&str>, can_find_local_names: bool) -> &'static str {
    let is_local_name = host.is_some_and(|host| {
        let host = host.strip_suffix('.').unwrap_or(host);
        host.rsplit_once('.')
            .is_some_and(|(_, last)| last.eq_ignore_ascii_case("local"))
    });
    if is_local_name && !can_find_local_names {
        "This build of mediactl can't look up .local names. Use the IP address in the url."
    } else {
        "Check the host name in the url, or use the IP address."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_build_that_cannot_look_up_local_names_says_so() {
        let plain = "Check the host name in the url, or use the IP address.";
        for (host, has_mdns, is_plain) in [
            ("plex.local", false, false),
            ("PLEX.LOCAL.", false, false),
            ("plex.local", true, true),
            ("plex.lan", false, true),
            ("local", false, true),
            ("plex.local.example.com", false, true),
        ] {
            let hint = host_hint(Some(host), has_mdns);
            assert_eq!(hint == plain, is_plain, "{host}: {hint}");
            assert!(hint.contains("IP address"));
        }
        assert_eq!(host_hint(None, false), plain);
    }
}
