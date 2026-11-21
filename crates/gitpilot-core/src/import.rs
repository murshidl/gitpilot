//! `project import`: onboard an existing project.
//!
//! 1. [`analyze`] is read-only and returns a typed [`HealthReport`] (technology, scripts,
//!    existing CI, git state, monorepo signals, risks). Any ✗ check blocks applying.
//! 2. [`propose`] shows exactly what would be written (gitpilot.toml + workflow YAML and,
//!    for take-over, the workflow files that would be removed).
//! 3. [`apply`] writes ONLY GitPilot-owned files on a new branch `gitpilot/setup` created
//!    from `origin/<default>`, commits through the staged secret gate, pushes the branch
//!    through the history gate and opens a pull request. It never pushes the default
//!    branch and never force-pushes. A folder without git (or without origin) is
//!    published instead (existing publish flow, private by default).
//! 4. [`pr_status`] / [`merge`]: checks of that PR; squash-merge only when green and
//!    after a [`ConfirmKind::MergePr`] confirmation.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{self, PipelineConfig};
use crate::github::{self, PublishResult};
use crate::pipeline::{self, PinStatus};
use crate::project::{self, ProjectKind};
use crate::scan::{self, Finding, Severity};
use crate::types::Visibility;
use crate::ui::{ConfirmKind, Event, StepKind, Ui, UiExt};
use crate::{auth, git, process, secrets, security, util};

/// Branch every import pull request uses.
pub const SETUP_BRANCH: &str = "gitpilot/setup";
pub const WORKFLOW_FILE: &str = ".github/workflows/gitpilot.yml";
pub const CONFIG_FILE: &str = "gitpilot.toml";
const BIG_FILE: u64 = 100 * 1024 * 1024;
const LARGE_FILE: u64 = 50 * 1024 * 1024;

/// What happens to CI workflows the project already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum CiMode {
    /// Write no workflow (gitpilot.toml only); existing workflows keep running.
    Keep,
    /// Add gitpilot.yml next to the existing workflows.
    #[default]
    SideBySide,
    /// Add gitpilot.yml and remove the other workflow files in the same PR.
    TakeOver,
}

impl std::fmt::Display for CiMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            CiMode::Keep => "keep",
            CiMode::SideBySide => "side-by-side",
            CiMode::TakeOver => "take-over",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Warn,
    /// Blocks applying.
    Fail,
}

/// One ✓ / ⚠ / ✗ line of the report.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub level: Level,
    pub title: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScriptInfo {
    pub name: String,
    pub command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkflowFile {
    /// Repository-relative path.
    pub path: String,
    /// Starts with GitPilot's marker.
    pub managed: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GitState {
    pub is_repo: bool,
    /// Inside another repository (not its root).
    pub nested: bool,
    pub has_commits: bool,
    pub branch: Option<String>,
    /// From `refs/remotes/origin/HEAD` (last fetch), if known.
    pub default_branch: Option<String>,
    pub origin: Option<String>,
    /// OWNER/NAME when origin is on github.com.
    pub github_repo: Option<String>,
    /// `git status --short` lines.
    pub dirty: Vec<String>,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    /// origin is a GitHub repository without any branch (`None` = unknown / offline).
    pub remote_empty: Option<bool>,
    /// Working-tree changes that are only CRLF/LF line endings.
    pub line_ending_files: Vec<String>,
}

/// How an import is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyRoute {
    /// GitHub repository: branch `gitpilot/setup` + pull request.
    PullRequest,
    /// No git / no origin: `git init` (if needed) + publish (private by default).
    Publish,
    /// origin is an existing but empty GitHub repository: commit and push the first
    /// branch into it ("Publish into it").
    PublishInto,
}

/// Read-only analysis of a project folder.
#[derive(Debug, Clone, Serialize)]
pub struct HealthReport {
    pub path: PathBuf,
    pub name: String,
    pub technology: Option<ProjectKind>,
    pub technology_label: String,
    pub framework: Option<String>,
    pub package_manager: Option<String>,
    pub lockfile: Option<String>,
    pub scripts: Vec<ScriptInfo>,
    pub workflows: Vec<WorkflowFile>,
    pub dockerfile: bool,
    pub compose: Vec<String>,
    pub git: GitState,
    pub monorepo: Vec<String>,
    pub has_gitpilot_config: bool,
    /// Built-in secret scan of the tracked files (redacted).
    pub secret_findings: Vec<Finding>,
    pub checks: Vec<Check>,
    /// `.gitignore` lines GitPilot would add (shown only; never written by import).
    pub gitignore_suggestions: Vec<String>,
    /// Committed build output (node_modules, dist, .next, target): Stop tracking.
    pub tracked_build_output: Vec<crate::untrack::Suggestion>,
    /// Any ✗ check (except `empty_repo`, which the publish-into route resolves).
    pub blocking: bool,
    pub route: ApplyRoute,
}

impl HealthReport {
    pub fn failed(&self) -> Vec<&Check> {
        self.checks
            .iter()
            .filter(|c| c.level == Level::Fail)
            .collect()
    }
}

/// The import cannot be applied (any ✗ in the report).
#[derive(Debug, Clone, Serialize)]
pub struct ImportBlocked {
    pub failed: Vec<Check>,
}

impl std::fmt::Display for ImportBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let titles: Vec<&str> = self.failed.iter().map(|c| c.title.as_str()).collect();
        write!(f, "Import blocked: {}", titles.join("; "))
    }
}

impl std::error::Error for ImportBlocked {}

// ------------------------------------------------------------------ analysis

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn read_lower(path: &Path) -> String {
    fs::read_to_string(path)
        .map(|t| t.to_ascii_lowercase())
        .unwrap_or_default()
}

fn node_framework(package: &Value) -> Option<&'static str> {
    let has = |name: &str| {
        ["dependencies", "devDependencies"]
            .iter()
            .any(|section| package[section].get(name).is_some())
    };
    [
        ("next", "Next.js"),
        ("nuxt", "Nuxt"),
        ("@sveltejs/kit", "SvelteKit"),
        ("astro", "Astro"),
        ("@angular/core", "Angular"),
        ("@remix-run/react", "Remix"),
        ("@nestjs/core", "NestJS"),
        ("react-scripts", "Create React App"),
        ("vite", "Vite"),
        ("express", "Express"),
        ("fastify", "Fastify"),
    ]
    .iter()
    .find(|(dep, _)| has(dep))
    .map(|(_, label)| *label)
}

fn rust_framework(cargo: &str) -> Option<&'static str> {
    [
        ("tauri", "Tauri"),
        ("axum", "Axum"),
        ("actix-web", "Actix Web"),
        ("rocket", "Rocket"),
        ("leptos", "Leptos"),
    ]
    .iter()
    .find(|(dep, _)| {
        cargo.lines().any(|l| {
            l.trim_start().starts_with(&format!("{dep} "))
                || l.trim_start().starts_with(&format!("{dep}="))
                || l.trim_start().starts_with(&format!("{dep}."))
        })
    })
    .map(|(_, label)| *label)
}

fn python_framework(text: &str) -> Option<&'static str> {
    [
        ("django", "Django"),
        ("fastapi", "FastAPI"),
        ("flask", "Flask"),
        ("streamlit", "Streamlit"),
    ]
    .iter()
    .find(|(dep, _)| text.contains(dep))
    .map(|(_, label)| *label)
}

fn first_existing(root: &Path, names: &[(&'static str, &'static str)]) -> Option<(String, String)> {
    names
        .iter()
        .find(|(file, _)| root.join(file).is_file())
        .map(|(file, manager)| ((*manager).to_owned(), (*file).to_owned()))
}

