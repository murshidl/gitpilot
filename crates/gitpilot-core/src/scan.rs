//! Security scanning: secrets, source code (SAST), dependencies, and config / IaC.
//!
//! Scanners, in order of preference for each category:
//! - Secrets:      built-in patterns (always) + gitleaks (working tree or full Git history)
//! - Code (SAST):  Semgrep
//! - Dependencies: Trivy (lockfiles for npm/pnpm/yarn, Cargo, pip/poetry, Go, NuGet, ...)
//! - Config / IaC: Trivy misconfiguration checks (Dockerfile, compose, Kubernetes, Terraform)
//! - Container:    Trivy image scan (optional, `--image`)
//!
//! Each external scanner runs natively when installed, otherwise inside its pinned Docker
//! image (when Docker is available), otherwise it is reported as skipped with install help.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{self, SecuritySettings};
use crate::error::{SecretsBlocked, SecurityGateFailed};
use crate::ui::{Event, SecretScope, StepKind, Ui, UiExt};
use crate::{process, secrets, util};

pub const GITLEAKS_IMAGE: &str = "zricethezav/gitleaks:v8.30.1";
pub const SEMGREP_IMAGE: &str = "semgrep/semgrep:1.185.0";
// 0.69.4-0.69.6 were compromised (GHSA-69fq-xp46-6x23); 0.69.3 is the advisory's safe pin.
pub const TRIVY_IMAGE: &str = "aquasec/trivy:0.69.3";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Info,
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn label(self) -> &'static str {
        match self {
            Severity::Info => "INFO",
            Severity::Low => "LOW",
            Severity::Medium => "MEDIUM",
            Severity::High => "HIGH",
            Severity::Critical => "CRITICAL",
        }
    }

    /// Trivy/OSV style labels (CRITICAL/HIGH/MEDIUM/LOW/UNKNOWN).
    pub fn from_trivy(value: &str) -> Self {
        match value.to_ascii_uppercase().as_str() {
            "CRITICAL" => Severity::Critical,
            "HIGH" => Severity::High,
            "MEDIUM" => Severity::Medium,
            "LOW" => Severity::Low,
            _ => Severity::Info,
        }
    }

    /// Semgrep labels: legacy ERROR/WARNING/INFO plus newer CRITICAL/HIGH/MEDIUM/LOW.
    pub fn from_semgrep(value: &str) -> Self {
        match value.to_ascii_uppercase().as_str() {
            "CRITICAL" => Severity::Critical,
            "ERROR" | "HIGH" => Severity::High,
            "WARNING" | "MEDIUM" => Severity::Medium,
            "LOW" => Severity::Low,
            _ => Severity::Info,
        }
    }

    /// Trivy `--severity` list for "this level and above".
    pub fn trivy_at_or_above(self) -> String {
        let all = [
            Severity::Low,
            Severity::Medium,
            Severity::High,
            Severity::Critical,
        ];
        let mut list: Vec<&str> = all
            .iter()
            .filter(|s| **s >= self)
            .map(|s| s.label())
            .collect();
        if self <= Severity::Low {
            list.insert(0, "UNKNOWN");
        }
        list.join(",")
    }

    /// Semgrep `--severity` arguments for "this level and above" (empty = all).
    pub fn semgrep_at_or_above(self) -> Vec<&'static str> {
        match self {
            Severity::Critical | Severity::High => vec!["ERROR"],
            Severity::Medium => vec!["ERROR", "WARNING"],
            Severity::Low | Severity::Info => vec![],
        }
    }
}

impl std::fmt::Display for Severity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label().to_ascii_lowercase())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Secret,
    Code,
    Dependency,
    Config,
    Container,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Secret => "secret",
            Category::Code => "code",
            Category::Dependency => "dependency",
            Category::Config => "config",
            Category::Container => "container",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub scanner: &'static str,
    pub category: Category,
    pub severity: Severity,
    pub rule: String,
    pub title: String,
    pub file: Option<String>,
    pub line: Option<u64>,
    pub package: Option<String>,
    pub fix: Option<String>,
}

