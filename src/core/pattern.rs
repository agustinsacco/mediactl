//! The regular expressions that are written in the code.

use regex::Regex;

/// Compiles a pattern that is a constant, so a test that uses it proves that this never fails.
///
/// # Panics
///
/// When the pattern is not valid.
#[must_use]
pub fn constant(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a constant pattern compiles")
}