fn has_file_matching(root: &Path, depth: usize, predicate: &dyn Fn(&str, &str) -> bool) -> bool {
    fn visit(dir: &Path, rel: &str, depth: usize, predicate: &dyn Fn(&str, &str) -> bool) -> bool {
        let Ok(entries) = fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if path.is_dir() {
                if depth > 0
                    && !matches!(
                        name.as_str(),
                        ".git"
                            | "node_modules"
                            | "target"
                            | ".venv"
                            | "venv"
                            | "dist"
                            | "build"
                            | ".next"
                    )
                    && visit(&path, &child, depth - 1, predicate)
                {
                    return true;
                }
            } else if predicate(&child, &name) {
                return true;
            }
        }
        false
    }
    visit(root, "", depth, predicate)
}

fn count_files_named(root: &Path, file: &str, depth: usize) -> usize {
    fn visit(dir: &Path, file: &str, depth: usize, count: &mut usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if path.is_dir() {
                if depth > 0
                    && !matches!(
                        name.as_str(),
                        ".git" | "node_modules" | "target" | ".venv" | "venv" | "dist" | ".next"
                    )
                {
                    visit(&path, file, depth - 1, count);
                }
            } else if name == file {
                *count += 1;
            }
        }
    }
    let mut count = 0;
    visit(root, file, depth, &mut count);
    count
}