impl Finding {
    /// "file:line", "file (package)", "package" or "-".
    pub fn location(&self) -> String {
        match (&self.file, self.line, &self.package) {
            (Some(file), Some(line), _) => format!("{file}:{line}"),
            (Some(file), None, Some(pkg)) => format!("{file} ({pkg})"),
            (Some(file), None, None) => file.clone(),
            (None, _, Some(pkg)) => pkg.clone(),
            (None, _, None) => "-".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "lowercase")]
pub enum ScanKind {
    Secrets,
    Code,
    Deps,
    Config,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScannerRun {
    pub category: &'static str,
    pub tool: &'static str,
    pub mode: String,
    pub outcome: String,
}

impl ScannerRun {
    /// Skipped (tool missing) or failed: coverage is incomplete.
    pub fn did_not_run(&self) -> bool {
        self.outcome.starts_with("skipped") || self.outcome.starts_with("FAILED")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanReport {
    pub project: String,
    pub fail_on: Severity,
    pub passed: bool,
    pub scanners: Vec<ScannerRun>,
    pub findings: Vec<Finding>,
}

impl ScanReport {
    pub fn count(&self, severity: Severity) -> usize {
        self.findings
            .iter()
            .filter(|f| f.severity == severity)
            .count()
    }

    /// Scanners that were skipped or failed.
    pub fn incomplete(&self) -> usize {
        self.scanners.iter().filter(|r| r.did_not_run()).count()
    }
}

pub struct ScanOptions {
    pub settings: SecuritySettings,
    pub only: Vec<ScanKind>,
    pub history: bool,
    pub allow_docker: bool,
    pub image: Option<String>,
}

impl ScanOptions {
    fn wants(&self, kind: ScanKind) -> bool {
        self.only.is_empty() || self.only.contains(&kind)
    }
}

// ---------------------------------------------------------------- tool resolution

#[derive(Debug, Clone)]
enum Runner {
    Native,
    Docker(String),
    /// Would run through Docker, but the Docker engine is not running.
    DockerDown(String),
    Missing,
}

impl Runner {
    fn mode(&self) -> String {
        match self {
            Runner::Native => "native".to_owned(),
            Runner::Docker(image) | Runner::DockerDown(image) => format!("docker {image}"),
            Runner::Missing => "missing".to_owned(),
        }
    }
}

/// What the Docker fallback can do on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DockerState {
    /// CLI installed and the engine answers.
    Available,
    /// CLI installed but the engine is stopped, starting or broken (Docker Desktop).
    EngineDown,
    /// No Docker CLI.
    Missing,
}

/// Shown when the Docker CLI is installed but its engine does not answer.
pub const DOCKER_RESTART_HINT: &str = "start Docker Desktop and wait for 'Engine running'; if it stays down: quit Docker Desktop, run 'wsl --shutdown', start it again";

/// Outcome prefix of a scanner skipped because the Docker engine is down.
pub const ENGINE_DOWN_OUTCOME: &str = "skipped: docker engine not running";

fn docker_cli_present() -> bool {
    native_available("docker", "--version")
}

/// Docker CLI + engine state (runs `docker --version` and `docker info`).
pub fn docker_state() -> DockerState {
    classify_docker(docker_cli_present(), docker_available)
}

fn classify_docker(cli: bool, engine: impl FnOnce() -> bool) -> DockerState {
    if !cli {
        DockerState::Missing
    } else if engine() {
        DockerState::Available
    } else {
        DockerState::EngineDown
    }
}

fn native_available(program: &str, version_arg: &str) -> bool {
    process::command(program)
        .arg(version_arg)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// True only when the Docker *engine* answers (not just the CLI). Docker Desktop can
/// exit 0 from `docker info` with an empty server section while its engine is stopped,
/// starting, or paused by Resource Saver, so require a real server version.
fn docker_available() -> bool {
    process::command("docker")
        .args(["info", "--format", "{{.ServerVersion}}"])
        .output()
        .map(|o| {
            let version = String::from_utf8_lossy(&o.stdout);
            let version = version.trim();
            o.status.success()
                && !version.is_empty()
                && version.chars().next().is_some_and(|c| c.is_ascii_digit())
        })
        .unwrap_or(false)
}

/// Translate well-known Docker engine failures into an actionable message.
fn explain_docker_error(message: String) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("dockerdesktoplinuxengine")
        || lower.contains("_ping")
        || lower.contains("cannot connect to the docker daemon")
        || lower.contains("is the docker daemon running")
        || lower.contains("docker_engine")
    {
        format!(
            "Docker engine is not running or not ready. Start (or restart) Docker Desktop, wait until it shows 'Engine running', then retry. [{message}]"
        )
    } else {
        message
    }
}

struct Tools {
    gitleaks: Runner,
    semgrep: Runner,
    trivy: Runner,
}

fn resolve_tools(settings: &SecuritySettings, allow_docker: bool) -> Tools {
    let docker = if allow_docker {
        docker_state()
    } else {
        DockerState::Missing
    };
    resolve_with(settings, docker, |program, version_arg| {
        native_available(program, version_arg)
    })
}

fn resolve_with(
    settings: &SecuritySettings,
    docker: DockerState,
    native: impl Fn(&str, &str) -> bool,
) -> Tools {
    let pick = |native: bool, image: &str| {
        if native {
            Runner::Native
        } else {
            match docker {
                DockerState::Available => Runner::Docker(image.to_owned()),
                DockerState::EngineDown => Runner::DockerDown(image.to_owned()),
                DockerState::Missing => Runner::Missing,
            }
        }
    };
    Tools {
        gitleaks: pick(native("gitleaks", "version"), &settings.images.gitleaks),
        semgrep: pick(native("semgrep", "--version"), &settings.images.semgrep),
        trivy: pick(native("trivy", "--version"), &settings.images.trivy),
    }
}

/// Outcome text of a scanner that did not produce a result.
fn not_run_outcome(runner: &Runner, tool: &str, error: &anyhow::Error) -> String {
    match runner {
        Runner::Missing => format!("skipped: {}", install_hint(tool)),
        Runner::DockerDown(_) => format!("{ENGINE_DOWN_OUTCOME} -> {DOCKER_RESTART_HINT}"),
        _ => format!("FAILED: {error:#}"),
    }
}

fn install_hint(tool: &str) -> &'static str {
    match tool {
        "gitleaks" => "install gitleaks (github.com/gitleaks/gitleaks/releases) or Docker Desktop",
        "semgrep" => "python -m pip install semgrep, or install Docker Desktop",
        _ => "install Trivy v0.69.3 (verify checksums; avoid 0.69.4-0.69.6) or Docker Desktop",
    }
}

/// Host path usable by Docker and external tools (no Windows `\\?\` prefix).
fn host_path(path: &Path) -> String {
    dunce::simplified(path).display().to_string()
}

fn trivy_cache_dir() -> Option<PathBuf> {
    let dir = directories::BaseDirs::new()?
        .cache_dir()
        .join("gitpilot")
        .join("trivy");
    fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Run a scanner and capture stdout. Docker runs mount the project at /src.
fn run_tool(
    runner: &Runner,
    program: &str,
    args: &[String],
    project: &Path,
    extra_mounts: &[(String, String)],
    env: &[(&str, &str)],
) -> Result<std::process::Output> {
    let output = match runner {
        Runner::Native => {
            let mut cmd = process::command(program);
            cmd.args(args).current_dir(project);
            for (k, v) in env {
                cmd.env(k, v);
            }
            cmd.output()
        }
        Runner::Docker(image) => {
            let mut docker: Vec<String> = vec![
                "run".into(),
                "--rm".into(),
                "-v".into(),
                format!("{}:/src", host_path(project)),
                "-w".into(),
                "/src".into(),
            ];
            for (host, guest) in extra_mounts {
                docker.push("-v".into());
                docker.push(format!("{host}:{guest}"));
            }
            for (k, v) in env {
                docker.push("-e".into());
                docker.push(format!("{k}={v}"));
            }
            docker.push(image.clone());
            // semgrep's image needs the program name; gitleaks/trivy images use an entrypoint.
            if program == "semgrep" {
                docker.push("semgrep".into());
            }
            docker.extend(args.iter().cloned());
            process::command("docker").args(&docker).output()
        }
        Runner::DockerDown(_) => bail!("{program}: docker engine not running"),
        Runner::Missing => bail!("{program} is not available"),
    };
    output.with_context(|| format!("Could not start {program}"))
}

// ---------------------------------------------------------------- parsers

fn first_sentence(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or_default().trim();
    let cut = line.split(". ").next().unwrap_or(line);
    if cut.chars().count() > max {
        let short: String = cut.chars().take(max - 3).collect();
        format!("{short}...")
    } else {
        cut.trim_end_matches('.').to_owned()
    }
}

pub fn parse_gitleaks(json: &str) -> Result<Vec<Finding>> {
    let value: Value = serde_json::from_str(json).context("Invalid gitleaks JSON")?;
    let mut findings = Vec::new();
    for item in value.as_array().into_iter().flatten() {
        let rule = item["RuleID"].as_str().unwrap_or("secret").to_owned();
        let commit = item["Commit"].as_str().unwrap_or_default();
        let mut title = first_sentence(item["Description"].as_str().unwrap_or("Secret"), 70);
        if !commit.is_empty() {
            title = format!("{title} (commit {})", &commit[..commit.len().min(8)]);
        }
        findings.push(Finding {
            scanner: "gitleaks",
            category: Category::Secret,
            severity: Severity::Critical,
            rule,
            title,
            file: item["File"]
                .as_str()
                .map(|f| f.trim_start_matches("/src/").to_owned()),
            line: item["StartLine"].as_u64(),
            package: None,
            fix: Some(if commit.is_empty() {
                "Remove it and rotate the credential.".to_owned()
            } else {
                "Rotate the credential; it is in Git history, so removing the file is not enough."
                    .to_owned()
            }),
        });
    }
    Ok(findings)
}

pub fn parse_semgrep(json: &str) -> Result<(Vec<Finding>, usize)> {
    let value: Value = serde_json::from_str(json).context("Invalid Semgrep JSON")?;
    let mut findings = Vec::new();
    for item in value["results"].as_array().into_iter().flatten() {
        let extra = &item["extra"];
        let rule = item["check_id"].as_str().unwrap_or("semgrep").to_owned();
        let short_rule = rule.rsplit('.').next().unwrap_or(&rule).to_owned();
        let fix = extra["fix"]
            .as_str()
            .map(|f| format!("Suggested fix: {}", first_sentence(f, 100)));
        findings.push(Finding {
            scanner: "semgrep",
            category: Category::Code,
            severity: Severity::from_semgrep(extra["severity"].as_str().unwrap_or("INFO")),
            rule: short_rule,
            title: first_sentence(extra["message"].as_str().unwrap_or_default(), 110),
            file: item["path"].as_str().map(|p| {
                p.trim_start_matches("./")
                    .trim_start_matches("/src/")
                    .to_owned()
            }),
            line: item["start"]["line"].as_u64(),
            package: None,
            fix,
        });
    }
    let errors = value["errors"].as_array().map(Vec::len).unwrap_or(0);
    Ok((findings, errors))
}

pub fn parse_trivy(json: &str, image_scan: bool) -> Result<Vec<Finding>> {
    let value: Value = serde_json::from_str(json).context("Invalid Trivy JSON")?;
    let mut findings = Vec::new();
    for result in value["Results"].as_array().into_iter().flatten() {
        let target = result["Target"].as_str().unwrap_or_default().to_owned();
        for vuln in result["Vulnerabilities"].as_array().into_iter().flatten() {
            let pkg = format!(
                "{}@{}",
                vuln["PkgName"].as_str().unwrap_or("?"),
                vuln["InstalledVersion"].as_str().unwrap_or("?")
            );
            let fixed = vuln["FixedVersion"].as_str().filter(|s| !s.is_empty());
            findings.push(Finding {
                scanner: "trivy",
                category: if image_scan {
                    Category::Container
                } else {
                    Category::Dependency
                },
                severity: Severity::from_trivy(vuln["Severity"].as_str().unwrap_or("UNKNOWN")),
                rule: vuln["VulnerabilityID"]
                    .as_str()
                    .unwrap_or("vuln")
                    .to_owned(),
                title: first_sentence(vuln["Title"].as_str().unwrap_or("Known vulnerability"), 90),
                file: Some(target.clone()),
                line: None,
                package: Some(pkg),
                fix: Some(match fixed {
                    Some(v) => format!("Upgrade to {v}"),
                    None => {
                        "No fixed version yet; assess exposure or replace the package.".to_owned()
                    }
                }),
            });
        }
        for mis in result["Misconfigurations"].as_array().into_iter().flatten() {
            if mis["Status"].as_str().unwrap_or("FAIL") != "FAIL" {
                continue;
            }
            findings.push(Finding {
                scanner: "trivy",
                category: Category::Config,
                severity: Severity::from_trivy(mis["Severity"].as_str().unwrap_or("UNKNOWN")),
                rule: mis["ID"].as_str().unwrap_or("misconfig").to_owned(),
                title: first_sentence(mis["Title"].as_str().unwrap_or("Misconfiguration"), 90),
                file: Some(target.clone()),
                line: mis["CauseMetadata"]["StartLine"]
                    .as_u64()
                    .filter(|l| *l > 0),
                package: None,
                fix: mis["Resolution"].as_str().map(|r| first_sentence(r, 100)),
            });
        }
        for sec in result["Secrets"].as_array().into_iter().flatten() {
            findings.push(Finding {
                scanner: "trivy",
                category: Category::Secret,
                severity: Severity::from_trivy(sec["Severity"].as_str().unwrap_or("HIGH")),
                rule: sec["RuleID"].as_str().unwrap_or("secret").to_owned(),
                title: first_sentence(sec["Title"].as_str().unwrap_or("Secret"), 90),
                file: Some(target.clone()),
                line: sec["StartLine"].as_u64(),
                package: None,
                fix: Some("Remove it and rotate the credential.".to_owned()),
            });
        }
    }
    Ok(findings)
}

// ---------------------------------------------------------------- helpers

pub fn ignore_set(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern).with_context(|| format!("Invalid ignore glob: {pattern}"))?);
        // `dir/**` should also match the directory itself.
        if let Some(dir) = pattern.strip_suffix("/**") {
            builder.add(Glob::new(dir)?);
        }
    }
    Ok(builder.build()?)
}

