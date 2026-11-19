//! Errors a front end must present specially. Everything else is `anyhow::Error`.
//!
//! These are returned wrapped in `anyhow::Error`; use [`find`] (or
//! `error.downcast_ref::<T>()`) to recover them.

use serde::Serialize;

use crate::scan::{Finding, ScanReport, Severity};
use crate::secrets;

/// A push/publish was stopped because secrets (HIGH or above) were found.
#[derive(Debug, Clone, Serialize)]
pub struct SecretsBlocked {
    /// All findings of the gate scan (blocking and warning-level).
    pub findings: Vec<Finding>,
    /// Number of findings at HIGH or above.
    pub blocking: usize,
    /// True when the secrets are in unpushed commits (history), false for staged files.
    pub in_history: bool,
}

impl SecretsBlocked {
    pub fn new(findings: Vec<Finding>, in_history: bool) -> Self {
        let blocking = findings
            .iter()
            .filter(|f| f.severity >= Severity::High)
            .count();
        Self {
            findings,
            blocking,
            in_history,
        }
    }
}

impl std::fmt::Display for SecretsBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.in_history {
            write!(
                f,
                "{} secret(s) found in commits about to be pushed. Deleting the file in a later commit does not remove it from history: \
                 rotate the credential, then rewrite the unpushed commits (git rebase -i <remote>/<branch>) before pushing.",
                self.blocking
            )
        } else {
            write!(
                f,
                "{} secret(s) found in staged files. Remove and rotate them. For a documented test fixture add '{}' on that line.",
                self.blocking,
                secrets::ALLOW_MARKER
            )
        }
    }
}

impl std::error::Error for SecretsBlocked {}

/// `gitpilot scan` (or the local CI security step) found issues at/above `fail_on`.
#[derive(Debug, Clone, Serialize)]
pub struct SecurityGateFailed {
    pub report: ScanReport,
}

impl std::fmt::Display for SecurityGateFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Security gate failed: findings at or above {}",
            self.report.fail_on.label()
        )
    }
}

impl std::error::Error for SecurityGateFailed {}

/// The user answered "no" to a confirmation.
#[derive(Debug, Clone, Serialize)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancelled: no changes published.")
    }
}

impl std::error::Error for Cancelled {}

/// A push would change `.github/workflows/*` but the active GitHub token lacks the
/// `workflow` scope (GitHub would reject the push after the commit was made).
#[derive(Debug, Clone, Serialize)]
pub struct MissingScope {
    pub scope: String,
    /// The active GitHub account.
    pub account: String,
}

impl std::fmt::Display for MissingScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "GitHub token of @{} is missing the '{}' scope, which GitHub requires to push .github/workflows/* files. \
             Fix: gitpilot auth refresh (runs: gh auth refresh -h github.com -s {}), or use Account -> Fix in the app.",
            self.account, self.scope, self.scope
        )
    }
}

impl std::error::Error for MissingScope {}

/// Find a typed error anywhere in an `anyhow` chain.
pub fn find<T: std::error::Error + Send + Sync + 'static>(error: &anyhow::Error) -> Option<&T> {
    error.chain().find_map(|cause| cause.downcast_ref::<T>())
}