fn github_repo(origin: &str) -> Option<String> {
    let url = origin.trim().trim_end_matches('/');
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?;
    let rest = rest.trim_end_matches(".git");
    let mut parts = rest.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || util::valid_name(owner).is_err() || util::valid_name(name).is_err()
    {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

fn git_state(path: &Path) -> GitState {
    let mut state = GitState::default();
    let top = process::output("git", &["rev-parse", "--show-toplevel"], Some(path));
    let Ok(top) = top else {
        return state;
    };
    if !top.status.success() {
        return state;
    }
    let root = String::from_utf8_lossy(&top.stdout).trim().to_owned();
    let same = match (
        dunce::canonicalize(Path::new(&root)),
        dunce::canonicalize(path),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        state.nested = true;
        return state;
    }
    state.is_repo = true;
    state.has_commits = git::has_commits(path);
    state.branch = git::current_branch(path).ok();
    state.origin = git::origin(path).ok().flatten();
    state.github_repo = git::origin_config_url(path)
        .as_deref()
        .and_then(github_repo)
        .or_else(|| state.origin.as_deref().and_then(github_repo));
    state.default_branch = git::origin_default_branch(path);
    state.dirty = git::dirty_files(path).unwrap_or_default();
    if !state.dirty.is_empty() {
        state.line_ending_files = git::eol_only_changes(path).unwrap_or_default();
    }
    if state.github_repo.is_some() {
        state.remote_empty = git::remote_has_branches(path).map(|has| !has);
    }
    if let Some(branch) = &state.branch
        && let Some((ahead, behind)) = git::ahead_behind(path, branch)
    {
        state.ahead = Some(ahead);
        state.behind = Some(behind);
    }
    state
}

fn ok(id: &'static str, title: impl Into<String>) -> Check {
    Check {
        id,
        level: Level::Ok,
        title: title.into(),
        detail: None,
    }
}
fn warn(id: &'static str, title: impl Into<String>, detail: Option<String>) -> Check {
    Check {
        id,
        level: Level::Warn,
        title: title.into(),
        detail,
    }
}
fn fail(id: &'static str, title: impl Into<String>, detail: Option<String>) -> Check {
    Check {
        id,
        level: Level::Fail,
        title: title.into(),
        detail,
    }
}

use crate::pipeline::NPM_DEFAULT_TEST;

/// Read-only analysis. Nothing is written (git runs with `--no-optional-locks`, no fetch).
pub fn analyze(path: &Path) -> Result<HealthReport> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut checks = Vec::new();

    // Technology, framework, package manager, scripts.
    let technology = project::detect(&path).ok();
    let mut framework = None;
    let mut manager: Option<(String, String)> = None;
    let mut scripts = Vec::new();
    let mut has_tests = None::<bool>;
    match technology {
        Some(ProjectKind::Node) => {
            let package = read_json(&path.join("package.json")).unwrap_or(Value::Null);
            framework = node_framework(&package).map(str::to_owned);
            manager = first_existing(
                &path,
                &[
                    ("pnpm-lock.yaml", "pnpm"),
                    ("yarn.lock", "yarn"),
                    ("package-lock.json", "npm"),
                    ("npm-shrinkwrap.json", "npm"),
                    ("bun.lock", "bun"),
                    ("bun.lockb", "bun"),
                ],
            );
            if let Some(map) = package["scripts"].as_object() {
                for key in ["typecheck", "lint", "test", "build"] {
                    if let Some(command) = map.get(key).and_then(Value::as_str)
                        && !(key == "test" && command.starts_with(NPM_DEFAULT_TEST))
                    {
                        scripts.push(ScriptInfo {
                            name: key.to_owned(),
                            command: command.to_owned(),
                        });
                    }
                }
            }
            has_tests = Some(scripts.iter().any(|s| s.name == "test"));
        }
        Some(ProjectKind::Rust) => {
            framework = rust_framework(&read_lower(&path.join("Cargo.toml"))).map(str::to_owned);
            manager = first_existing(&path, &[("Cargo.lock", "cargo")]);
            has_tests = Some(
                path.join("tests").is_dir()
                    || has_file_matching(&path, 6, &|rel, name| {
                        name.ends_with(".rs")
                            && !rel.starts_with("target/")
                            && fs::read_to_string(path.join(rel))
                                .is_ok_and(|t| t.contains("#[test]") || t.contains("#[cfg(test)]"))
                    }),
            );
        }
        Some(ProjectKind::Python) => {
            let deps = format!(
                "{}\n{}",
                read_lower(&path.join("pyproject.toml")),
                read_lower(&path.join("requirements.txt"))
            );
            framework = python_framework(&deps).map(str::to_owned);
            manager = first_existing(
                &path,
                &[
                    ("uv.lock", "uv"),
                    ("poetry.lock", "poetry"),
                    ("Pipfile.lock", "pipenv"),
                    ("pdm.lock", "pdm"),
                    ("requirements.txt", "pip"),
                ],
            );
            has_tests = Some(
                path.join("tests").is_dir()
                    || has_file_matching(&path, 3, &|_, name| {
                        name.ends_with(".py")
                            && (name.starts_with("test_") || name.ends_with("_test.py"))
                    }),
            );
        }
        Some(ProjectKind::Go) => {
            manager = first_existing(&path, &[("go.sum", "go modules")]);
            has_tests = Some(has_file_matching(&path, 6, &|_, n| n.ends_with("_test.go")));
        }
        Some(ProjectKind::Dotnet) => {
            manager = first_existing(&path, &[("packages.lock.json", "nuget")]);
            has_tests = Some(has_file_matching(&path, 3, &|_, n| {
                n.ends_with(".csproj") && n.to_ascii_lowercase().contains("test")
            }));
        }
        Some(ProjectKind::Static | ProjectKind::Docker | ProjectKind::Other) | None => {}
    }
    let technology_label = match (technology, &framework) {
        (Some(kind), Some(fw)) => format!("{fw} ({kind})"),
        (Some(kind), None) => kind.to_string(),
        (None, _) => "Other (nothing to build)".to_owned(),
    };
    match technology {
        Some(_) => checks.push(ok("technology", format!("Technology: {technology_label}"))),
        None => checks.push(warn(
            "technology",
            "Nothing to build: security-only pipeline",
            Some("No Cargo.toml, package.json, pyproject.toml/requirements.txt, go.mod, .NET project, index.html or Dockerfile in the folder root. GitPilot adds a pipeline that only runs the security scans (secrets in all history, code, dependencies, config).".to_owned()),
        )),
    }
    let (package_manager, lockfile) = match manager.clone() {
        Some((m, file)) => (Some(m), Some(file)),
        None => (None, None),
    };
    let lockfile_relevant = matches!(
        technology,
        Some(ProjectKind::Node | ProjectKind::Rust | ProjectKind::Python | ProjectKind::Go)
    );
    if lockfile_relevant {
        match &lockfile {
            Some(file) if file != "requirements.txt" => checks.push(ok("lockfile", format!("Lockfile: {file}"))),
            Some(_) => checks.push(warn(
                "lockfile",
                "requirements.txt only (no lockfile)",
                Some("Pin exact versions (pip-tools, uv or poetry) for reproducible CI.".to_owned()),
            )),
            None => checks.push(warn(
                "lockfile",
                "No lockfile",
                Some("CI installs whatever versions are newest; commit a lockfile for reproducible builds and dependency scanning.".to_owned()),
            )),
        }
    }
    match has_tests {
        Some(true) => checks.push(ok("tests", "Tests found")),
        Some(false) => checks.push(warn(
            "tests",
            "No tests found",
            Some(
                "CI will only build and lint. Add tests so pull requests are actually verified."
                    .to_owned(),
            ),
        )),
        None => {}
    }

    // Existing CI, Docker.
    let mut workflows = Vec::new();
    if let Ok(entries) = fs::read_dir(path.join(".github/workflows")) {
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_file() && (file.ends_with(".yml") || file.ends_with(".yaml")) {
                let text = fs::read_to_string(entry.path()).unwrap_or_default();
                workflows.push(WorkflowFile {
                    path: format!(".github/workflows/{file}"),
                    managed: pipeline::has_marker(&text),
                });
            }
        }
    }
    workflows.sort_by(|a, b| a.path.cmp(&b.path));
    let others: Vec<&WorkflowFile> = workflows
        .iter()
        .filter(|w| w.path != WORKFLOW_FILE)
        .collect();
    if others.is_empty() {
        checks.push(ok("ci", "No existing GitHub Actions workflows"));
    } else {
        checks.push(ok(
            "ci",
            format!(
                "Existing CI: {} workflow(s) ({})",
                others.len(),
                others
                    .iter()
                    .map(|w| w.path.trim_start_matches(".github/workflows/"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
    }
    if let Some(own) = workflows.iter().find(|w| w.path == WORKFLOW_FILE)
        && !own.managed
    {
        checks.push(fail(
            "unmanaged_workflow",
            format!("{WORKFLOW_FILE} exists but is not managed by GitPilot"),
            Some("GitPilot never overwrites files without its '# managed-by: gitpilot' marker. Rename that workflow first.".to_owned()),
        ));
    }
    let has_gitpilot_config = config::pipeline_file(&path).exists();
    if has_gitpilot_config {
        match config::read_pipeline(&path) {
            Ok(_) => checks.push(warn(
                "already_configured",
                "gitpilot.toml already exists",
                Some(
                    "Its settings are kept; applying regenerates the GitPilot workflow from it."
                        .to_owned(),
                ),
            )),
            Err(e) => checks.push(fail(
                "invalid_config",
                "gitpilot.toml is invalid",
                Some(format!("{e:#}")),
            )),
        }
    }
    let dockerfile = path.join("Dockerfile").is_file();
    let compose: Vec<String> = [
        "compose.yml",
        "compose.yaml",
        "docker-compose.yml",
        "docker-compose.yaml",
    ]
    .iter()
    .filter(|f| path.join(f).is_file())
    .map(|f| (*f).to_owned())
    .collect();

    // Monorepo signals (detect + warn only; full support is Phase 5).
    let mut monorepo = Vec::new();
    for file in ["pnpm-workspace.yaml", "turbo.json", "nx.json", "lerna.json"] {
        if path.join(file).is_file() {
            monorepo.push(file.to_owned());
        }
    }
    if read_json(&path.join("package.json")).is_some_and(|p| p.get("workspaces").is_some()) {
        monorepo.push("package.json workspaces".to_owned());
    }
    if read_lower(&path.join("Cargo.toml")).contains("[workspace]") {
        monorepo.push("Cargo [workspace]".to_owned());
    }
    let packages = count_files_named(&path, "package.json", 3);
    if packages > 1 {
        monorepo.push(format!("{packages} package.json files"));
    }
    if !monorepo.is_empty() {
        checks.push(warn(
            "monorepo",
            format!("Monorepo signals: {}", monorepo.join(", ")),
            Some("GitPilot generates one pipeline for the repository root; per-app pipelines come with Phase 5.".to_owned()),
        ));
    }

    // Git state.
    let git = git_state(&path);
    let route = if git.is_repo && git.origin.is_some() && git.remote_empty == Some(true) {
        ApplyRoute::PublishInto
    } else if git.is_repo && git.origin.is_some() {
        ApplyRoute::PullRequest
    } else {
        ApplyRoute::Publish
    };
    if git.nested {
        checks.push(fail(
            "nested",
            "Folder is inside another Git repository",
            Some("Select the repository root.".to_owned()),
        ));
    } else if !git.is_repo {
        checks.push(warn(
            "no_git",
            "Not a Git repository",
            Some("Apply will run git init and publish it as a new GitHub repository, private unless you choose public (all files are reviewed first).".to_owned()),
        ));
    } else {
        if !git.has_commits {
            checks.push(warn("no_commits", "Repository has no commits yet", None));
        }
        match (&git.origin, &git.github_repo) {
            (None, _) => checks.push(warn(
                "no_origin",
                "No origin remote",
                Some("Apply will publish it as a new GitHub repository, private unless you choose public.".to_owned()),
            )),
            (Some(origin), None) => checks.push(fail(
                "origin_not_github",
                "origin is not a github.com repository",
                Some(origin.clone()),
            )),
            (Some(_), Some(repo)) => {
                checks.push(ok("origin", format!("origin: {repo}")));
                if git.remote_empty == Some(true) {
                    checks.push(fail(
                        "empty_repo",
                        format!("GitHub repository {repo} is empty (no branches)"),
                        Some(format!("A pull request needs a branch on GitHub. Use “Publish into it”: GitPilot commits this folder (you review the staged files, secret gate) and pushes it as the first branch of {repo}.")),
                    ));
                }
            }
        }
        let real_dirty: Vec<&String> = git
            .dirty
            .iter()
            .filter(|l| {
                let file = l.get(3..).unwrap_or("").trim_matches('"');
                !git.line_ending_files.iter().any(|f| f == file)
            })
            .collect();
        if !git.line_ending_files.is_empty() {
            checks.push(warn(
                "line_endings",
                format!(
                    "{} file(s) differ only in line endings (CRLF/LF): {}",
                    git.line_ending_files.len(),
                    join_some(&git.line_ending_files.iter().collect::<Vec<_>>())
                ),
                Some("Not real edits: Git converts line endings on this PC (core.autocrlf) and the repository has the other style. Fix once: add a .gitattributes with '* text=auto eol=lf' (button below), then Push to commit the normalised files.".to_owned()),
            ));
        }
        if route == ApplyRoute::PublishInto && !real_dirty.is_empty() {
            checks.push(ok(
                "dirty",
                format!(
                    "{} file(s) not committed yet: committed after you review them (Publish into it)",
                    real_dirty.len()
                ),
            ));
        } else if real_dirty.is_empty() {
            checks.push(ok(
                "clean",
                format!(
                    "{} on {}",
                    if git.line_ending_files.is_empty() {
                        "Working tree clean"
                    } else {
                        "No real uncommitted changes (only line endings)"
                    },
                    git.branch.as_deref().unwrap_or("(detached HEAD)")
                ),
            ));
        } else {
            checks.push(fail(
                "dirty",
                format!("Working tree has {} uncommitted change(s)", real_dirty.len()),
                Some("Commit or stash them first. GitPilot applies its setup on a separate branch and never touches your work.".to_owned()),
            ));
        }
        if let Some(behind) = git.behind.filter(|b| *b > 0) {
            checks.push(warn(
                "behind",
                format!("Branch is {behind} commit(s) behind origin (as of the last fetch)"),
                Some("The setup branch is created from origin's default branch, so this does not block.".to_owned()),
            ));
        }
        if let (Some(branch), Some(default)) = (&git.branch, &git.default_branch)
            && branch != default
        {
            checks.push(warn(
                "not_default_branch",
                format!("Checked out {branch}; the setup branch is based on {default}"),
                None,
            ));
        }
    }

    // Risks in the files that would be on GitHub.
    let files = if git.is_repo {
        git::tracked_files(&path).unwrap_or_default()
    } else {
        would_commit(&path).unwrap_or_else(|| scan::project_files(&path))
    };
    let mut sensitive = Vec::new();
    let mut big = Vec::new();
    let mut large = Vec::new();
    for rel in &files {
        if security::unsafe_filename(rel) {
            sensitive.push(rel.clone());
        }
        if let Ok(meta) = fs::metadata(path.join(rel)) {
            if meta.len() > BIG_FILE {
                big.push(rel.clone());
            } else if meta.len() > LARGE_FILE {
                large.push(rel.clone());
            }
        }
    }
    let scope = if git.is_repo {
        "tracked"
    } else {
        "not ignored"
    };
    let env_files: Vec<&String> = sensitive
        .iter()
        .filter(|f| {
            let name = f
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(f)
                .to_ascii_lowercase();
            name == ".env" || name.starts_with(".env.")
        })
        .collect();
    if !env_files.is_empty() {
        let detail = if git.is_repo {
            "Untrack them (git rm --cached), rotate their secrets and clean history before GitPilot sets up CI."
        } else {
            "They would be uploaded: .gitignore does not exclude them. Add GitPilot's .gitignore rules (keeps .env.example), then Re-analyze. Nothing is uploaded yet."
        };
        checks.push(fail(
            "tracked_env",
            format!(
                "{} {scope} .env file(s): {}",
                env_files.len(),
                join_some(&env_files)
            ),
            Some(detail.to_owned()),
        ));
    }
    let other_sensitive: Vec<&String> = sensitive
        .iter()
        .filter(|f| !env_files.contains(f))
        .collect();
    if !other_sensitive.is_empty() {
        checks.push(fail(
            "sensitive_files",
            format!("Sensitive {scope} file(s): {}", join_some(&other_sensitive)),
            Some(
                "Keys, certificates and credential files must not be in the repository.".to_owned(),
            ),
        ));
    }
    let tracked_build_output: Vec<crate::untrack::Suggestion> = if git.is_repo {
        crate::untrack::suggest_from(&files)
            .into_iter()
            .filter(|s| s.kind == "build_output")
            .collect()
    } else {
        Vec::new()
    };
    if !tracked_build_output.is_empty() {
        checks.push(warn(
            "build_output_tracked",
            format!(
                "Build output committed: {}",
                tracked_build_output
                    .iter()
                    .map(|s| format!("{} ({} files)", s.path, s.files))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Some("It bloats the repository and CI. Stop tracking removes it from Git (it stays on disk) and adds .gitignore rules; commit + push afterwards.".to_owned()),
        ));
    }
    // Typos of .env (".en", ".evn", "env") slip past .gitignore and the name screen.
    let lookalikes: Vec<&String> = files
        .iter()
        .filter(|f| {
            let name = f
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(f)
                .to_ascii_lowercase();
            ENV_LOOKALIKES.contains(&name.as_str())
        })
        .collect();
    if !lookalikes.is_empty() {
        checks.push(warn(
            "env_lookalike",
            format!("Possible misnamed .env file(s): {}", join_some(&lookalikes)),
            Some("Check what is inside. If it holds settings or secrets, rename it to .env (ignored) or delete it.".to_owned()),
        ));
    }
    if sensitive.is_empty() {
        checks.push(ok(
            "sensitive_files",
            format!("No .env, key or credential files ({scope})"),
        ));
    }
    if !big.is_empty() {
        checks.push(fail(
            "big_files",
            format!(
                "File(s) over 100 MiB: {}",
                join_some(&big.iter().collect::<Vec<_>>())
            ),
            Some("GitHub rejects them; use Git LFS or another store.".to_owned()),
        ));
    }
    if !large.is_empty() {
        checks.push(warn(
            "large_files",
            format!(
                "File(s) over 50 MiB: {}",
                join_some(&large.iter().collect::<Vec<_>>())
            ),
            None,
        ));
    }
    let ignore = scan::ignore_set(
        &scan::settings_for(&path)
            .map(|s| s.ignore)
            .unwrap_or_default(),
    )?;
    let scanned: Vec<String> = files.into_iter().filter(|f| !ignore.is_match(f)).collect();
    let secret_findings = secrets::scan_files(&path, &scanned);
    let blocking_secrets = secret_findings
        .iter()
        .filter(|f| f.severity >= Severity::High)
        .count();
    if blocking_secrets > 0 {
        let first = secret_findings
            .iter()
            .find(|f| f.severity >= Severity::High)
            .map(|f| format!("{} {}", f.location(), f.title));
        checks.push(fail(
            "secrets",
            format!("{blocking_secrets} secret(s) in {scope} files"),
            first.map(|f| format!("{f}. Remove, rotate, and clean history; for a documented test fixture add '{}' on that line.", secrets::ALLOW_MARKER)),
        ));
    } else if !secret_findings.is_empty() {
        checks.push(warn(
            "secrets",
            format!(
                "{} possible secret(s) below HIGH in {scope} files",
                secret_findings.len()
            ),
            None,
        ));
    } else {
        checks.push(ok(
            "secrets",
            format!("No secrets found in {} {scope} file(s)", scanned.len()),
        ));
    }

    let gitignore_suggestions = gitignore_suggestions(&path);
    if !gitignore_suggestions.is_empty() {
        checks.push(warn(
            "gitignore",
            format!(
                ".gitignore lacks {} GitPilot baseline rule(s)",
                gitignore_suggestions.len()
            ),
            Some(format!(
                "Suggested additions (not written): {}",
                gitignore_suggestions.join(" ")
            )),
        ));
    }

    let blocking = checks.iter().any(|c| {
        c.level == Level::Fail && !(c.id == "empty_repo" && route == ApplyRoute::PublishInto)
    });
    Ok(HealthReport {
        path,
        name,
        technology,
        technology_label,
        framework,
        package_manager,
        lockfile,
        scripts,
        workflows,
        dockerfile,
        compose,
        git,
        monorepo,
        has_gitpilot_config,
        secret_findings,
        checks,
        gitignore_suggestions,
        tracked_build_output,
        blocking,
        route,
    })
}

fn join_some(items: &[&String]) -> String {
    let mut text = items
        .iter()
        .take(5)
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if items.len() > 5 {
        text.push_str(&format!(" (+{} more)", items.len() - 5));
    }
    text
}

/// Names that look like a mistyped `.env`.
const ENV_LOOKALIKES: &[&str] = &[
    ".en", ".ev", ".evn", ".nev", ".enb", ".emv", ".env_", ".env-", "env", "_env", "dotenv",
    ".dotenv",
];

/// Files `git init` + `git add -A` would pick up in a folder that is not a repository yet
/// (honours its `.gitignore` files and the user's global excludes). Uses a throw-away git
/// directory outside the project, so the folder itself is not touched. `None` if git fails.
fn would_commit(path: &Path) -> Option<Vec<String>> {
    let tmp = tempfile::tempdir().ok()?;
    let git_dir = tmp.path().join("probe.git");
    let init = process::output(
        "git",
        &["init", "-q", "--bare", &git_dir.to_string_lossy()],
        None,
    )
    .ok()?;
    if !init.status.success() {
        return None;
    }
    let out = process::output(
        "git",
        &[
            "--git-dir",
            &git_dir.to_string_lossy(),
            "--work-tree",
            &path.to_string_lossy(),
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        Some(path),
    )
    .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect(),
    )
}

/// Appends the missing GitPilot baseline rules to `.gitignore` (created if missing; existing
/// lines and line endings kept). `dist/` and `build/` are skipped when such a folder exists,
/// because it may be source rather than build output. Returns the rules added.
pub fn add_gitignore_rules(path: &Path) -> Result<Vec<String>> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let rules = gitignore_rules_to_add(&path);
    append_gitignore(&path, &rules)?;
    Ok(rules)
}

/// Missing baseline rules, minus `dist/` / `build/` when such a folder exists (it may be
/// source rather than build output).
fn gitignore_rules_to_add(path: &Path) -> Vec<String> {
    gitignore_suggestions(path)
        .into_iter()
        .filter(|r| {
            !(matches!(r.as_str(), "dist/" | "build/")
                && path.join(r.trim_end_matches('/')).is_dir())
        })
        .collect()
}

/// Appends `rules` under a GitPilot header (existing lines and line endings kept).
fn append_gitignore(path: &Path, rules: &[String]) -> Result<()> {
    if rules.is_empty() {
        return Ok(());
    }
    let file = path.join(".gitignore");
    let existing = fs::read_to_string(&file).unwrap_or_default();
    let eol = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut text = existing.clone();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push_str(eol);
    }
    if !text.is_empty() {
        text.push_str(eol);
    }
    text.push_str(
        "# GitPilot baseline (added by GitPilot: keeps secrets and build output off GitHub)",
    );
    text.push_str(eol);
    for rule in rules {
        text.push_str(rule);
        text.push_str(eol);
    }
    fs::write(&file, text).with_context(|| format!("Could not write {}", file.display()))
}

/// Baseline rules missing from `.gitignore`.
pub fn gitignore_suggestions(path: &Path) -> Vec<String> {
    let existing = fs::read_to_string(path.join(".gitignore")).unwrap_or_default();
    let have: Vec<&str> = existing.lines().map(str::trim).collect();
    security::DEFAULT_IGNORE
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !have.contains(l))
        .map(str::to_owned)
        .collect()
}

// ------------------------------------------------------------------ proposal

/// Exactly what [`apply`] would write.
#[derive(Debug, Clone, Serialize)]
pub struct Proposal {
    pub mode: CiMode,
    pub route: ApplyRoute,
    /// gitpilot.toml content.
    pub config_toml: String,
    /// Generated workflow (`None` in keep mode).
    pub workflow_yaml: Option<String>,
    /// Files written (repository-relative).
    pub writes: Vec<String>,
    /// Workflow files removed (take-over only).
    pub deletions: Vec<String>,
    /// Baseline rules appended to `.gitignore` in the setup pull request (pull request
    /// route only: the user's folder is never changed outside GitPilot's branch).
    pub gitignore_additions: Vec<String>,
    pub branch: String,
    /// Base branch of the pull request (`None` for the publish route).
    pub base: Option<String>,
    pub pins: Vec<PinStatus>,
    pub warnings: Vec<String>,
}

fn proposal_settings(path: &Path, base: &str) -> Result<PipelineConfig> {
    if config::pipeline_file(path).exists() {
        return config::read_pipeline(path);
    }
    // Unknown technology: security-only pipeline.
    let kind = project::detect(path).unwrap_or(ProjectKind::Other);
    let name = path
        .file_name()
        .context("Invalid project path")?
        .to_string_lossy()
        .into_owned();
    Ok(PipelineConfig {
        name,
        kind,
        default_branch: base.to_owned(),
        ci: Some(pipeline::detect_ci(path, kind)),
        ..PipelineConfig::default()
    })
}

/// Build the proposal for the files currently checked out in `path`.
pub fn propose(ui: &dyn Ui, path: &Path, mode: CiMode) -> Result<Proposal> {
    propose_with(ui, path, mode, &pipeline::gh_resolve)
}

pub fn propose_with(
    ui: &dyn Ui,
    path: &Path,
    mode: CiMode,
    resolve: pipeline::Resolver,
) -> Result<Proposal> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let report = analyze(&path)?;
    let base = report
        .git
        .default_branch
        .clone()
        .or_else(|| report.git.branch.clone())
        .unwrap_or_else(|| "main".to_owned());
    build_proposal(
        ui,
        &path,
        mode,
        report.route,
        &base,
        &report.workflows,
        resolve,
    )
}

fn build_proposal(
    ui: &dyn Ui,
    path: &Path,
    mode: CiMode,
    route: ApplyRoute,
    base: &str,
    workflows: &[WorkflowFile],
    resolve: pipeline::Resolver,
) -> Result<Proposal> {
    let mut settings = proposal_settings(path, base)?;
    let mut warnings = Vec::new();
    let mut workflow_yaml = None;
    if mode != CiMode::Keep {
        if settings.pin_actions {
            warnings = pipeline::pin_actions_with(&mut settings, false, resolve);
        }
        let yaml = pipeline::generate(ui, path, &settings)?;
        settings.managed = true;
        settings.workflow_hash = pipeline::content_hash(&yaml);
        workflow_yaml = Some(yaml);
    }
    let config_toml = toml::to_string_pretty(&settings)?;
    let mut writes = vec![CONFIG_FILE.to_owned()];
    if workflow_yaml.is_some() {
        writes.push(WORKFLOW_FILE.to_owned());
    }
    let gitignore_additions = if route == ApplyRoute::PullRequest {
        gitignore_rules_to_add(path)
    } else {
        Vec::new()
    };
    if !gitignore_additions.is_empty() {
        writes.push(".gitignore".to_owned());
    }
    let deletions = if mode == CiMode::TakeOver {
        workflows
            .iter()
            .filter(|w| w.path != WORKFLOW_FILE)
            .map(|w| w.path.clone())
            .collect()
    } else {
        Vec::new()
    };
    let pins = pipeline::required_actions(settings.kind)
        .into_iter()
        .map(|action| PinStatus {
            action: action.to_owned(),
            sha: settings.actions.get(action).cloned(),
        })
        .collect();
    Ok(Proposal {
        mode,
        route,
        config_toml,
        workflow_yaml,
        writes,
        deletions,
        gitignore_additions,
        branch: SETUP_BRANCH.to_owned(),
        base: (route == ApplyRoute::PullRequest).then(|| base.to_owned()),
        pins,
        warnings,
    })
}

// ------------------------------------------------------------------ apply

/// Typed state of a pull request (`gh pr view`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PrCheck {
    pub name: String,
    /// queued / in_progress / completed (lowercase).
    pub status: String,
    /// success / failure / ... (empty while running).
    pub conclusion: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    /// No checks reported (yet).
    None,
    Pending,
    Success,
    Failure,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrInfo {
    pub repository: String,
    pub number: u64,
    pub url: String,
    /// OPEN / MERGED / CLOSED.
    pub state: String,
    pub title: String,
    pub head: String,
    pub base: String,
    /// MERGEABLE / CONFLICTING / UNKNOWN.
    pub mergeable: String,
    pub checks: Vec<PrCheck>,
    pub checks_state: ChecksState,
}

impl PrInfo {
    /// Merge is offered only for GitPilot's open setup PR with green checks.
    pub fn can_merge(&self) -> bool {
        self.state == "OPEN"
            && self.head == SETUP_BRANCH
            && self.checks_state == ChecksState::Success
            && self.mergeable != "CONFLICTING"
    }
}

pub fn parse_pr(repository: &str, json: &str) -> Result<PrInfo> {
    let v: Value = serde_json::from_str(json).context("Invalid gh pr view JSON")?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let mut checks = Vec::new();
    for item in v["statusCheckRollup"].as_array().into_iter().flatten() {
        if item["__typename"] == "StatusContext" || item.get("context").is_some() {
            let state = text(&item["state"]).to_ascii_lowercase();
            let done = !matches!(state.as_str(), "pending" | "expected" | "");
            checks.push(PrCheck {
                name: text(&item["context"]),
                status: if done {
                    "completed".into()
                } else {
                    "in_progress".into()
                },
                conclusion: if done { state } else { String::new() },
                url: text(&item["targetUrl"]),
            });
        } else {
            let name = match (item["workflowName"].as_str(), item["name"].as_str()) {
                (Some(w), Some(n)) if !w.is_empty() => format!("{w} / {n}"),
                (_, Some(n)) => n.to_owned(),
                _ => String::new(),
            };
            checks.push(PrCheck {
                name,
                status: text(&item["status"]).to_ascii_lowercase(),
                conclusion: text(&item["conclusion"]).to_ascii_lowercase(),
                url: text(&item["detailsUrl"]),
            });
        }
    }
    let failing = |c: &PrCheck| {
        matches!(
            c.conclusion.as_str(),
            "failure"
                | "cancelled"
                | "timed_out"
                | "action_required"
                | "startup_failure"
                | "error"
                | "stale"
        )
    };
    let checks_state = if checks.is_empty() {
        ChecksState::None
    } else if checks.iter().any(failing) {
        ChecksState::Failure
    } else if checks.iter().any(|c| c.status != "completed") {
        ChecksState::Pending
    } else {
        ChecksState::Success
    };
    Ok(PrInfo {
        repository: repository.to_owned(),
        number: v["number"].as_u64().context("Missing PR number")?,
        url: text(&v["url"]),
        state: text(&v["state"]),
        title: text(&v["title"]),
        head: text(&v["headRefName"]),
        base: text(&v["baseRefName"]),
        mergeable: text(&v["mergeable"]),
        checks,
        checks_state,
    })
}

const PR_FIELDS: &str =
    "number,url,state,title,headRefName,baseRefName,mergeable,statusCheckRollup";

fn repository_of(path: &Path) -> Result<String> {
    let origin = git::origin_config_url(path).context("No origin remote")?;
    github_repo(&origin).with_context(|| format!("origin is not a github.com repository: {origin}"))
}

/// Current state + checks of pull request `number` of the project's repository.
pub fn pr_status(path: &Path, number: u64) -> Result<PrInfo> {
    auth::require()?;
    let path = util::project_path(Some(path.to_path_buf()))?;
    let repo = repository_of(&path)?;
    let n = number.to_string();
    let json = process::capture(
        "gh",
        &["pr", "view", &n, "--repo", &repo, "--json", PR_FIELDS],
        None,
    )?;
    parse_pr(&repo, &json)
}

/// GitPilot's open setup PR of this project, if any (`gh pr list --head gitpilot/setup`).
pub fn find_setup_pr(path: &Path) -> Result<Option<PrInfo>> {
    auth::require()?;
    let path = util::project_path(Some(path.to_path_buf()))?;
    let repo = repository_of(&path)?;
    let json = process::capture(
        "gh",
        &[
            "pr",
            "list",
            "--repo",
            &repo,
            "--head",
            SETUP_BRANCH,
            "--state",
            "all",
            "--limit",
            "1",
            "--json",
            "number",
        ],
        None,
    )?;
    let value: Value = serde_json::from_str(&json).context("Invalid gh pr list JSON")?;
    match value
        .as_array()
        .and_then(|a| a.first())
        .and_then(|p| p["number"].as_u64())
    {
        Some(number) => Ok(Some(pr_status(&path, number)?)),
        None => Ok(None),
    }
}

/// Result of [`apply`].
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "route", rename_all = "snake_case")]
pub enum ImportOutcome {
    PullRequest {
        pr: Box<PrInfo>,
        branch: String,
        base: String,
        files: Vec<String>,
        deletions: Vec<String>,
        history_scanned: bool,
    },
    Publish {
        result: PublishResult,
        files: Vec<String>,
    },
    /// First branch pushed into an existing empty GitHub repository.
    PublishInto {
        repository: String,
        branch: String,
        history_scanned: bool,
        files: Vec<String>,
    },
}