fn is_git_repo(path: &Path) -> bool {
    process::succeeded("git", &["rev-parse", "--is-inside-work-tree"], Some(path)).unwrap_or(false)
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
    "vendor",
];

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) {
                walk(root, &path, out);
            }
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Files visible to Git (tracked + untracked, excluding ignored), or a filtered walk.
pub fn project_files(root: &Path) -> Vec<String> {
    if is_git_repo(root)
        && let Ok(out) = process::output(
            "git",
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
            Some(root),
        )
        && out.status.success()
    {
        return out
            .stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect();
    }
    let mut files = Vec::new();
    walk(root, root, &mut files);
    files
}

fn dedupe(findings: &mut Vec<Finding>) {
    let mut seen = BTreeSet::new();
    findings.retain(|f| {
        let key = if f.category == Category::Secret {
            // builtin and gitleaks often report the same secret under different rule ids
            (f.category, String::new(), f.file.clone(), f.line, None)
        } else {
            (
                f.category,
                f.rule.clone(),
                f.file.clone(),
                f.line,
                f.package.clone(),
            )
        };
        seen.insert(key)
    });
}

fn stdout_json(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn short_error(output: &std::process::Output) -> String {
    explain_docker_error(summarize_stderr(&String::from_utf8_lossy(&output.stderr)))
}

/// Pick the line that explains the failure. Docker and most CLIs print the cause first
/// and generic help ("See 'docker run --help'.") last, so prefer an error-looking line.
fn summarize_stderr(err: &str) -> String {
    let lines: Vec<&str> = err
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let is_noise = |l: &str| {
        let l = l.to_ascii_lowercase();
        l.starts_with("see '") || l.starts_with("run '") || l.contains("--help")
    };
    let chosen = lines
        .iter()
        .find(|l| {
            let lower = l.to_ascii_lowercase();
            !is_noise(l)
                && (lower.starts_with("docker:")
                    || lower.contains("error")
                    || lower.contains("fatal")
                    || lower.contains("denied")
                    || lower.contains("invalid"))
        })
        .or_else(|| lines.iter().rev().find(|l| !is_noise(l)))
        .or_else(|| lines.last())
        .copied()
        .unwrap_or("unknown error (no stderr)");
    let chosen = chosen.trim_start_matches("docker: ");
    if chosen.chars().count() > 220 {
        let short: String = chosen.chars().take(217).collect();
        format!("{short}...")
    } else {
        chosen.to_owned()
    }
}

// ---------------------------------------------------------------- scanners

fn run_gitleaks(
    runner: &Runner,
    project: &Path,
    history: bool,
    log_opts: Option<&str>,
) -> Result<Vec<Finding>> {
    let tmp = tempfile::tempdir()?;
    let (report_arg, mounts) = match runner {
        Runner::Docker(_) => (
            "/out/gitleaks.json".to_owned(),
            vec![(host_path(tmp.path()), "/out".to_owned())],
        ),
        _ => (host_path(&tmp.path().join("gitleaks.json")), vec![]),
    };
    let mode = if history && is_git_repo(project) {
        "git"
    } else {
        "dir"
    };
    let mut args: Vec<String> = vec![
        mode.into(),
        ".".into(),
        "--report-format".into(),
        "json".into(),
        "--report-path".into(),
        report_arg,
        "--redact".into(),
        "--no-banner".into(),
        "--exit-code".into(),
        "0".into(),
    ];
    if let (Some(opts), "git") = (log_opts, mode) {
        args.push(format!("--log-opts={opts}"));
    }
    // Docker runs as another user; let git read the mounted repository.
    let env = [
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "safe.directory"),
        ("GIT_CONFIG_VALUE_0", "*"),
    ];
    let output = run_tool(runner, "gitleaks", &args, project, &mounts, &env)?;
    if !output.status.success() {
        bail!("{}", short_error(&output));
    }
    let report = tmp.path().join("gitleaks.json");
    let text = fs::read_to_string(&report).unwrap_or_else(|_| "[]".to_owned());
    parse_gitleaks(&text)
}

