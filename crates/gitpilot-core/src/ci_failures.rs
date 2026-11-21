//! Why did a GitHub Actions run fail?
//!
//! Reads the failed jobs/steps (`gh run view --json jobs`) and the failed steps' logs
//! (`gh run view --log-failed`), keeps the relevant last lines, extracts `file:line`
//! references that exist in the project (for "Open in VS Code"), and adds hints for
//! failures GitPilot knows (missing `workflow` scope, npm's placeholder test, Trivy
//! HIGH/CRITICAL findings, Semgrep rules, Docker engine down, gitleaks, rustfmt).
//! Read-only: nothing is changed locally or on GitHub.

use std::path::Path;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::{auth, editor, github, pipeline, process, util};

/// How many log lines a failure shows (the end of the failed steps' output).
pub const TAIL_LINES: usize = 40;
/// Earlier error lines kept above the tail.
const EARLIER_ERRORS: usize = 8;
const MAX_LOCATIONS: usize = 20;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FailedStep {
    pub number: u32,
    pub name: String,
    pub conclusion: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FailedJob {
    pub name: String,
    pub conclusion: String,
    pub url: String,
    /// Steps that failed (usually one).
    pub steps: Vec<FailedStep>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogLine {
    pub job: String,
    pub step: String,
    pub text: String,
}

/// A `file:line` the log points at (repository-relative, `/` separators).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SourceRef {
    pub file: String,
    pub line: u32,
    pub column: Option<u32>,
    /// The log line it came from (trimmed, max 200 chars).
    pub message: String,
    /// The file exists in the local project (so it can be opened).
    pub exists: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Hint {
    /// missing_scope | npm_placeholder_test | trivy | semgrep | docker_down | gitleaks | rustfmt
    pub id: &'static str,
    pub title: String,
    pub detail: String,
    /// More information (github.com / docs.github.com / semgrep.dev only).
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunFailure {
    pub run_id: u64,
    pub url: String,
    pub workflow: String,
    pub branch: String,
    pub conclusion: String,
    pub jobs: Vec<FailedJob>,
    /// Relevant last lines of the failed steps' logs.
    pub lines: Vec<LogLine>,
    /// Lines in the failed logs before filtering.
    pub total_lines: usize,
    pub locations: Vec<SourceRef>,
    pub hints: Vec<Hint>,
}

/// Details of run `run_id`, or of the latest failed run when `None`.
pub fn failure_details(project_path: &Path, run_id: Option<u64>) -> Result<RunFailure> {
    auth::require()?;
    let path = util::project_path(Some(project_path.to_path_buf()))?;
    let repo = github::repo_from_cwd(&path)?;
    let id = match run_id {
        Some(id) => id,
        None => pipeline::runs(&path, 30)?
            .into_iter()
            .find(|r| is_failed(&r.conclusion))
            .map(|r| r.id)
            .context("No failed run among the last 30 runs.")?,
    };
    let id_text = id.to_string();
    let json = process::capture(
        "gh",
        &[
            "run",
            "view",
            &id_text,
            "--repo",
            &repo,
            "--json",
            "databaseId,url,conclusion,workflowName,headBranch,jobs",
        ],
        None,
    )?;
    let mut failure = parse_run_json(&json)?;
    // --log-failed exits non-zero when the run has no failed jobs (or logs expired).
    let log = process::output(
        "gh",
        &["run", "view", &id_text, "--repo", &repo, "--log-failed"],
        None,
    )?;
    let text = String::from_utf8_lossy(&log.stdout);
    let parsed = parse_failed_log(&text);
    failure.total_lines = parsed.total;
    failure.locations = locate(&parsed.all, &path);
    failure.hints = hints(&parsed.all);
    failure.lines = parsed.tail;
    if failure.lines.is_empty() && !log.status.success() {
        let err = String::from_utf8_lossy(&log.stderr).trim().to_owned();
        if !err.is_empty() {
            failure.lines.push(LogLine {
                job: String::new(),
                step: String::new(),
                text: format!("(no failed-step log: {err})"),
            });
        }
    }
    Ok(failure)
}

pub fn is_failed(conclusion: &str) -> bool {
    matches!(conclusion, "failure" | "timed_out" | "startup_failure")
}

/// Run metadata + failed jobs/steps from `gh run view --json ...`.
pub fn parse_run_json(json: &str) -> Result<RunFailure> {
    let v: Value = serde_json::from_str(json).context("Invalid gh run view JSON")?;
    let s = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let jobs = v["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|j| is_failed(j["conclusion"].as_str().unwrap_or_default()))
        .map(|j| FailedJob {
            name: s(&j["name"]),
            conclusion: s(&j["conclusion"]),
            url: s(&j["url"]),
            steps: j["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|st| is_failed(st["conclusion"].as_str().unwrap_or_default()))
                .map(|st| FailedStep {
                    number: st["number"].as_u64().unwrap_or_default() as u32,
                    name: s(&st["name"]),
                    conclusion: s(&st["conclusion"]),
                })
                .collect(),
        })
        .collect();
    let run_id = v["databaseId"].as_u64().unwrap_or_default();
    if run_id == 0 {
        bail!("gh run view returned no run id");
    }
    Ok(RunFailure {
        run_id,
        url: s(&v["url"]),
        workflow: s(&v["workflowName"]),
        branch: s(&v["headBranch"]),
        conclusion: s(&v["conclusion"]),
        jobs,
        lines: vec![],
        total_lines: 0,
        locations: vec![],
        hints: vec![],
    })
}

#[derive(Debug, Default)]
pub struct ParsedLog {
    /// Relevant lines (noise removed), in order.
    pub all: Vec<LogLine>,
    /// What is shown: earlier error lines + the last [`TAIL_LINES`].
    pub tail: Vec<LogLine>,
    pub total: usize,
}

fn ansi() -> Regex {
    Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap()
}

fn timestamp() -> Regex {
    Regex::new(r"^\u{feff}?\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?Z ?").unwrap()
}

/// `gh run view --log-failed` text: `JOB<TAB>STEP<TAB>TIMESTAMP line`.
pub fn parse_failed_log(text: &str) -> ParsedLog {
    let ansi = ansi();
    let stamp = timestamp();
    let mut parsed = ParsedLog::default();
    let mut in_group = false;
    for raw in text.lines() {
        parsed.total += 1;
        let mut parts = raw.splitn(3, '\t');
        let (job, step, rest) = match (parts.next(), parts.next(), parts.next()) {
            (Some(j), Some(s), Some(r)) => (j, s, r),
            _ => ("", "", raw),
        };
        let line = stamp.replace(rest, "");
        let line = ansi.replace_all(&line, "");
        let line = line.trim_end();
        let push = |parsed: &mut ParsedLog, text: String| {
            parsed.all.push(LogLine {
                job: job.to_owned(),
                step: step.to_owned(),
                text,
            })
        };
        if let Some(title) = line.strip_prefix("##[group]") {
            in_group = true;
            push(&mut parsed, format!("▶ {title}"));
            continue;
        }
        if line.starts_with("##[endgroup]") {
            in_group = false;
            continue;
        }
        if in_group || line.trim().is_empty() {
            continue;
        }
        if let Some(message) = line.strip_prefix("##[error]") {
            push(&mut parsed, format!("Error: {message}"));
        } else if let Some(message) = line.strip_prefix("##[warning]") {
            push(&mut parsed, format!("Warning: {message}"));
        } else if line.starts_with("##[") {
            continue;
        } else {
            push(&mut parsed, line.to_owned());
        }
    }
    let start = parsed.all.len().saturating_sub(TAIL_LINES);
    let earlier: Vec<LogLine> = parsed.all[..start]
        .iter()
        .filter(|l| looks_like_error(&l.text))
        .take(EARLIER_ERRORS)
        .cloned()
        .collect();
    if !earlier.is_empty() {
        parsed.tail.extend(earlier);
        parsed.tail.push(LogLine {
            job: String::new(),
            step: String::new(),
            text: "…".to_owned(),
        });
    }
    parsed.tail.extend(parsed.all[start..].iter().cloned());
    parsed
}

fn looks_like_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("error")
        || lower.contains("error[")
        || lower.contains("error:")
        || lower.contains(" failed")
        || lower.contains("panicked at")
}

/// Runner workspace prefixes (Linux, Windows, container jobs, scanner mounts).
fn strip_workspace(file: &str) -> Option<String> {
    let mut f = file.replace('\\', "/");
    let prefixes = [
        Regex::new(r"^/home/runner/work/[^/]+/[^/]+/").unwrap(),
        Regex::new(r"^[A-Za-z]:/a/[^/]+/[^/]+/").unwrap(),
        Regex::new(r"^/__w/[^/]+/[^/]+/").unwrap(),
        Regex::new(r"^/github/workspace/").unwrap(),
        Regex::new(r"^/(src|repo|workspace|project)/").unwrap(),
    ];
    for p in &prefixes {
        if p.is_match(&f) {
            f = p.replace(&f, "").into_owned();
            break;
        }
    }
    while let Some(rest) = f.strip_prefix("./") {
        f = rest.to_owned();
    }
    let bad = f.is_empty()
        || f.starts_with('/')
        || f.contains(':')
        || f.contains("//")
        || f.split('/').any(|c| c == "..")
        || f.starts_with("http");
    if bad { None } else { Some(f) }
}

fn short(text: &str) -> String {
    let t = text.trim();
    if t.chars().count() > 200 {
        format!("{}…", t.chars().take(200).collect::<String>())
    } else {
        t.to_owned()
    }
}

/// `file:line` references in the log (deduplicated; existing files first).
pub fn locate(lines: &[LogLine], project: &Path) -> Vec<SourceRef> {
    let annotation =
        Regex::new(r"file=(?P<f>[^,:]+),line=(?P<l>\d+)(?:,(?:col|column)=(?P<c>\d+))?").unwrap();
    let paren =
        Regex::new(r"(?P<f>[\w./\\@-]+\.[A-Za-z][A-Za-z0-9]{0,7})\((?P<l>\d+),(?P<c>\d+)\)")
            .unwrap();
    let colon = Regex::new(
        r"(?P<f>(?:[A-Za-z]:[\\/])?[\w./\\@+-]*[\w@+-]\.[A-Za-z][A-Za-z0-9]{0,7}):(?P<l>\d+)(?::(?P<c>\d+))?",
    )
    .unwrap();
    let semgrep_line = Regex::new(r"^\s*(?P<l>\d+)┆").unwrap();
    let bare_path = Regex::new(r"^\s{1,6}(?P<f>[\w./@+-]+\.[A-Za-z][A-Za-z0-9]{0,7})\s*$").unwrap();
    let mut out: Vec<SourceRef> = Vec::new();
    let mut semgrep_file: Option<String> = None;
    let add = |out: &mut Vec<SourceRef>, file: &str, line: &str, col: Option<&str>, msg: &str| {
        let (Some(file), Ok(line)) = (strip_workspace(file), line.parse::<u32>()) else {
            return;
        };
        if line == 0 || out.iter().any(|r| r.file == file && r.line == line) {
            return;
        }
        let exists = editor::resolve_in_project(project, Path::new(&file))
            .map(|p| p.is_file())
            .unwrap_or(false);
        out.push(SourceRef {
            file,
            line,
            column: col.and_then(|c| c.parse().ok()),
            message: short(msg),
            exists,
        });
    };
    for l in lines {
        let text = &l.text;
        if let Some(c) = bare_path.captures(text) {
            semgrep_file = Some(c["f"].to_owned());
            continue;
        }
        if let (Some(c), Some(file)) = (semgrep_line.captures(text), &semgrep_file) {
            add(&mut out, file, &c["l"], None, text);
            continue;
        }
        let before = out.len();
        for c in annotation.captures_iter(text) {
            add(
                &mut out,
                &c["f"],
                &c["l"],
                c.name("c").map(|m| m.as_str()),
                text,
            );
        }
        for c in paren.captures_iter(text) {
            add(
                &mut out,
                &c["f"],
                &c["l"],
                c.name("c").map(|m| m.as_str()),
                text,
            );
        }
        if out.len() == before {
            for c in colon.captures_iter(text) {
                let start = c.get(0).map_or(0, |m| m.start());
                // Not part of a URL (https://host:443/...).
                if text[..start].ends_with("//") || text[..start].ends_with("://") {
                    continue;
                }
                add(
                    &mut out,
                    &c["f"],
                    &c["l"],
                    c.name("c").map(|m| m.as_str()),
                    text,
                );
            }
        }
    }
    out.sort_by_key(|r| !r.exists);
    out.truncate(MAX_LOCATIONS);
    out
}

/// Hints for failures GitPilot recognises.
pub fn hints(lines: &[LogLine]) -> Vec<Hint> {
    let mut out: Vec<Hint> = Vec::new();
    let mut push = |h: Hint| {
        if !out.iter().any(|x| x.id == h.id && x.title == h.title) && out.len() < 12 {
            out.push(h);
        }
    };
    let joined = lines
        .iter()
        .map(|l| l.text.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    if joined.contains("refusing to allow an oauth app to create or update workflow")
        || joined.contains("without `workflow` scope")
        || joined.contains("without workflow scope")
    {
        push(Hint {
            id: "missing_scope",
            title: "GitHub token lacks the 'workflow' scope".into(),
            detail: "Account → Fix adds it (gh auth refresh -h github.com -s workflow); then push again.".into(),
            url: None,
        });
    }
    if joined.contains("error: no test specified") {
        push(Hint {
            id: "npm_placeholder_test",
            title: "npm's placeholder test script ran".into(),
            detail: "package.json has \"test\": \"echo \\\"Error: no test specified\\\" && exit 1\". Add real tests or remove the script; GitPilot's generated CI skips the placeholder (Overview → Re-sync the workflow).".into(),
            url: None,
        });
    }
    for h in trivy_hints(lines) {
        push(h);
    }
    let rule = Regex::new(r"❯+❱\s+(?P<r>[A-Za-z0-9_.\-/]+)").unwrap();
    for l in lines {
        if let Some(c) = rule.captures(&l.text) {
            let r = c["r"].to_owned();
            push(Hint {
                id: "semgrep",
                title: format!("Semgrep rule {r}"),
                detail: "Fix the flagged code (see the rule's explanation). For a reviewed false positive add '// nosemgrep: <rule-id>' on that line.".into(),
                url: Some(format!("https://semgrep.dev/r/{r}")),
            });
        }
    }
    if joined.contains("cannot connect to the docker daemon")
        || joined.contains("error during connect")
        || (joined.contains("_ping") && joined.contains("500"))
    {
        push(Hint {
            id: "docker_down",
            title: "Docker engine not running".into(),
            detail: format!("On this PC: {}.", crate::scan::DOCKER_RESTART_HINT),
            url: None,
        });
    }
    if joined.contains("leaks found") {
        push(Hint {
            id: "gitleaks",
            title: "gitleaks found a secret in the commits".into(),
            detail: "Rotate the secret first, then remove it from the code. If it was pushed, it stays in history: follow GitHub's guide to remove it (GitPilot never rewrites history automatically).".into(),
            url: Some("https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/removing-sensitive-data-from-a-repository".into()),
        });
    }
    if joined.contains("diff in ") && (joined.contains("cargo fmt") || joined.contains(".rs")) {
        push(Hint {
            id: "rustfmt",
            title: "Formatting check failed".into(),
            detail: "Run 'cargo fmt --all' locally, commit and push.".into(),
            url: None,
        });
    }
    out
}

/// Trivy table rows `│ lib │ CVE │ HIGH │ status │ installed │ fixed │ title │`.
fn trivy_hints(lines: &[LogLine]) -> Vec<Hint> {
    let id = Regex::new(r"^(CVE-\d{4}-\d+|GHSA-[0-9a-z]{4}-[0-9a-z]{4}-[0-9a-z]{4})$").unwrap();
    let mut out = Vec::new();
    let mut library = String::new();
    for l in lines {
        if !l.text.contains('│') {
            continue;
        }
        let cells: Vec<&str> = l.text.split('│').map(str::trim).collect();
        // leading/trailing border cells are empty
        let cells: Vec<&str> = if cells.first() == Some(&"") {
            cells[1..].to_vec()
        } else {
            cells
        };
        if cells.len() < 6 {
            continue;
        }
        if !cells[0].is_empty() {
            library = cells[0].to_owned();
        }
        let (vuln, severity, installed, fixed) = (cells[1], cells[2], cells[4], cells[5]);
        if !id.is_match(vuln) || !matches!(severity, "HIGH" | "CRITICAL") || library.is_empty() {
            continue;
        }
        let fixed = fixed.split(',').next().unwrap_or("").trim();
        let detail = if fixed.is_empty() {
            format!(
                "{library} {installed}: no fixed version yet. Replace the package, or accept the risk explicitly in gitpilot.toml (security.trivy_ignore / fail_on) after review."
            )
        } else {
            format!(
                "Upgrade {library} {installed} → {fixed}. For a transitive npm dependency add \"overrides\": {{ \"{library}\": \"{fixed}\" }} to package.json, run npm install and commit package-lock.json (Cargo: cargo update -p {library})."
            )
        };
        out.push(Hint {
            id: "trivy",
            title: format!("Trivy {severity}: {library} {vuln}"),
            detail,
            url: Some(format!("https://github.com/advisories?query={vuln}")),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:00.1234567Z ##[group]Run cargo test --locked\n\
build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:00.1234567Z \x1b[36;1mcargo test --locked\x1b[0m\n\
build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:00.1234567Z shell: /usr/bin/bash -e {0}\n\
build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:00.1234567Z ##[endgroup]\n\
build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:01.0000000Z error[E0425]: cannot find value `x` in this scope\n\
build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:01.0000000Z  --> src/main.rs:3:5\n\
build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:01.0000000Z thread 'tests::adds' panicked at /home/runner/work/demo/demo/src/lib.rs:12:9:\n\
build (ubuntu-latest)\tRun tests\t2026-11-20T10:00:02.0000000Z ##[error]Process completed with exit code 101.\n";

    #[test]
    fn parses_failed_log_drops_group_noise_and_ansi() {
        let p = parse_failed_log(LOG);
        let texts: Vec<&str> = p.all.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "▶ Run cargo test --locked",
                "error[E0425]: cannot find value `x` in this scope",
                " --> src/main.rs:3:5",
                "thread 'tests::adds' panicked at /home/runner/work/demo/demo/src/lib.rs:12:9:",
                "Error: Process completed with exit code 101.",
            ]
        );
        assert_eq!(p.all[1].job, "build (ubuntu-latest)");
        assert_eq!(p.all[1].step, "Run tests");
        assert_eq!(p.total, 8);
    }

    #[test]
    fn tail_keeps_last_lines_and_earlier_errors() {
        let mut log = String::from("j\ts\t2026-01-01T00:00:00Z error: first problem\n");
        for i in 0..100 {
            log.push_str(&format!("j\ts\t2026-01-01T00:00:00Z line {i}\n"));
        }
        let p = parse_failed_log(&log);
        assert_eq!(p.tail.first().unwrap().text, "error: first problem");
        assert_eq!(p.tail[1].text, "…");
        assert_eq!(p.tail.last().unwrap().text, "line 99");
        assert_eq!(p.tail.len(), TAIL_LINES + 2);
    }

    #[test]
    fn locates_rust_ts_windows_and_semgrep_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        for f in [
            "src/main.rs",
            "src/lib.rs",
            "src/app.tsx",
            "src/win.rs",
            "src/db.js",
        ] {
            std::fs::write(dir.path().join(f), "x").unwrap();
        }
        let lines: Vec<LogLine> = [
            " --> src/main.rs:3:5",
            "thread 'x' panicked at /home/runner/work/demo/demo/src/lib.rs:12:9:",
            "src/app.tsx(7,13): error TS2322: Type 'string' is not assignable",
            r"error: D:\a\demo\demo\src\win.rs:40:1: oops",
            "see https://example.com:443/a.js:10 and node:22.1",
            "  src/db.js",
            "   ❯❯❱ javascript.lang.security.audit.sqli",
            "          12┆ db.query(sql)",
            "missing/file.py:5: E501",
            "../../etc/passwd:1",
        ]
        .iter()
        .map(|t| LogLine {
            job: "j".into(),
            step: "s".into(),
            text: (*t).into(),
        })
        .collect();
        let refs = locate(&lines, dir.path());
        let found: Vec<(String, u32, bool)> = refs
            .iter()
            .map(|r| (r.file.clone(), r.line, r.exists))
            .collect();
        assert_eq!(
            found,
            vec![
                ("src/main.rs".into(), 3, true),
                ("src/lib.rs".into(), 12, true),
                ("src/app.tsx".into(), 7, true),
                ("src/win.rs".into(), 40, true),
                ("src/db.js".into(), 12, true),
                ("missing/file.py".into(), 5, false),
            ]
        );
        assert_eq!(refs[2].column, Some(13));
    }

    #[test]
    fn hints_for_known_failures() {
        let text = [
            "Error: no test specified",
            "! [remote rejected] main -> main (refusing to allow an OAuth App to create or update workflow `.github/workflows/gitpilot.yml` without `workflow` scope)",
            "│    Library     │ Vulnerability  │ Severity │ Status │ Installed Version │ Fixed Version │ Title │",
            "│ tmp            │ CVE-2026-44705 │ HIGH     │ fixed  │ 0.2.3             │ 0.2.4, 0.2.7  │ x     │",
            "│                │ CVE-2026-1     │ CRITICAL │ fixed  │ 0.2.3             │               │ y     │",
            "│ lodash         │ CVE-2026-2     │ MEDIUM   │ fixed  │ 4.0.0             │ 4.1.0         │ z     │",
            "   ❯❯❱ javascript.express.security.audit.xss",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock",
            "WRN leaks found: 1",
        ]
        .iter()
        .map(|t| LogLine {
            job: String::new(),
            step: String::new(),
            text: (*t).into(),
        })
        .collect::<Vec<_>>();
        let h = hints(&text);
        let ids: Vec<&str> = h.iter().map(|h| h.id).collect();
        assert_eq!(
            ids,
            vec![
                "missing_scope",
                "npm_placeholder_test",
                "trivy",
                "trivy",
                "semgrep",
                "docker_down",
                "gitleaks"
            ]
        );
        assert!(
            h[2].detail.contains("\"tmp\": \"0.2.4\""),
            "{}",
            h[2].detail
        );
        assert_eq!(
            h[2].url.as_deref(),
            Some("https://github.com/advisories?query=CVE-2026-44705")
        );
        assert!(h[3].title.contains("CRITICAL") && h[3].detail.contains("no fixed version"));
        assert_eq!(
            h[4].url.as_deref(),
            Some("https://semgrep.dev/r/javascript.express.security.audit.xss")
        );
    }

    #[test]
    fn parses_run_json_failed_jobs_and_steps() {
        let json = r#"{"databaseId":42,"url":"https://github.com/o/r/actions/runs/42","conclusion":"failure","workflowName":"GitPilot CI","headBranch":"feature/x",
          "jobs":[{"name":"build","conclusion":"failure","url":"https://github.com/o/r/actions/runs/42/job/1","steps":[
             {"name":"Checkout","conclusion":"success","number":1},{"name":"Test","conclusion":"failure","number":4},{"name":"Post","conclusion":"skipped","number":5}]},
            {"name":"security","conclusion":"success","url":"u","steps":[]}]}"#;
        let r = parse_run_json(json).unwrap();
        assert_eq!(r.run_id, 42);
        assert_eq!(r.jobs.len(), 1);
        assert_eq!(
            r.jobs[0].steps,
            vec![FailedStep {
                number: 4,
                name: "Test".into(),
                conclusion: "failure".into()
            }]
        );
    }
}