/// What to apply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportRequest {
    pub path: PathBuf,
    pub mode: CiMode,
    /// Publish route only (default private).
    pub visibility: Option<Visibility>,
    /// Skip the commit/publish confirmation (never the PUBLIC or merge ones).
    pub yes: bool,
}

pub fn apply(ui: &dyn Ui, request: &ImportRequest) -> Result<ImportOutcome> {
    apply_with(ui, request, &pipeline::gh_resolve)
}

fn ensure_blocking_free(report: &HealthReport) -> Result<()> {
    if report.blocking {
        let failed: Vec<Check> = report
            .failed()
            .into_iter()
            .filter(|c| !(c.id == "empty_repo" && report.route == ApplyRoute::PublishInto))
            .cloned()
            .collect();
        if let Some(dirty) = failed.iter().find(|c| c.id == "dirty") {
            bail!(
                "{}. Commit or stash them first: GitPilot applies its setup on a separate branch ({SETUP_BRANCH}) and never touches your work.",
                dirty.title
            );
        }
        return Err(ImportBlocked { failed }.into());
    }
    Ok(())
}

pub fn apply_with(
    ui: &dyn Ui,
    request: &ImportRequest,
    resolve: pipeline::Resolver,
) -> Result<ImportOutcome> {
    let path = util::project_path(Some(request.path.clone()))?;
    let report = analyze(&path)?;
    ensure_blocking_free(&report)?;
    match report.route {
        ApplyRoute::PullRequest => apply_pull_request(ui, &path, &report, request, resolve),
        ApplyRoute::Publish => apply_publish(ui, &path, &report, request, resolve),
        ApplyRoute::PublishInto => apply_publish_into(ui, &path, &report, request, resolve),
    }
}