fn run_semgrep(
    runner: &Runner,
    project: &Path,
    settings: &SecuritySettings,
) -> Result<(Vec<Finding>, usize)> {
    let mut args: Vec<String> = vec!["scan".into()];
    for rules in &settings.semgrep_rules {
        args.push("--config".into());
        args.push(rules.clone());
    }
    args.extend(["--metrics=off", "--json", "--quiet"].map(String::from));
    for pattern in &settings.ignore {
        args.push("--exclude".into());
        args.push(pattern.clone());
    }
    args.push(".".into());
    let output = run_tool(runner, "semgrep", &args, project, &[], &[])?;
    let text = stdout_json(&output);
    if text.trim().is_empty() {
        bail!("{}", short_error(&output));
    }
    parse_semgrep(&text)
}

fn run_trivy_fs(
    runner: &Runner,
    project: &Path,
    scanners: &str,
    settings: &SecuritySettings,
) -> Result<Vec<Finding>> {
    let mut args: Vec<String> = vec![
        "fs".into(),
        "--scanners".into(),
        scanners.into(),
        "--format".into(),
        "json".into(),
        "--quiet".into(),
    ];
    for pattern in &settings.ignore {
        args.push("--skip-dirs".into());
        args.push(pattern.clone());
        args.push("--skip-files".into());
        args.push(pattern.clone());
    }
    args.push(".".into());
    let mounts: Vec<(String, String)> = match (runner, trivy_cache_dir()) {
        (Runner::Docker(_), Some(cache)) => vec![(host_path(&cache), "/root/.cache/trivy".into())],
        _ => vec![],
    };
    let output = run_tool(runner, "trivy", &args, project, &mounts, &[])?;
    if !output.status.success() {
        bail!("{}", short_error(&output));
    }
    parse_trivy(&stdout_json(&output), false)
}

