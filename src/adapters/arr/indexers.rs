//! The indexers, and the test that the app runs for each of them.

use std::time::Duration;

use serde::Deserialize;

use super::ArrClient;
use crate::core::error::Result;
use crate::core::http::Method;
use crate::core::output::{app_words, without_links};
use crate::core::redact::Redactor;

/// The app asks every indexer before it answers.
const TEST_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Indexer {
    id: u32,
    name: String,
    protocol: Option<String>,
    #[serde(default)]
    enable_rss: bool,
    #[serde(default)]
    enable_automatic_search: bool,
    #[serde(default)]
    enable_interactive_search: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TestResult {
    id: u32,
    is_valid: bool,
    #[serde(default)]
    validation_failures: Vec<ValidationFailure>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidationFailure {
    error_message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TestedIndexer {
    pub id: u32,
    pub name: String,
    pub protocol: Option<String>,
    /// Used for at least one kind of search.
    pub enabled: bool,
    /// `None` when the app did not test it. It leaves out the disabled ones.
    pub passed: Option<bool>,
    /// Why it failed.
    pub message: Option<String>,
}

impl ArrClient {
    /// Lets the app test all indexers. A write, because the app keeps the result.
    pub fn test_indexers(&self) -> Result<Vec<TestedIndexer>> {
        let indexers: Vec<Indexer> = self.read("indexer").json()?;
        if indexers.is_empty() {
            return Ok(Vec::new());
        }
        // 400 is the answer when one of them fails. It has the same list.
        let results: Vec<TestResult> = self
            .write(Method::POST, "indexer/testall")
            .timeout(TEST_TIMEOUT)
            .accept_status(&[400])
            .state_command(format!("mediactl status --service {}", self.name()))
            .json()?;
        Ok(indexers
            .into_iter()
            .map(|indexer| {
                let result = results.iter().find(|result| result.id == indexer.id);
                TestedIndexer {
                    enabled: indexer.enable_rss
                        || indexer.enable_automatic_search
                        || indexer.enable_interactive_search,
                    passed: result.map(|result| result.is_valid),
                    message: result.and_then(|result| reason(result, self.redactor())),
                    id: indexer.id,
                    name: indexer.name,
                    protocol: indexer.protocol,
                }
            })
            .collect())
    }
}

fn reason(result: &TestResult, redactor: &Redactor) -> Option<String> {
    let words: Vec<&str> = result
        .validation_failures
        .iter()
        .filter_map(|failure| failure.error_message.as_deref())
        .collect();
    let words = app_words(&without_links(&words.join("; "), redactor), redactor);
    (!words.is_empty()).then_some(words)
}