fn write_gitpilot_files(path: &Path, proposal: &Proposal) -> Result<Vec<PathBuf>> {
    let workflow = path.join(WORKFLOW_FILE);
    if let Ok(existing) = fs::read_to_string(&workflow)
        && !pipeline::has_marker(&existing)
    {
        bail!("{WORKFLOW_FILE} exists and is not managed by GitPilot; it is never overwritten.");
    }
    let mut created = Vec::new();
    let config_path = path.join(CONFIG_FILE);
    if !config_path.exists() {
        created.push(config_path.clone());
    }
    fs::write(&config_path, &proposal.config_toml)?;
    if let Some(yaml) = &proposal.workflow_yaml {
        if !workflow.exists() {
            created.push(workflow.clone());
        }
        util::safe_write(&workflow, yaml, true)?;
    }
    if !proposal.gitignore_additions.is_empty() {
        let ignore = path.join(".gitignore");
        if !ignore.exists() {
            created.push(ignore);
        }
        append_gitignore(path, &proposal.gitignore_additions)?;
    }
    Ok(created)
}

fn git_ok(path: &Path, args: &[&str]) -> bool {
    process::succeeded("git", args, Some(path)).unwrap_or(false)
}

fn apply_pull_request(
    ui: &dyn Ui,
    path: &Path,
    report: &HealthReport,
    request: &ImportRequest,
    resolve: pipeline::Resolver,
) -> Result<ImportOutcome> {
    let repo = report
        .git
        .github_repo
        .clone()
        .context("origin is not a github.com repository")?;
    auth::require()?;
    let info = github::repo_info(path)?;
    let base = if info.default_branch.is_empty() {
        bail!("Could not read the default branch of {repo}");
    } else {
        info.default_branch.clone()
    };
    if request.mode != CiMode::Keep {
        // Fail before any branch/commit when GitHub would reject the workflow push.
        auth::ensure_scope(auth::WORKFLOW_SCOPE)?;
    }
    git::fetch_origin(ui, path)?;
    let base_ref = format!("refs/remotes/origin/{base}");
    if !git_ok(path, &["show-ref", "--verify", "--quiet", &base_ref]) {
        bail!("origin/{base} not found after fetch");
    }
    if git_ok(
        path,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{SETUP_BRANCH}"),
        ],
    ) || git_ok(
        path,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/remotes/origin/{SETUP_BRANCH}"),
        ],
    ) {
        bail!(
            "Branch {SETUP_BRANCH} already exists (an earlier import?). Merge or close that pull request and delete the branch, then try again."
        );
    }
    let original = git::current_branch(path).ok();
    let original_ref = match &original {
        Some(branch) => branch.clone(),
        None => process::capture("git", &["rev-parse", "HEAD"], Some(path))?,
    };

    let label = format!("git switch -c {SETUP_BRANCH} origin/{base}");
    ui.step_started(StepKind::Branch, &label);
    let switched = process::interactive(
        ui,
        crate::ui::ChildPurpose::Git,
        "git",
        &["switch", "--no-track", "-c", SETUP_BRANCH, &base_ref],
        Some(path),
    );
    ui.step_finished(StepKind::Branch, &label, switched.is_ok());
    switched?;

    let mut created: Vec<PathBuf> = Vec::new();
    let mut pushed = false;
    let result = (|| -> Result<ImportOutcome> {
        // Generated from the base branch's files (what the PR will contain).
        let workflows = analyze(path)?.workflows;
        let proposal = build_proposal(
            ui,
            path,
            request.mode,
            ApplyRoute::PullRequest,
            &base,
            &workflows,
            resolve,
        )?;
        for warning in &proposal.warnings {
            ui.warn(warning.clone());
        }
        created = write_gitpilot_files(path, &proposal)?;
        git::commit_paths(
            ui,
            path,
            &proposal.writes,
            &proposal.deletions,
            ConfirmKind::CommitAndPush,
            &format!(
                "Commit the GitPilot setup to branch {SETUP_BRANCH}, push it and open a pull request into {base}?"
            ),
            "Add GitPilot CI/CD setup",
            request.yes,
        )?;
        let pushed_branch = git::push_branch(ui, path, SETUP_BRANCH, &base)?;
        pushed = true;
        let workflow_line = if proposal.workflow_yaml.is_some() {
            "- `.github/workflows/gitpilot.yml`: generated workflow (SHA-pinned actions, security scan job)\n"
        } else {
            ""
        };
        let ignore_line = if proposal.gitignore_additions.is_empty() {
            String::new()
        } else {
            format!(
                "- `.gitignore`: adds {}\n",
                proposal.gitignore_additions.join(" ")
            )
        };
        let removed_line = if proposal.deletions.is_empty() {
            String::new()
        } else {
            format!(
                "- removes old workflows (still in history): {}\n",
                proposal.deletions.join(", ")
            )
        };
        let body = format!(
            "Adds GitPilot's CI/CD setup (mode: {}).\n\n- `gitpilot.toml`: pipeline + security settings\n{workflow_line}{ignore_line}{removed_line}\nGenerated workflows start with `# managed-by: gitpilot`; GitPilot detects hand edits (re-sync or eject).\n\nCreated by GitPilot. Merge when the checks are green.",
            request.mode,
        );
        let label = format!("gh pr create {SETUP_BRANCH} -> {base}");
        ui.step_started(StepKind::PullRequest, &label);
        let url = process::capture(
            "gh",
            &[
                "pr",
                "create",
                "--repo",
                &repo,
                "--base",
                &base,
                "--head",
                SETUP_BRANCH,
                "--title",
                "Add GitPilot CI/CD",
                "--body",
                &body,
            ],
            Some(path),
        );
        ui.step_finished(StepKind::PullRequest, &label, url.is_ok());
        let url = url.with_context(|| {
            format!("Branch {SETUP_BRANCH} was pushed, but the pull request could not be created. Open it on GitHub: https://github.com/{repo}/pull/new/{SETUP_BRANCH}")
        })?;
        let number = url
            .trim()
            .rsplit('/')
            .next()
            .and_then(|n| n.parse::<u64>().ok())
            .with_context(|| format!("Unexpected gh pr create output: {url}"))?;
        ui.event(Event::PullRequestOpened {
            number,
            url: url.trim().to_owned(),
        });
        let pr = pr_status(path, number)?;
        Ok(ImportOutcome::PullRequest {
            pr: Box::new(pr),
            branch: SETUP_BRANCH.to_owned(),
            base: base.clone(),
            files: proposal.writes.clone(),
            deletions: proposal.deletions.clone(),
            history_scanned: pushed_branch.history_scanned,
        })
    })();

    // Always go back to where the user was. Before the push, undo everything this run did
    // on its own branch (the tree was clean, so only GitPilot's files are involved).
    if result.is_err() && !pushed {
        let _ = process::succeeded("git", &["reset", "-q", "--hard", &base_ref], Some(path));
        for file in &created {
            if file.exists() {
                let _ = fs::remove_file(file);
            }
        }
    }
    let back = process::interactive(
        ui,
        crate::ui::ChildPurpose::Git,
        "git",
        &[
            "switch",
            if original.is_some() {
                "--no-guess"
            } else {
                "--detach"
            },
            &original_ref,
        ],
        Some(path),
    );
    if back.is_err() {
        ui.warn(format!(
            "Could not switch back to {original_ref}; run: git switch {original_ref}"
        ));
    }
    if result.is_err() && !pushed {
        let _ = process::succeeded("git", &["branch", "-D", SETUP_BRANCH], Some(path));
    }
    result
}