fn run_trivy_image(runner: &Runner, project: &Path, image: &str) -> Result<Vec<Finding>> {
    let args: Vec<String> = vec![
        "image".into(),
        "--scanners".into(),
        "vuln".into(),
        "--format".into(),
        "json".into(),
        "--quiet".into(),
        image.into(),
    ];
    let mut mounts = vec![];
    if matches!(runner, Runner::Docker(_)) {
        mounts.push((
            "/var/run/docker.sock".to_owned(),
            "/var/run/docker.sock".to_owned(),
        ));
        if let Some(cache) = trivy_cache_dir() {
            mounts.push((host_path(&cache), "/root/.cache/trivy".into()));
        }
    }
    let output = run_tool(runner, "trivy", &args, project, &mounts, &[])?;
    if !output.status.success() {
        bail!("{}", short_error(&output));
    }
    parse_trivy(&stdout_json(&output), true)
}

// ---------------------------------------------------------------- orchestration

pub fn scan(ui: &dyn Ui, project: &Path, options: &ScanOptions) -> Result<ScanReport> {
    let settings = &options.settings;
    let ignore = ignore_set(&settings.ignore)?;
    let tools = resolve_tools(settings, options.allow_docker);
    let mut runs = Vec::new();
    let mut findings = Vec::new();

    let start = |category: &str, tool: &str| {
        ui.step_started(StepKind::Scanner, format!("{category}/{tool}"));
    };
    let mut record = |category: &'static str,
                      tool: &'static str,
                      runner: &Runner,
                      result: Result<Vec<Finding>>| {
        let run = match result {
            Ok(found) => {
                let run = ScannerRun {
                    category,
                    tool,
                    mode: runner.mode(),
                    outcome: format!("ok ({} findings)", found.len()),
                };
                findings.extend(found);
                run
            }
            Err(error) => ScannerRun {
                category,
                tool,
                mode: runner.mode(),
                outcome: not_run_outcome(runner, tool, &error),
            },
        };
        ui.step_finished(
            StepKind::Scanner,
            format!("{category}/{tool}"),
            !run.did_not_run(),
        );
        ui.event(Event::ScannerStatus { run: run.clone() });
        runs.push(run);
    };

    if options.wants(ScanKind::Secrets) && settings.secrets {
        let files: Vec<String> = project_files(project)
            .into_iter()
            .filter(|f| !ignore.is_match(f))
            .collect();
        start("secrets", "builtin");
        record(
            "secrets",
            "builtin",
            &Runner::Native,
            Ok(secrets::scan_files(project, &files)),
        );
        start("secrets", "gitleaks");
        let result = run_gitleaks(&tools.gitleaks, project, options.history, None);
        record("secrets", "gitleaks", &tools.gitleaks, result);
    }
    if options.wants(ScanKind::Code) && settings.sast {
        let mut semgrep_errors = 0;
        start("code", "semgrep");
        let result = run_semgrep(&tools.semgrep, project, settings).map(|(f, errors)| {
            semgrep_errors = errors;
            f
        });
        record("code", "semgrep", &tools.semgrep, result);
        if semgrep_errors > 0 {
            ui.warn(format!(
                "Semgrep reported {semgrep_errors} parse/rule errors (some files may not be fully analysed)."
            ));
        }
    }
    // Separate runs: config checks are bundled with Trivy and keep working offline even
    // when the vulnerability database cannot be downloaded.
    if options.wants(ScanKind::Deps) && settings.dependencies {
        start("deps", "trivy");
        let result = run_trivy_fs(&tools.trivy, project, "vuln", settings);
        record("deps", "trivy", &tools.trivy, result);
    }
    if options.wants(ScanKind::Config) && settings.iac {
        start("config", "trivy");
        let result = run_trivy_fs(&tools.trivy, project, "misconfig", settings);
        record("config", "trivy", &tools.trivy, result);
    }
    if let Some(image) = &options.image {
        start("container", "trivy");
        let result = run_trivy_image(&tools.trivy, project, image);
        record("container", "trivy", &tools.trivy, result);
    }

    findings.retain(|f| f.file.as_deref().is_none_or(|file| !ignore.is_match(file)));
    // Prefer gitleaks over the built-in detector for the same secret (it knows the commit).
    findings.sort_by_key(|f| f.scanner == "builtin");
    dedupe(&mut findings);
    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then(a.category.cmp(&b.category))
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    let passed = !findings.iter().any(|f| f.severity >= settings.fail_on);
    Ok(ScanReport {
        project: host_path(project),
        fail_on: settings.fail_on,
        passed,
        scanners: runs,
        findings,
    })
}

