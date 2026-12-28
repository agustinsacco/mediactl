//! Every failure has a stable kind. The kind sets the exit code, so scripts and agents can branch on it.

use serde_json::{Value, json};

pub type Result<T> = std::result::Result<T, Error>;

/// The result is complete, and it reports problems. Not an error.
pub const EXIT_PROBLEMS_FOUND: u8 = 20;
/// `config diff` found something that `config apply` would change. Not an error.
pub const EXIT_CHANGES_PENDING: u8 = 21;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    Internal,
    Usage,
    NotConfigured,
    Auth,
    Unreachable,
    Timeout,
    NotFound,
    BadResponse,
    Conflict,
    InsecureConfig,
    InputRequired,
    Partial,
    Rejected,
    Tls,
    UnknownOutcome,
}

impl ErrorKind {
    pub const ALL: [Self; 15] = [
        Self::Internal,
        Self::Usage,
        Self::NotConfigured,
        Self::Auth,
        Self::Unreachable,
        Self::Timeout,
        Self::NotFound,
        Self::BadResponse,
        Self::Conflict,
        Self::InsecureConfig,
        Self::InputRequired,
        Self::Partial,
        Self::Rejected,
        Self::Tls,
        Self::UnknownOutcome,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Internal => "internal",
            Self::Usage => "usage",
            Self::NotConfigured => "not_configured",
            Self::Auth => "auth",
            Self::Unreachable => "unreachable",
            Self::Timeout => "timeout",
            Self::NotFound => "not_found",
            Self::BadResponse => "bad_response",
            Self::Conflict => "conflict",
            Self::InsecureConfig => "insecure_config",
            Self::InputRequired => "input_required",
            Self::Partial => "partial",
            Self::Rejected => "rejected",
            Self::Tls => "tls",
            Self::UnknownOutcome => "unknown_outcome",
        }
    }

    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Internal => 1,
            Self::Usage => 2,
            Self::NotConfigured => 3,
            Self::Auth => 4,
            Self::Unreachable => 5,
            Self::Timeout => 6,
            Self::NotFound => 7,
            Self::BadResponse => 8,
            Self::Conflict => 9,
            Self::InsecureConfig => 10,
            Self::InputRequired => 11,
            Self::Partial => 12,
            Self::Rejected => 13,
            Self::Tls => 14,
            Self::UnknownOutcome => 15,
        }
    }

    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(self, Self::Unreachable | Self::Timeout)
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Internal => "A bug in mediactl",
            Self::Usage => "Unknown command, bad flag or value",
            Self::NotConfigured => "No config, service or secret",
            Self::Auth => "The app rejected the credential, or a login page answered",
            Self::Unreachable => {
                "No connection, or the app is not available. Nothing that changes state was sent"
            }
            Self::Timeout => "No answer in time. Nothing that changes state was sent",
            Self::NotFound => "The app has no such item or path",
            Self::BadResponse => "The app answered with something unexpected",
            Self::Conflict => "Something different already exists",
            Self::InsecureConfig => {
                "Another user can change the config, or read a secret in it. The hint has the fix"
            }
            Self::InputRequired => "Input or a confirmation is needed, and nobody can answer",
            Self::Partial => {
                "Only some of the changes were made. stdout holds the result of each item"
            }
            Self::Rejected => {
                "The app refused the request as invalid. The message holds its own words"
            }
            Self::Tls => "The certificate is not trusted, or is for another name",
            Self::UnknownOutcome => {
                "A change was sent and no clear answer came. It may have happened. The hint names the command that shows the state"
            }
        }
    }
}

/// Never put a secret in `message` or `hint`. Both go through the redactor, but that is the second line of defense.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
    pub hint: Option<String>,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            hint: None,
        }
    }

    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, message)
    }

    pub fn not_configured(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotConfigured, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }

    /// The shape of `problem` in a result, and of `error` on stderr.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({ "kind": self.kind.as_str(), "message": self.message, "hint": self.hint })
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn exit_codes_are_unique_and_never_an_outcome() {
        let codes: HashSet<u8> = ErrorKind::ALL.iter().map(|kind| kind.exit_code()).collect();
        assert_eq!(codes.len(), ErrorKind::ALL.len());
        for outcome in [0, EXIT_PROBLEMS_FOUND, EXIT_CHANGES_PENDING] {
            assert!(!codes.contains(&outcome));
        }
    }

    #[test]
    fn only_failures_that_sent_no_change_can_be_retried() {
        let retryable: Vec<_> = ErrorKind::ALL
            .into_iter()
            .filter(|kind| kind.retryable())
            .collect();
        assert_eq!(retryable, [ErrorKind::Unreachable, ErrorKind::Timeout]);
    }

    #[test]
    fn a_missing_hint_is_null_and_not_absent() {
        let value = Error::usage("x").to_value();
        assert_eq!(
            value,
            json!({"kind": "usage", "message": "x", "hint": null})
        );
    }
}