fn apply_publish(
    ui: &dyn Ui,
    path: &Path,
    report: &HealthReport,
    request: &ImportRequest,
    resolve: pipeline::Resolver,
) -> Result<ImportOutcome> {
    let base = report
        .git
        .branch
        .clone()
        .unwrap_or_else(|| "main".to_owned());
    let proposal = build_proposal(
        ui,
        path,
        request.mode,
        ApplyRoute::Publish,
        &base,
        &report.workflows,
        resolve,
    )?;
    let created = write_gitpilot_files(path, &proposal)?;
    let result = github::publish(
        ui,
        path,
        None,
        Some(request.visibility.unwrap_or(Visibility::Private)),
        request.yes,
    );
    match result {
        Ok(result) => Ok(ImportOutcome::Publish {
            result,
            files: proposal.writes,
        }),
        Err(error) => {
            // Nothing was published: remove the files this run created (only if they are
            // still untracked, i.e. not committed by the publish flow).
            for file in created {
                let rel = file
                    .strip_prefix(path)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");
                let tracked = git_ok(path, &["ls-files", "--error-unmatch", "--", &rel]);
                if !tracked {
                    let _ = fs::remove_file(&file);
                }
            }
            Err(error)
        }
    }
}

fn apply_publish_into(
    ui: &dyn Ui,
    path: &Path,
    report: &HealthReport,
    request: &ImportRequest,
    resolve: pipeline::Resolver,
) -> Result<ImportOutcome> {
    let repository = report
        .git
        .github_repo
        .clone()
        .context("origin is not a github.com repository")?;
    auth::require()?;
    if request.mode != CiMode::Keep {
        auth::ensure_scope(auth::WORKFLOW_SCOPE)?;
    }
    let base = report
        .git
        .branch
        .clone()
        .unwrap_or_else(|| "main".to_owned());
    let proposal = build_proposal(
        ui,
        path,
        request.mode,
        ApplyRoute::PublishInto,
        &base,
        &report.workflows,
        resolve,
    )?;
    let created = write_gitpilot_files(path, &proposal)?;
    match git::publish_into_empty(ui, path, &repository, request.yes) {
        Ok(pushed) => Ok(ImportOutcome::PublishInto {
            repository,
            branch: pushed.branch,
            history_scanned: pushed.history_scanned,
            files: proposal.writes,
        }),
        Err(error) => {
            for file in created {
                let rel = file
                    .strip_prefix(path)
                    .unwrap_or(&file)
                    .to_string_lossy()
                    .replace('\\', "/");
                if !git_ok(path, &["ls-files", "--error-unmatch", "--", &rel]) {
                    let _ = fs::remove_file(&file);
                }
            }
            Err(error)
        }
    }
}