/// Settings from gitpilot.toml when present, otherwise secure defaults.
pub fn settings_for(project: &Path) -> Result<SecuritySettings> {
    if config::pipeline_file(project).exists() {
        let settings = config::read_pipeline(project)?.security;
        settings.validate()?;
        Ok(settings)
    } else {
        Ok(SecuritySettings::default())
    }
}

/// A `gitpilot scan` request (the CLI flags).
#[derive(Debug, Clone)]
pub struct ScanRequest {
    pub path: PathBuf,
    /// Overrides `[security] fail_on` from gitpilot.toml.
    pub fail_on: Option<Severity>,
    pub only: Vec<ScanKind>,
    pub no_history: bool,
    pub no_docker: bool,
    pub image: Option<String>,
}

impl ScanRequest {
    /// Full scan with project settings (what `gitpilot scan` does with no flags).
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            fail_on: None,
            only: vec![],
            no_history: false,
            no_docker: false,
            image: None,
        }
    }
}

/// Run a scan with project settings. Always returns the report (check `passed`, or call
/// [`enforce_gate`]); errors only when the scan itself cannot run.
pub fn run(ui: &dyn Ui, request: ScanRequest) -> Result<ScanReport> {
    let project = util::project_path(Some(request.path))?;
    let mut settings = settings_for(&project)?;
    if let Some(level) = request.fail_on {
        settings.fail_on = level;
    }
    scan(
        ui,
        &project,
        &ScanOptions {
            settings,
            only: request.only,
            history: !request.no_history,
            allow_docker: !request.no_docker,
            image: request.image,
        },
    )
}

/// [`SecurityGateFailed`] when the report did not pass.
pub fn enforce_gate(report: &ScanReport) -> Result<()> {
    if !report.passed {
        return Err(SecurityGateFailed {
            report: report.clone(),
        }
        .into());
    }
    Ok(())
}

pub fn write_json(report: &ScanReport, path: &Path) -> Result<()> {
    fs::write(path, serde_json::to_string_pretty(report)?)
        .with_context(|| format!("Cannot write {}", path.display()))
}

