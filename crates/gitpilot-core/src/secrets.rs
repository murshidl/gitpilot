//! Built-in secret detector.
//!
//! Always available (no external tools). It uses high-confidence patterns only, so it
//! complements gitleaks rather than replacing it. Matched values are always redacted.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use crate::scan::{Category, Finding, Severity};

/// Lines containing this marker are skipped (for documented test fixtures).
pub const ALLOW_MARKER: &str = "gitpilot:allow-secret";

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

struct Rule {
    id: &'static str,
    title: &'static str,
    severity: Severity,
    regex: Regex,
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let r = |id, title, severity, pattern: &str| Rule {
            id,
            title,
            severity,
            regex: Regex::new(pattern).expect("valid built-in secret pattern"),
        };
        vec![
            r(
                "private-key",
                "Private key block",
                Severity::Critical,
                r"-----BEGIN (?:RSA |EC |DSA |OPENSSH |PGP |ENCRYPTED )?PRIVATE KEY(?: BLOCK)?-----",
            ),
            r(
                "aws-access-key-id",
                "AWS access key ID",
                Severity::Critical,
                r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            ),
            r(
                "github-token",
                "GitHub token",
                Severity::Critical,
                r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,})\b",
            ),
            r(
                "gitlab-token",
                "GitLab personal access token",
                Severity::Critical,
                r"\bglpat-[A-Za-z0-9_\-]{20,}\b",
            ),
            r(
                "slack-token",
                "Slack token",
                Severity::High,
                r"\bxox[abposr]-[A-Za-z0-9-]{10,}\b",
            ),
            r(
                "slack-webhook",
                "Slack incoming webhook URL",
                Severity::High,
                r"https://hooks\.slack\.com/services/T[A-Za-z0-9]+/B[A-Za-z0-9]+/[A-Za-z0-9]+",
            ),
            r(
                "google-api-key",
                "Google API key",
                Severity::High,
                r"\bAIza[0-9A-Za-z_\-]{35}\b",
            ),
            r(
                "stripe-live-key",
                "Stripe live secret key",
                Severity::Critical,
                r"\b(?:sk|rk)_live_[0-9A-Za-z]{20,}\b",
            ),
            r(
                "openai-key",
                "OpenAI API key",
                Severity::Critical,
                r"\bsk-(?:proj|svcacct|admin)-[A-Za-z0-9_\-]{30,}\b",
            ),
            r(
                "anthropic-key",
                "Anthropic API key",
                Severity::Critical,
                r"\bsk-ant-[A-Za-z0-9_\-]{30,}\b",
            ),
            r(
                "npm-token",
                "npm access token",
                Severity::High,
                r"\bnpm_[A-Za-z0-9]{36}\b",
            ),
            r(
                "azure-storage-key",
                "Azure storage account key",
                Severity::Critical,
                r"AccountKey=[A-Za-z0-9+/]{80,}={0,2}",
            ),
            r(
                "url-credentials",
                "Credentials embedded in connection URL",
                Severity::Medium,
                r"\b(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqps?|mssql)://[^\s:@/]+:([^\s@/]{3,})@",
            ),
        ]
    })
}

fn is_placeholder(value: &str) -> bool {
    let v = value.to_ascii_lowercase();
    v.contains("${")
        || v.contains("{{")
        || v.starts_with('<')
        || v.starts_with('$')
        || matches!(
            v.as_str(),
            "password" | "changeme" | "example" | "secret" | "xxx" | "xxxx" | "****"
        )
}

fn redact(value: &str) -> String {
    let prefix: String = value.chars().take(4).collect();
    format!("{prefix}****")
}

/// Scan text content. `file` is the display path relative to the project root.
pub fn scan_text(file: &str, text: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.contains(ALLOW_MARKER) || line.contains("gitleaks:allow") {
            continue;
        }
        for rule in rules() {
            for caps in rule.regex.captures_iter(line) {
                let whole = caps.get(0).map(|m| m.as_str()).unwrap_or_default();
                if let Some(password) = caps.get(1)
                    && is_placeholder(password.as_str())
                {
                    continue;
                }
                findings.push(Finding {
                    scanner: "builtin",
                    category: Category::Secret,
                    severity: rule.severity,
                    rule: rule.id.to_owned(),
                    title: if rule.id == "private-key" {
                        rule.title.to_owned()
                    } else {
                        format!("{} ({})", rule.title, redact(whole))
                    },
                    file: Some(file.to_owned()),
                    line: Some(index as u64 + 1),
                    package: None,
                    fix: Some(
                        "Remove it, rotate the credential, and load it from an environment variable or secret store."
                            .to_owned(),
                    ),
                });
            }
        }
    }
    findings
}

/// Scan files (paths relative to `root`). Binary and very large files are skipped.
pub fn scan_files(root: &Path, files: &[String]) -> Vec<Finding> {
    let mut findings = Vec::new();
    for rel in files {
        let full = root.join(rel);
        let Ok(meta) = fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&full) else {
            continue;
        };
        if bytes.iter().take(8192).any(|b| *b == 0) {
            continue; // binary
        }
        let text = String::from_utf8_lossy(&bytes);
        findings.extend(scan_text(&rel.replace('\\', "/"), &text));
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixtures are assembled at runtime so no complete fake credential appears in the
    // source; otherwise GitPilot's own secret scan (and gitleaks) would flag this file.
    fn fake(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }
    fn aws() -> String {
        fake("AKIA", "QWERTYUIOPASDFGH")
    }
    fn ghp() -> String {
        fake("ghp_", "0123456789abcdefghijABCDEFGHIJ012345")
    }

    #[test]
    fn detects_high_confidence_tokens_and_redacts() {
        let text = format!("AWS = \"{}\"\ngh = '{}'\n", aws(), ghp());
        let found = scan_text("settings.py", &text);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].rule, "aws-access-key-id");
        assert_eq!(found[0].line, Some(1));
        assert!(found[0].title.contains("AKIA****"));
        assert!(!found[0].title.contains("QWERTYUIOP"));
        assert_eq!(found[1].severity, Severity::Critical);
    }

    #[test]
    fn detects_private_key_header() {
        let header = fake("-----BEGIN OPENSSH ", "PRIVATE KEY-----");
        let found = scan_text("id", &format!("{header}\nabc\n"));
        assert_eq!(found[0].rule, "private-key");
    }

    #[test]
    fn honours_allow_marker_and_placeholders() {
        assert!(scan_text("t", &format!("k = '{}' # {ALLOW_MARKER}", aws())).is_empty());
        assert!(scan_text("t", "DATABASE_URL=postgres://user:${DB_PASS}@db/app").is_empty());
        assert!(scan_text("t", "DATABASE_URL=postgres://user:password@db/app").is_empty());
        let real = scan_text(
            "t",
            &fake("DATABASE_URL=postgres://app:S3cr3t", "Pw@db/app"),
        );
        assert_eq!(real.len(), 1);
        assert_eq!(real[0].severity, Severity::Medium);
    }

    #[test]
    fn ignores_normal_code() {
        assert!(scan_text("main.rs", "fn main() { println!(\"hello\"); }").is_empty());
    }
}