// ------------------------------------------------------------------ merge

/// Squash-merge GitPilot's setup PR (only when its checks are green, after a
/// [`ConfirmKind::MergePr`] confirmation that `--yes` never skips) and delete the branch.
pub fn merge(ui: &dyn Ui, path: &Path, number: u64) -> Result<PrInfo> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let pr = pr_status(&path, number)?;
    if pr.head != SETUP_BRANCH {
        bail!(
            "PR #{number} is not GitPilot's setup PR (head {}); GitPilot only merges {SETUP_BRANCH}.",
            pr.head
        );
    }
    if pr.state != "OPEN" {
        bail!(
            "PR #{number} is {}, not open.",
            pr.state.to_ascii_lowercase()
        );
    }
    if pr.checks_state != ChecksState::Success {
        bail!(
            "PR #{number} checks are {}; GitPilot merges only when every check is green.",
            match pr.checks_state {
                ChecksState::None => "not reported yet",
                ChecksState::Pending => "still running",
                ChecksState::Failure => "failing",
                ChecksState::Success => "green",
            }
        );
    }
    if pr.mergeable == "CONFLICTING" {
        bail!("PR #{number} has merge conflicts.");
    }
    util::ask(
        ui,
        ConfirmKind::MergePr,
        &format!(
            "Squash-merge PR #{number} ({SETUP_BRANCH} -> {}) into {} and delete the branch?",
            pr.base, pr.repository
        ),
        false,
    )?;
    let n = number.to_string();
    let label = format!("gh pr merge {number} --squash --delete-branch");
    ui.step_started(StepKind::Merge, &label);
    let merged = process::interactive(
        ui,
        crate::ui::ChildPurpose::GitHub,
        "gh",
        &[
            "pr",
            "merge",
            &n,
            "--repo",
            &pr.repository,
            "--squash",
            "--delete-branch",
        ],
        Some(&path),
    );
    ui.step_finished(StepKind::Merge, &label, merged.is_ok());
    merged?;
    // Squash merges leave the local branch unmerged-looking; it is GitPilot's own branch.
    if git_ok(
        &path,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{SETUP_BRANCH}"),
        ],
    ) && git::current_branch(&path).ok().as_deref() != Some(SETUP_BRANCH)
    {
        let _ = process::succeeded("git", &["branch", "-D", SETUP_BRANCH], Some(&path));
    }
    ui.info(format!(
        "Merged. Run Sync (gitpilot sync) on {} to bring the setup into your local branch.",
        pr.base
    ));
    pr_status(&path, number)
}