/// One external scanner's availability (`gitpilot scan --tools`).
#[derive(Debug, Clone, Serialize)]
pub struct ToolStatus {
    pub name: &'static str,
    /// "native" / "docker <image>"; `None` when it cannot run (missing or engine down).
    pub mode: Option<String>,
    /// True when it would run through Docker but the engine is not running.
    pub engine_down: bool,
    /// Install hint, or [`DOCKER_RESTART_HINT`] when `engine_down`.
    pub install_hint: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolsReport {
    /// Docker engine usable (same as `docker_state == Available`).
    pub docker: bool,
    pub docker_state: DockerState,
    pub tools: Vec<ToolStatus>,
}

/// Which scanners are installed / available through Docker. `path` selects the project
/// whose `[security.images]` are used.
pub fn tools(path: Option<PathBuf>) -> Result<ToolsReport> {
    let settings = match path {
        Some(p) => settings_for(&util::project_path(Some(p))?)?,
        None => SecuritySettings::default(),
    };
    let docker_state = docker_state();
    let resolved = resolve_with(&settings, docker_state, |program, version_arg| {
        native_available(program, version_arg)
    });
    Ok(ToolsReport {
        docker: docker_state == DockerState::Available,
        docker_state,
        tools: tool_statuses(&resolved),
    })
}

fn tool_statuses(resolved: &Tools) -> Vec<ToolStatus> {
    [
        ("gitleaks", &resolved.gitleaks),
        ("semgrep", &resolved.semgrep),
        ("trivy", &resolved.trivy),
    ]
    .into_iter()
    .map(|(name, runner)| ToolStatus {
        name,
        mode: match runner {
            Runner::Missing | Runner::DockerDown(_) => None,
            other => Some(other.mode()),
        },
        engine_down: matches!(runner, Runner::DockerDown(_)),
        install_hint: if matches!(runner, Runner::DockerDown(_)) {
            DOCKER_RESTART_HINT
        } else {
            install_hint(name)
        },
    })
    .collect()
}

// ---------------------------------------------------------------- push / publish gates

fn block_on_secrets(ui: &dyn Ui, findings: Vec<Finding>, scope: SecretScope) -> Result<()> {
    if findings.is_empty() {
        return Ok(());
    }
    let blocked = SecretsBlocked::new(findings, scope == SecretScope::UnpushedCommits);
    ui.event(Event::SecretFindings {
        scope,
        findings: blocked.findings.clone(),
        blocking: blocked.blocking,
    });
    if blocked.blocking > 0 {
        return Err(blocked.into());
    }
    Ok(())
}

/// Built-in secret scan of the files currently staged for commit.
pub fn gate_staged(ui: &dyn Ui, project: &Path) -> Result<()> {
    let ignore = ignore_set(&settings_for(project).map(|s| s.ignore).unwrap_or_default())?;
    let out = process::output(
        "git",
        &[
            "diff",
            "--cached",
            "--name-only",
            "--diff-filter=ACMR",
            "-z",
        ],
        Some(project),
    )?;
    let files: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).to_string())
        .filter(|f| !ignore.is_match(f))
        .collect();
    ui.step_started(StepKind::SecretScanStaged, "Secret scan of staged files");
    let findings = secrets::scan_files(project, &files);
    let result = block_on_secrets(ui, findings, SecretScope::StagedFiles);
    ui.step_finished(
        StepKind::SecretScanStaged,
        "Secret scan of staged files",
        result.is_ok(),
    );
    result
}

/// gitleaks scan of commits about to be pushed (`range` like `origin/main..HEAD`, or full
/// history for a first push). Runs only when gitleaks is installed natively, so pushes
/// stay fast. Returns whether the history was scanned.
pub fn gate_history(ui: &dyn Ui, project: &Path, range: Option<&str>) -> Result<bool> {
    if !native_available("gitleaks", "version") {
        ui.info("Note: install gitleaks to also scan commit history before each push.");
        return Ok(false);
    }
    ui.step_started(
        StepKind::SecretScanHistory,
        "Secret scan of commits to push",
    );
    let result = run_gitleaks(&Runner::Native, project, true, range)
        .and_then(|findings| block_on_secrets(ui, findings, SecretScope::UnpushedCommits));
    ui.step_finished(
        StepKind::SecretScanHistory,
        "Secret scan of commits to push",
        result.is_ok(),
    );
    result.map(|()| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GITLEAKS: &str = r#"[{"RuleID":"github-pat","Description":"Uncovered a GitHub Personal Access Token, potentially leading to unauthorized access.","StartLine":2,"File":"settings.py","Commit":"01c94bdc82fb60d4ad86c5a812077632b494f69d","Secret":"REDACTED"}]"#;

    const SEMGREP: &str = r#"{"results":[
      {"check_id":"tmp.rules.python-sqli-concat","path":"app.py","start":{"line":5},"extra":{"severity":"ERROR","message":"SQL built by string concatenation","metadata":{}}},
      {"check_id":"tmp.rules.subprocess-shell-true","path":"./app.py","start":{"line":7},"extra":{"severity":"WARNING","message":"subprocess with shell=True"}}
    ],"errors":[]}"#;

    const TRIVY: &str = r#"{"Results":[
      {"Target":"requirements.txt","Class":"lang-pkgs","Type":"pip","Vulnerabilities":[
        {"VulnerabilityID":"CVE-2018-1000656","PkgName":"flask","InstalledVersion":"0.12.2","FixedVersion":"0.12.3","Severity":"HIGH","Title":"flask: Denial of Service via crafted JSON file"}]},
      {"Target":"Dockerfile","Class":"config","Type":"dockerfile","Misconfigurations":[
        {"ID":"DS-0002","Title":"Image user should not be 'root'","Severity":"HIGH","Status":"FAIL","Resolution":"Add 'USER <non root user name>' line to the Dockerfile","CauseMetadata":{}},
        {"ID":"DS-0026","Title":"No HEALTHCHECK defined","Severity":"LOW","Status":"PASS","CauseMetadata":{}}]}
    ]}"#;

    #[test]
    fn parses_gitleaks() {
        let f = parse_gitleaks(GITLEAKS).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].severity, Severity::Critical);
        assert_eq!(f[0].location(), "settings.py:2");
        assert!(f[0].title.contains("commit 01c94bdc"));
    }

    #[test]
    fn parses_semgrep_severity_and_paths() {
        let (f, errors) = parse_semgrep(SEMGREP).unwrap();
        assert_eq!(errors, 0);
        assert_eq!(f[0].severity, Severity::High);
        assert_eq!(f[0].rule, "python-sqli-concat");
        assert_eq!(f[1].severity, Severity::Medium);
        assert_eq!(f[1].file.as_deref(), Some("app.py"));
    }

    #[test]
    fn parses_trivy_vulns_and_failed_misconfigs_only() {
        let f = parse_trivy(TRIVY, false).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(f[0].category, Category::Dependency);
        assert_eq!(f[0].package.as_deref(), Some("flask@0.12.2"));
        assert_eq!(f[0].fix.as_deref(), Some("Upgrade to 0.12.3"));
        assert_eq!(f[1].category, Category::Config);
        assert_eq!(f[1].rule, "DS-0002");
    }

    #[test]
    fn severity_thresholds() {
        assert_eq!(Severity::High.trivy_at_or_above(), "HIGH,CRITICAL");
        assert_eq!(
            Severity::Low.trivy_at_or_above(),
            "UNKNOWN,LOW,MEDIUM,HIGH,CRITICAL"
        );
        assert_eq!(
            Severity::Medium.semgrep_at_or_above(),
            vec!["ERROR", "WARNING"]
        );
        assert!(Severity::Critical > Severity::High);
    }

    #[test]
    fn dedupes_same_secret_from_two_scanners() {
        let mut f = parse_gitleaks(GITLEAKS).unwrap();
        f.extend(secrets::scan_text(
            "settings.py",
            &format!("\nGH = 'ghp_{}'", "0123456789abcdefghijABCDEFGHIJ012345"),
        ));
        assert_eq!(f.len(), 2);
        dedupe(&mut f);
        assert_eq!(f.len(), 1);
    }

    #[test]
    fn docker_engine_down_is_not_reported_as_missing() {
        assert_eq!(classify_docker(false, || true), DockerState::Missing);
        assert_eq!(classify_docker(true, || true), DockerState::Available);
        assert_eq!(classify_docker(true, || false), DockerState::EngineDown);

        let settings = SecuritySettings::default();
        let gitleaks_native = |program: &str, _: &str| program == "gitleaks";
        let tools = resolve_with(&settings, DockerState::EngineDown, gitleaks_native);
        assert!(matches!(tools.gitleaks, Runner::Native));
        assert!(matches!(tools.semgrep, Runner::DockerDown(_)));
        let error = anyhow::anyhow!("semgrep: docker engine not running");
        let outcome = not_run_outcome(&tools.semgrep, "semgrep", &error);
        assert!(outcome.starts_with(ENGINE_DOWN_OUTCOME), "{outcome}");
        assert!(outcome.contains("wsl --shutdown"), "{outcome}");
        assert!(!outcome.contains("install"), "{outcome}");
        let run = ScannerRun {
            category: "code",
            tool: "semgrep",
            mode: tools.semgrep.mode(),
            outcome,
        };
        assert!(run.did_not_run());
        assert_eq!(run.mode, format!("docker {}", settings.images.semgrep));

        let statuses = tool_statuses(&tools);
        let semgrep = statuses.iter().find(|t| t.name == "semgrep").unwrap();
        assert!(semgrep.engine_down && semgrep.mode.is_none());
        assert_eq!(semgrep.install_hint, DOCKER_RESTART_HINT);

        // No Docker CLI at all keeps the v0.3.0 "skipped: install ..." text.
        let tools = resolve_with(&settings, DockerState::Missing, |_: &str, _: &str| false);
        let outcome = not_run_outcome(&tools.trivy, "trivy", &error);
        assert!(outcome.starts_with("skipped: install Trivy"), "{outcome}");
        let statuses = tool_statuses(&tools);
        assert!(statuses.iter().all(|t| !t.engine_down && t.mode.is_none()));
    }

    #[test]
    fn docker_errors_show_the_cause_not_the_help_hint() {
        let docker = "docker: invalid reference format: repository name must be lowercase.\n\nSee 'docker run --help'.\n";
        assert_eq!(
            summarize_stderr(docker),
            "invalid reference format: repository name must be lowercase."
        );
        let daemon = "Unable to find image 'x@sha256:ab' locally\ndocker: Error response from daemon: manifest unknown\n\nRun 'docker run --help' for more information\n";
        assert_eq!(
            summarize_stderr(daemon),
            "Error response from daemon: manifest unknown"
        );
        assert_eq!(summarize_stderr("just one line"), "just one line");
        assert_eq!(summarize_stderr(""), "unknown error (no stderr)");
    }

    #[test]
    fn docker_engine_down_gets_actionable_message() {
        let raw = "request returned Internal Server Error for API route and version http://%2F%2F.%2Fpipe%2FdockerDesktopLinuxEngine/_ping, check if the server supports the requested API version.".to_owned();
        let msg = explain_docker_error(raw);
        assert!(msg.starts_with("Docker engine is not running"));
        assert_eq!(
            explain_docker_error("manifest unknown".to_owned()),
            "manifest unknown"
        );
    }

    #[test]
    fn ignore_globs_match_directories() {
        let set = ignore_set(&["tests/fixtures/**".to_owned(), "*.min.js".to_owned()]).unwrap();
        assert!(set.is_match("tests/fixtures/keys.txt"));
        assert!(set.is_match("tests/fixtures"));
        assert!(set.is_match("app.min.js"));
        assert!(!set.is_match("src/main.rs"));
    }
}