/// Line-ending fix for "line endings only" changes: make sure `.gitattributes` has a
/// `* text=auto eol=lf` rule (appended; existing lines kept). Returns the line added,
/// or `None` when a `* text` rule exists already. Commit it with Push afterwards.
pub fn add_gitattributes(path: &Path) -> Result<Option<String>> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let file = path.join(".gitattributes");
    let mut text = fs::read_to_string(&file).unwrap_or_default();
    if text
        .lines()
        .any(|l| l.trim_start().starts_with("* text") || l.trim_start().starts_with("*\ttext"))
    {
        return Ok(None);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let line = "* text=auto eol=lf";
    text.push_str("# Added by GitPilot: one line-ending style in the repository\n");
    text.push_str(line);
    text.push('\n');
    fs::write(&file, text)?;
    Ok(Some(line.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pr_checks_states() {
        let pending = r#"{"number":7,"url":"https://github.com/o/r/pull/7","state":"OPEN","title":"Add GitPilot CI/CD","headRefName":"gitpilot/setup","baseRefName":"main","mergeable":"MERGEABLE","statusCheckRollup":[
          {"__typename":"CheckRun","name":"ci","workflowName":"GitPilot CI/CD","status":"COMPLETED","conclusion":"SUCCESS","detailsUrl":"https://github.com/o/r/actions/runs/1/job/2"},
          {"__typename":"CheckRun","name":"security","workflowName":"GitPilot CI/CD","status":"IN_PROGRESS","conclusion":"","detailsUrl":"u"}]}"#;
        let pr = parse_pr("o/r", pending).unwrap();
        assert_eq!(pr.number, 7);
        assert_eq!(pr.checks.len(), 2);
        assert_eq!(pr.checks[0].name, "GitPilot CI/CD / ci");
        assert_eq!(pr.checks_state, ChecksState::Pending);
        assert!(!pr.can_merge());
        let green = pending.replace(
            "\"IN_PROGRESS\",\"conclusion\":\"\"",
            "\"COMPLETED\",\"conclusion\":\"SKIPPED\"",
        );
        let pr = parse_pr("o/r", &green).unwrap();
        assert_eq!(pr.checks_state, ChecksState::Success);
        assert!(pr.can_merge());
        let red = pending.replace(
            "\"IN_PROGRESS\",\"conclusion\":\"\"",
            "\"COMPLETED\",\"conclusion\":\"FAILURE\"",
        );
        assert_eq!(
            parse_pr("o/r", &red).unwrap().checks_state,
            ChecksState::Failure
        );
        let status = r#"{"number":1,"state":"OPEN","headRefName":"gitpilot/setup","statusCheckRollup":[{"__typename":"StatusContext","context":"vercel","state":"PENDING","targetUrl":"x"}]}"#;
        assert_eq!(
            parse_pr("o/r", status).unwrap().checks_state,
            ChecksState::Pending
        );
        let none =
            r#"{"number":1,"state":"OPEN","headRefName":"gitpilot/setup","statusCheckRollup":[]}"#;
        let pr = parse_pr("o/r", none).unwrap();
        assert_eq!(pr.checks_state, ChecksState::None);
        assert!(!pr.can_merge(), "no checks = not green");
        let other = green.replace("gitpilot/setup", "feature/x");
        assert!(!parse_pr("o/r", &other).unwrap().can_merge());
    }

    #[test]
    fn github_repo_from_origin() {
        assert_eq!(
            github_repo("https://github.com/murshidl/app.git").as_deref(),
            Some("murshidl/app")
        );
        assert_eq!(
            github_repo("git@github.com:o/r.git").as_deref(),
            Some("o/r")
        );
        assert_eq!(github_repo("https://gitlab.com/o/r.git"), None);
        assert_eq!(github_repo("https://github.com/o/r/extra"), None);
    }

    #[test]
    fn frameworks() {
        let next: Value = serde_json::json!({"dependencies": {"next": "16", "react": "19"}});
        assert_eq!(node_framework(&next), Some("Next.js"));
        let vite: Value = serde_json::json!({"devDependencies": {"vite": "8"}});
        assert_eq!(node_framework(&vite), Some("Vite"));
        assert_eq!(
            rust_framework("[dependencies]\naxum = \"0.8\"\n"),
            Some("Axum")
        );
        assert_eq!(rust_framework("[dependencies]\nserde = \"1\"\n"), None);
        assert_eq!(
            python_framework("fastapi==0.120\nuvicorn\n"),
            Some("FastAPI")
        );
    }

    #[test]
    fn ci_mode_names() {
        assert_eq!(
            serde_json::to_value(CiMode::SideBySide).unwrap(),
            "side-by-side"
        );
        assert_eq!(CiMode::TakeOver.to_string(), "take-over");
        assert_eq!(CiMode::default(), CiMode::SideBySide);
    }
}
