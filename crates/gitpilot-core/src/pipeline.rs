use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::auth;
use crate::config::{self, DeployTarget, PipelineConfig, SecuritySettings};
use crate::github;
use crate::process;
use crate::project::{self, ProjectKind};
use crate::scan::{self, ScanReport, ScanRequest};
use crate::types::Target;
use crate::ui::{ChildCommand, ChildPurpose, CiStepPlan, ConfirmKind, Event, StepKind, Ui, UiExt};
use crate::util;

#[derive(Debug, Clone)]
struct Step {
    name: &'static str,
    program: &'static str,
    args: Vec<&'static str>,
}

impl Step {
    fn new(name: &'static str, program: &'static str, args: &[&'static str]) -> Self {
        Self {
            name,
            program,
            args: args.to_vec(),
        }
    }
}

fn node_manager(project: &Path) -> &'static str {
    if project.join("pnpm-lock.yaml").exists() {
        "pnpm"
    } else if project.join("yarn.lock").exists() {
        "yarn"
    } else {
        "npm"
    }
}

/// Yarn 2+ ("Berry") uses `--immutable`; Yarn 1 (what Corepack picks without a
/// `packageManager` field) only understands `--frozen-lockfile`.
fn yarn_berry(project: &Path) -> bool {
    if project.join(".yarnrc.yml").is_file() {
        return true;
    }
    node_scripts(project)
        .ok()
        .and_then(|p| p["packageManager"].as_str().map(str::to_owned))
        .and_then(|pm| {
            pm.strip_prefix("yarn@")?
                .split('.')
                .next()?
                .parse::<u32>()
                .ok()
        })
        .is_some_and(|major| major >= 2)
}

/// The `test` script `npm init` writes; it always exits 1.
pub const NPM_DEFAULT_TEST: &str = "echo \"Error: no test specified\"";

fn node_scripts(project: &Path) -> Result<Value> {
    let contents = fs::read_to_string(project.join("package.json"))?;
    Ok(serde_json::from_str(&contents)?)
}

/// Keep `compileall` out of virtualenvs, dependencies and build output.
const PY_COMPILE_EXCLUDE: &str =
    r"(^|[/\\])(\.venv|venv|env|\.git|node_modules|build|dist|__pycache__|\.tox)([/\\]|$)";

fn steps(project: &Path, kind: ProjectKind) -> Result<Vec<Step>> {
    let mut jobs = vec![];
    match kind {
        ProjectKind::Rust => {
            jobs.push(Step::new(
                "Format",
                "cargo",
                &["fmt", "--all", "--", "--check"],
            ));
            jobs.push(Step::new(
                "Clippy",
                "cargo",
                &["clippy", "--all-targets", "--", "-D", "warnings"],
            ));
            if project.join("Cargo.lock").exists() {
                jobs.push(Step::new("Tests", "cargo", &["test", "--locked"]));
                jobs.push(Step::new(
                    "Release build",
                    "cargo",
                    &["build", "--release", "--locked"],
                ));
            } else {
                jobs.push(Step::new("Tests", "cargo", &["test"]));
                jobs.push(Step::new("Release build", "cargo", &["build", "--release"]));
            }
        }
        ProjectKind::Node => {
            let manager = node_manager(project);
            match manager {
                "pnpm" => jobs.push(Step::new(
                    "Install dependencies",
                    "pnpm",
                    &["install", "--frozen-lockfile"],
                )),
                "yarn" if yarn_berry(project) => jobs.push(Step::new(
                    "Install dependencies",
                    "yarn",
                    &["install", "--immutable"],
                )),
                "yarn" => jobs.push(Step::new(
                    "Install dependencies",
                    "yarn",
                    &["install", "--frozen-lockfile"],
                )),
                _ if project.join("package-lock.json").exists()
                    || project.join("npm-shrinkwrap.json").exists() =>
                {
                    jobs.push(Step::new("Install dependencies", "npm", &["ci"]));
                }
                _ => jobs.push(Step::new("Install dependencies", "npm", &["install"])),
            };
            let package = node_scripts(project)?;
            for script in ["typecheck", "lint", "test", "build"] {
                let command = package["scripts"].get(script).and_then(Value::as_str);
                // `npm init`'s placeholder test always fails: it is not a test.
                let placeholder =
                    script == "test" && command.is_some_and(|c| c.starts_with(NPM_DEFAULT_TEST));
                if command.is_some() && !placeholder {
                    jobs.push(Step::new(
                        match script {
                            "typecheck" => "TypeScript check",
                            "lint" => "Lint",
                            "test" => "Tests",
                            _ => "Build",
                        },
                        manager,
                        match script {
                            "typecheck" => &["run", "typecheck"],
                            "lint" => &["run", "lint"],
                            "test" => &["run", "test"],
                            _ => &["run", "build"],
                        },
                    ));
                }
            }
        }
        ProjectKind::Python => {
            if project.join("requirements.txt").exists() {
                jobs.push(Step::new(
                    "Install dependencies",
                    "python",
                    &["-m", "pip", "install", "-r", "requirements.txt"],
                ));
            } else if project.join("pyproject.toml").exists() {
                jobs.push(Step::new(
                    "Install project",
                    "python",
                    &["-m", "pip", "install", "-e", "."],
                ));
            }
            jobs.push(Step::new(
                "Syntax check",
                "python",
                &["-m", "compileall", "-q", "-x", PY_COMPILE_EXCLUDE, "."],
            ));
            if project.join("tests").exists() || project.join("pytest.ini").exists() {
                jobs.push(Step::new(
                    "Install pytest",
                    "python",
                    &["-m", "pip", "install", "pytest"],
                ));
                jobs.push(Step::new("Tests", "python", &["-m", "pytest", "-q"]));
            }
        }
        ProjectKind::Go => {
            jobs.push(Step::new("Tests", "go", &["test", "./..."]));
            jobs.push(Step::new("Build", "go", &["build", "./..."]));
        }
        ProjectKind::Dotnet => {
            jobs.push(Step::new("Restore", "dotnet", &["restore"]));
            jobs.push(Step::new("Tests", "dotnet", &["test", "--no-restore"]));
            jobs.push(Step::new(
                "Release build",
                "dotnet",
                &["build", "--configuration", "Release", "--no-restore"],
            ));
        }
        ProjectKind::Docker => {
            jobs.push(Step::new(
                "Docker build",
                "docker",
                &["build", "-t", "gitpilot-local", "."],
            ));
        }
        ProjectKind::Static | ProjectKind::Other => {
            // Static: checked inside run_local and by the workflow (index.html).
            // Other: nothing to build; the workflow runs the security job.
        }
    }
    Ok(jobs)
}

fn sh_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/-._:=+@".contains(&c))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

fn shell(step: &Step) -> String {
    std::iter::once(step.program)
        .chain(step.args.iter().copied())
        .map(sh_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

fn safe_ci_identity(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.contains("..")
        && branch
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
}

fn safe_deploy_target(info: &DeployTarget) -> bool {
    let label_ok = !info.runner_label.is_empty()
        && info
            .runner_label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c));
    let file_ok = info.compose_file.starts_with('/')
        && info
            .compose_file
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
        && !info.compose_file.contains("..");
    let url_ok = (info.health_url.starts_with("https://")
        || info.health_url.starts_with("http://"))
        && info
            .health_url
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b":/._-?&=%#".contains(&c));
    label_ok && file_ok && url_ok
}

pub const CHECKOUT: &str = "actions/checkout@v7";
/// Exact release (not the moving major tag): pinned to its commit SHA at generation.
pub const SETUP_NODE: &str = "actions/setup-node@v7.1.0";
pub const SETUP_PYTHON: &str = "actions/setup-python@v7";
pub const SETUP_GO: &str = "actions/setup-go@v6";
pub const SETUP_DOTNET: &str = "actions/setup-dotnet@v6";

fn setup_action(kind: ProjectKind) -> Option<&'static str> {
    match kind {
        ProjectKind::Node => Some(SETUP_NODE),
        ProjectKind::Python => Some(SETUP_PYTHON),
        ProjectKind::Go => Some(SETUP_GO),
        ProjectKind::Dotnet => Some(SETUP_DOTNET),
        ProjectKind::Rust | ProjectKind::Static | ProjectKind::Docker | ProjectKind::Other => None,
    }
}

/// Every `uses:` reference the generated workflow needs for this project kind.
pub fn required_actions(kind: ProjectKind) -> Vec<&'static str> {
    std::iter::once(CHECKOUT)
        .chain(setup_action(kind))
        .collect()
}

/// `owner/repo@<40-hex sha> # tag` when pinned, otherwise the mutable `owner/repo@tag`.
fn uses(action: &str, settings: &PipelineConfig) -> String {
    match (settings.actions.get(action), action.split_once('@')) {
        (Some(sha), Some((repo, tag))) => format!("{repo}@{sha} # {tag}"),
        _ => action.to_owned(),
    }
}

/// Resolve `owner/repo@tag` to the commit SHA the tag points at (annotated tags are
/// dereferenced by the commits endpoint).
pub fn gh_resolve(action: &str) -> Result<String> {
    let (repo, tag) = action.split_once('@').context("Invalid action reference")?;
    let sha = process::capture(
        "gh",
        &[
            "api",
            &format!("repos/{repo}/commits/{tag}"),
            "--jq",
            ".sha",
        ],
        None,
    )
    .with_context(|| format!("Could not resolve {action} (is `gh` logged in?)"))?;
    if !config::is_commit_sha(&sha) {
        bail!("GitHub returned an unexpected SHA for {action}: {sha}");
    }
    Ok(sha)
}

/// Pin every required action to a commit SHA. Missing pins are resolved; `refresh`
/// re-resolves all of them (to pick up new releases of the same major tag). Pins for
/// actions the workflow no longer uses are dropped. Returns warnings for failures.
pub(crate) fn pin_actions_with(
    settings: &mut PipelineConfig,
    refresh: bool,
    resolve: &dyn Fn(&str) -> Result<String>,
) -> Vec<String> {
    let required = required_actions(settings.kind);
    settings
        .actions
        .retain(|action, _| required.contains(&action.as_str()));
    let mut warnings = Vec::new();
    for action in required {
        if !refresh && settings.actions.contains_key(action) {
            continue;
        }
        match resolve(action) {
            Ok(sha) => {
                settings.actions.insert(action.to_owned(), sha);
            }
            Err(error) => warnings.push(format!("{action}: {error:#}")),
        }
    }
    warnings
}

fn setup(kind: ProjectKind, project: &Path, settings: &PipelineConfig) -> String {
    let action = setup_action(kind).map(|a| uses(a, settings));
    match (kind, action) {
        (ProjectKind::Rust, _) => {
            "      - name: Setup Rust\n        run: |\n          rustup toolchain install stable --profile minimal\n          rustup default stable\n          rustup component add rustfmt clippy\n".to_owned()
        }
        (ProjectKind::Node, Some(a)) => {
            if project.join(".nvmrc").is_file() {
                format!("      - name: Setup Node\n        uses: {a}\n        with:\n          node-version-file: .nvmrc\n")
            } else {
                format!("      - name: Setup Node\n        uses: {a}\n        with:\n          node-version: '24'\n")
            }
        }
        (ProjectKind::Python, Some(a)) => format!(
            "      - name: Setup Python\n        uses: {a}\n        with:\n          python-version: '3.13'\n"
        ),
        (ProjectKind::Go, Some(a)) => format!(
            "      - name: Setup Go\n        uses: {a}\n        with:\n          go-version-file: go.mod\n"
        ),
        (ProjectKind::Dotnet, Some(a)) => format!(
            "      - name: Setup .NET\n        uses: {a}\n        with:\n          dotnet-version: '10.0.x'\n"
        ),
        _ => String::new(),
    }
}

/// `if:` guard that only allows the configured branch (fixes deploys from arbitrary refs).
pub(crate) fn on_branch(branch: &str) -> String {
    format!("github.ref == 'refs/heads/{branch}'")
}

/// Parallel security job. Scanners run from pinned container images so the job needs no
/// third-party actions (the 2026 trivy-action tag hijack is exactly that risk).
fn security_job(security: &SecuritySettings, checkout: &str) -> String {
    let mut job = String::new();
    job.push_str("  security:\n");
    job.push_str("    name: Security scan\n");
    job.push_str("    runs-on: ubuntu-latest\n");
    job.push_str("    permissions:\n      contents: read\n");
    job.push_str("    steps:\n");
    job.push_str("      - name: Checkout (full history for secret scanning)\n");
    job.push_str(&format!("        uses: {checkout}\n"));
    job.push_str("        with:\n          fetch-depth: 0\n          persist-credentials: false\n");
    let docker =
        |image: &str| format!("docker run --rm -v \"$GITHUB_WORKSPACE:/src\" -w /src '{image}'");
    let mut first = true;
    let mut step = |job: &mut String, name: &str, command: String| {
        job.push_str(&format!("      - name: {name}\n"));
        if !first {
            // Run every scanner even if an earlier one failed, so the log shows all problems.
            job.push_str("        if: ${{ !cancelled() }}\n");
        }
        first = false;
        job.push_str(&format!("        run: {command}\n"));
    };
    if security.secrets {
        step(
            &mut job,
            "Secrets (gitleaks, full Git history)",
            format!(
                "{} git /src --redact --no-banner --exit-code 1",
                docker(&security.images.gitleaks).replace(
                    "-w /src",
                    "-w /src -e GIT_CONFIG_COUNT=1 -e GIT_CONFIG_KEY_0=safe.directory -e GIT_CONFIG_VALUE_0='*'"
                )
            ),
        );
    }
    if security.sast {
        let mut cmd = format!(
            "{} semgrep scan --metrics=off --error",
            docker(&security.images.semgrep)
        );
        for rules in &security.semgrep_rules {
            cmd.push_str(&format!(" --config '{rules}'"));
        }
        for level in security.fail_on.semgrep_at_or_above() {
            cmd.push_str(&format!(" --severity {level}"));
        }
        for pattern in &security.ignore {
            cmd.push_str(&format!(" --exclude '{pattern}'"));
        }
        cmd.push_str(" .");
        step(&mut job, "Source code (Semgrep SAST)", cmd);
    }
    let trivy_fs = |scanners: &str| {
        let mut cmd = format!(
            "{} fs --scanners {scanners} --severity {} --exit-code 1 --no-progress",
            docker(&security.images.trivy),
            security.fail_on.trivy_at_or_above()
        );
        for pattern in &security.ignore {
            cmd.push_str(&format!(
                " --skip-dirs '{pattern}' --skip-files '{pattern}'"
            ));
        }
        cmd.push_str(" .");
        cmd
    };
    if security.dependencies {
        step(
            &mut job,
            "Dependencies (Trivy, known CVEs)",
            trivy_fs("vuln"),
        );
    }
    if security.iac {
        step(
            &mut job,
            "Dockerfile and IaC (Trivy misconfiguration)",
            trivy_fs("misconfig"),
        );
    }
    job
}

fn add_deploy_job(
    yaml: &mut String,
    job: &str,
    info: &DeployTarget,
    branch: &str,
    with_security: bool,
) {
    yaml.push_str(&format!("  deploy_{job}:\n"));
    let needs = match (job, with_security) {
        ("staging", _) => "build_image".to_owned(),
        (_, true) => "[ci, security]".to_owned(),
        _ => "ci".to_owned(),
    };
    yaml.push_str(&format!("    needs: {needs}\n"));
    if job == "staging" {
        yaml.push_str(&format!(
            "    if: {} && (github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.target == 'staging'))\n",
            on_branch(branch)
        ));
    } else {
        yaml.push_str(&format!(
            "    if: {} && github.event_name == 'workflow_dispatch' && inputs.target == 'production'\n",
            on_branch(branch)
        ));
    }
    yaml.push_str(&format!("    environment: {job}\n"));
    yaml.push_str(&format!(
        "    concurrency:\n      group: gitpilot-deploy-{job}\n      cancel-in-progress: false\n"
    ));
    yaml.push_str(&format!(
        "    runs-on: [self-hosted, linux, {}]\n",
        info.runner_label
    ));
    yaml.push_str("    permissions:\n      contents: read\n      packages: read\n");
    yaml.push_str("    steps:\n      - name: Pull and deploy exact commit image\n");
    yaml.push_str("        env:\n          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}\n");
    if job == "staging" {
        yaml.push_str("          GITPILOT_IMAGE: ${{ needs.build_image.outputs.image }}\n");
    }
    yaml.push_str("        run: |\n          set -euo pipefail\n");
    if job == "production" {
        // Promotion reuses the commit-tagged image pushed by the earlier CI run.
        // It does not rebuild on a manual production dispatch.
        yaml.push_str("          GITPILOT_IMAGE=\"ghcr.io/${GITHUB_REPOSITORY,,}:${GITHUB_SHA}\"\n          export GITPILOT_IMAGE\n");
    }
    // Do not leave registry credentials on a shared self-hosted runner.
    yaml.push_str("          trap 'docker logout ghcr.io >/dev/null 2>&1 || true' EXIT\n");
    yaml.push_str("          printf '%s' \"$GH_TOKEN\" | docker login ghcr.io -u \"$GITHUB_ACTOR\" --password-stdin\n");
    yaml.push_str(&format!(
        "          docker compose -f '{}' pull\n",
        info.compose_file
    ));
    yaml.push_str(&format!(
        "          docker compose -f '{}' up -d --wait\n",
        info.compose_file
    ));
    yaml.push_str(&format!(
        "          curl --fail --location --retry 5 --retry-delay 3 --max-time 10 '{}'\n",
        info.health_url
    ));
}

fn check_settings(settings: &PipelineConfig) -> Result<()> {
    if !safe_ci_identity(&settings.default_branch) {
        bail!("Unsafe branch name in gitpilot.toml");
    }
    if !settings.integration_branch.is_empty() && !safe_ci_identity(&settings.integration_branch) {
        bail!("Unsafe integration_branch in gitpilot.toml");
    }
    for env in &settings.environments {
        if !env.branch.is_empty() && !safe_ci_identity(&env.branch) {
            bail!("Unsafe branch for environment {}", env.name);
        }
    }
    settings.security.validate()?;
    let mut names = std::collections::BTreeSet::new();
    for env in &settings.environments {
        env.validate()?;
        if !names.insert(env.name.as_str()) {
            bail!("Duplicate environment '{}' in gitpilot.toml", env.name);
        }
    }
    if let Some(ci) = &settings.ci {
        ci.validate()?;
    }
    settings.validate_actions()
}

/// Postgres image of the throwaway CI database.
pub const CI_POSTGRES_IMAGE: &str = "postgres:17-alpine";
/// URL of the throwaway CI database (trust auth inside the job's network: no password).
pub const CI_DATABASE_URL: &str = "postgresql://ci@localhost:5432/app";

/// What the `ci` job needs, detected from the project: Prisma on PostgreSQL gets a
/// throwaway Postgres, its datasource variables and migrations; `*SECRET*` keys of
/// `.env.example` become per-run random values.
pub fn detect_ci(project: &Path, kind: ProjectKind) -> crate::config::CiSettings {
    let mut ci = crate::config::CiSettings::default();
    if kind != ProjectKind::Node {
        return ci;
    }
    if let Ok(schema) = fs::read_to_string(project.join("prisma/schema.prisma")) {
        let datasource = schema
            .split("datasource")
            .nth(1)
            .and_then(|rest| rest.split('}').next())
            .unwrap_or("");
        if datasource.contains("\"postgresql\"") || datasource.contains("\"postgres\"") {
            ci.database = "postgres".to_owned();
            for part in datasource.split("env(\"").skip(1) {
                if let Some(name) = part.split('"').next()
                    && !name.is_empty()
                    && !ci.database_env.iter().any(|n| n == name)
                {
                    ci.database_env.push(name.to_owned());
                }
            }
            if ci.database_env.is_empty() {
                ci.database_env.push("DATABASE_URL".to_owned());
            }
            // Explicit: npm may skip install scripts (allowScripts / --ignore-scripts).
            ci.before_build.push("npx prisma generate".to_owned());
            ci.before_build
                .push(if project.join("prisma/migrations").is_dir() {
                    "npx prisma migrate deploy".to_owned()
                } else {
                    "npx prisma db push --skip-generate".to_owned()
                });
        }
    }
    if let Ok(example) = fs::read_to_string(project.join(".env.example")) {
        for line in example.lines() {
            let line = line.trim().trim_start_matches("export ").trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((key, _)) = line.split_once('=') else {
                continue;
            };
            let key = key.trim();
            if key.to_ascii_uppercase().contains("SECRET")
                && !ci.random_env.iter().any(|k| k == key)
                && !ci.database_env.iter().any(|k| k == key)
            {
                ci.random_env.push(key.to_owned());
            }
        }
    }
    ci.random_env.retain(|k| {
        let mut c = k.chars();
        matches!(c.next(), Some(x) if x.is_ascii_alphabetic() || x == '_')
            && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
    });
    ci
}

fn yaml_single(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `services:` + `env:` of the ci job (empty when nothing is configured).
fn ci_job_context(ci: &crate::config::CiSettings) -> String {
    let mut out = String::new();
    if ci.database == "postgres" {
        out.push_str(&format!(
            "    services:\n      postgres:\n        image: {CI_POSTGRES_IMAGE}\n        env:\n          POSTGRES_USER: ci\n          POSTGRES_DB: app\n          POSTGRES_HOST_AUTH_METHOD: trust\n        ports:\n          - 5432:5432\n        options: >-\n          --health-cmd \"pg_isready -U ci -d app\"\n          --health-interval 5s\n          --health-timeout 5s\n          --health-retries 12\n"
        ));
    }
    let mut env = Vec::new();
    if ci.database == "postgres" {
        for name in &ci.database_env {
            env.push(format!("      {name}: '{CI_DATABASE_URL}'\n"));
        }
    }
    for (name, value) in &ci.env {
        env.push(format!("      {name}: {}\n", yaml_single(value)));
    }
    for (name, secret) in &ci.secrets {
        env.push(format!("      {name}: ${{{{ secrets.{secret} }}}}\n"));
    }
    if !env.is_empty() {
        out.push_str("    env:\n");
        for line in env {
            out.push_str(&line);
        }
    }
    out
}

/// Steps that run right after installing dependencies.
fn ci_setup_steps(ci: &crate::config::CiSettings) -> String {
    let mut out = String::new();
    if !ci.random_env.is_empty() {
        out.push_str(
            "      - name: Throwaway build-time secrets (random per run)\n        run: |\n",
        );
        for name in &ci.random_env {
            out.push_str(&format!(
                "          echo \"{name}=$(openssl rand -hex 32)\" >> \"$GITHUB_ENV\"\n"
            ));
        }
    }
    for command in &ci.before_build {
        out.push_str(&format!(
            "      - name: {}\n        run: {}\n",
            yaml_single(&format!("Before build: {command}")),
            yaml_single(command)
        ));
    }
    out
}

/// Generate the workflow, warning (as an event) when the configured project kind differs
/// from the detected one.
pub fn generate(ui: &dyn Ui, project: &Path, settings: &PipelineConfig) -> Result<String> {
    check_settings(settings)?;
    if settings.kind != ProjectKind::Other {
        let detected = project::detect(project)?;
        if detected != settings.kind {
            ui.warn(format!(
                "configured kind {} differs from detected {}",
                settings.kind, detected
            ));
        }
    }
    generate_yaml(project, settings)
}

/// Generate the GitHub Actions workflow for `settings` (pure; see [`generate`]).
pub fn generate_yaml(project: &Path, settings: &PipelineConfig) -> Result<String> {
    check_settings(settings)?;
    if settings.kind != ProjectKind::Other {
        project::detect(project)?;
    }
    let security = &settings.security;
    let branch = &settings.default_branch;
    let mut yaml = String::new();
    yaml.push_str(MANAGED_MARKER);
    yaml.push('\n');
    yaml.push_str("# Generated by GitPilot. Review before committing. Hand edits are detected: gitpilot pipeline validate, then resync or eject.\n");
    yaml.push_str("name: GitPilot CI/CD\n\n");
    yaml.push_str("on:\n  push:\n    branches:\n");
    yaml.push_str(&format!("      - '{branch}'\n"));
    if !settings.integration_branch.is_empty() && settings.integration_branch != *branch {
        yaml.push_str(&format!("      - '{}'\n", settings.integration_branch));
    }
    yaml.push_str("  pull_request:\n");
    if security.enabled && security.schedule {
        yaml.push_str(
            "  schedule:\n    - cron: '17 3 * * 1' # weekly re-scan for newly published CVEs\n",
        );
    }
    let targets = if settings.environments.is_empty() {
        "none, staging, production".to_owned()
    } else {
        std::iter::once("none")
            .chain(settings.environments.iter().map(|e| e.name.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    };
    yaml.push_str(&format!("  workflow_dispatch:\n    inputs:\n      target:\n        description: Deploy environment (none = CI and scans only)\n        required: true\n        type: choice\n        options: [{targets}]\n        default: none\n\n"));
    yaml.push_str("permissions:\n  contents: read\n\n");
    yaml.push_str("jobs:\n  ci:\n");
    if security.enabled && security.schedule {
        yaml.push_str("    if: github.event_name != 'schedule'\n");
    }
    let ci = settings.ci.clone().unwrap_or_default();
    yaml.push_str("    runs-on: ubuntu-latest\n");
    yaml.push_str(&ci_job_context(&ci));
    yaml.push_str("    steps:\n");
    yaml.push_str(&format!(
        "      - name: Checkout\n        uses: {}\n        with:\n          persist-credentials: false\n",
        uses(CHECKOUT, settings)
    ));
    yaml.push_str(&setup(settings.kind, project, settings));
    if settings.kind == ProjectKind::Node && node_manager(project) != "npm" {
        yaml.push_str("      - name: Enable Corepack\n        run: corepack enable\n");
    }
    if settings.kind == ProjectKind::Static {
        yaml.push_str("      - name: Check HTML entry point\n        run: test -f index.html\n");
    } else if settings.kind == ProjectKind::Other {
        yaml.push_str("      - name: Nothing to build\n        run: echo 'No build for this repository; the security job scans it.'\n");
    } else {
        for (index, step) in steps(project, settings.kind)?.into_iter().enumerate() {
            yaml.push_str(&format!(
                "      - name: {}\n        run: {}\n",
                step.name,
                shell(&step)
            ));
            if index == 0 {
                // After "Install dependencies".
                yaml.push_str(&ci_setup_steps(&ci));
            }
        }
    }
    let with_security = security.enabled
        && (security.secrets || security.sast || security.dependencies || security.iac);
    if with_security {
        yaml.push('\n');
        yaml.push_str(&security_job(security, &uses(CHECKOUT, settings)));
    }

    if !settings.environments.is_empty() {
        crate::deploy::environment_jobs(
            &mut yaml,
            project,
            settings,
            &uses(CHECKOUT, settings),
            with_security,
        )?;
    } else if settings.deploy.enabled {
        if !project.join("Dockerfile").exists() {
            bail!("Docker deployment requires a Dockerfile in the project root");
        }
        for target in [&settings.deploy.staging, &settings.deploy.production] {
            if !safe_deploy_target(target) {
                bail!(
                    "Invalid deployment target. Use safe Linux runner labels, absolute compose paths and HTTP health URLs."
                );
            }
        }
        let needs = if with_security {
            "[ci, security]"
        } else {
            "ci"
        };
        yaml.push_str(&format!("\n  build_image:\n    needs: {needs}\n"));
        yaml.push_str(&format!(
            "    if: {} && (github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.target == 'staging'))\n",
            on_branch(branch)
        ));
        yaml.push_str(
            r#"    runs-on: ubuntu-latest
    permissions:
      contents: read
      packages: write
    outputs:
      image: ${{ steps.publish.outputs.image }}
    steps:
"#,
        );
        yaml.push_str(&format!(
            "      - uses: {}\n        with:\n          persist-credentials: false\n",
            uses(CHECKOUT, settings)
        ));
        yaml.push_str(r#"      - name: Build, scan and publish GHCR image
        id: publish
        env:
          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
        run: |
          set -euo pipefail
          IMAGE="ghcr.io/${GITHUB_REPOSITORY,,}:${GITHUB_SHA}"
          docker build --pull --label "org.opencontainers.image.source=${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}" --tag "$IMAGE" .
"#);
        if security.enabled && security.container {
            yaml.push_str(&format!(
                "          # Block images with known {} vulnerabilities before they reach the registry\n          docker run --rm -v /var/run/docker.sock:/var/run/docker.sock '{}' image --scanners vuln --severity {} --exit-code 1 --no-progress \"$IMAGE\"\n",
                security.fail_on.trivy_at_or_above(),
                security.images.trivy,
                security.fail_on.trivy_at_or_above()
            ));
        }
        yaml.push_str(r#"          printf '%s' "$GH_TOKEN" | docker login ghcr.io -u "$GITHUB_ACTOR" --password-stdin
          docker push "$IMAGE"
          docker logout ghcr.io
          echo "image=$IMAGE" >> "$GITHUB_OUTPUT"
"#);
        add_deploy_job(
            &mut yaml,
            "staging",
            &settings.deploy.staging,
            branch,
            with_security,
        );
        add_deploy_job(
            &mut yaml,
            "production",
            &settings.deploy.production,
            branch,
            with_security,
        );
    }
    Ok(yaml)
}

/// First line of every workflow GitPilot generates (v0.5.0+). Files without it (or the
/// v0.2-v0.4 header) are never overwritten.
pub const MANAGED_MARKER: &str = "# managed-by: gitpilot";
const LEGACY_HEADER: &str = "# Generated by GitPilot.";

/// `sha256:<hex>` of a workflow's content (stored as `workflow_hash` in gitpilot.toml).
pub fn content_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// Whether the workflow text was written by GitPilot (marker, or the pre-v0.5 header).
pub fn has_marker(text: &str) -> bool {
    let first = text.lines().next().unwrap_or_default().trim();
    first == MANAGED_MARKER || first.starts_with(LEGACY_HEADER)
}

/// Workflow text without GitPilot's leading header comments (for comparisons that must
/// not flag a pre-v0.5 header as a change).
fn body(text: &str) -> &str {
    let mut rest = text;
    while let Some(line) = rest.lines().next() {
        let trimmed = line.trim();
        if trimmed == MANAGED_MARKER || trimmed.starts_with(LEGACY_HEADER) {
            rest = rest[line.len()..].trim_start_matches(['\r', '\n']);
        } else {
            break;
        }
    }
    rest.trim()
}

/// Path of GitPilot's workflow in a project.
pub fn workflow_path(project: &Path) -> PathBuf {
    project.join(".github/workflows/gitpilot.yml")
}

/// Refuse to replace a workflow GitPilot does not own.
fn ensure_overwritable(workflow: &Path) -> Result<()> {
    if let Ok(existing) = fs::read_to_string(workflow)
        && !has_marker(&existing)
    {
        bail!(
            "{} is not managed by GitPilot (no '{MANAGED_MARKER}' first line); GitPilot never overwrites it. Rename it or remove it yourself.",
            workflow.display()
        );
    }
    Ok(())
}

/// Write the generated workflow and record its hash (the caller saves `settings`).
fn write_managed(
    workflow: &Path,
    yaml: &str,
    settings: &mut PipelineConfig,
    force: bool,
) -> Result<()> {
    if force {
        ensure_overwritable(workflow)?;
    }
    util::safe_write(workflow, yaml, force)?;
    settings.managed = true;
    settings.workflow_hash = content_hash(yaml);
    Ok(())
}

const COMPOSE_EXAMPLE: &str = r#"# Copy this example to the destination GitPilot runner machine.
# The workflow passes GITPILOT_IMAGE as an environment variable.
services:
  app:
    image: ${GITPILOT_IMAGE:?Set GITPILOT_IMAGE}
    restart: unless-stopped
    ports:
      - "127.0.0.1:3000:3000"  # Adjust ports for YOUR application
    # env_file: /opt/gitpilot/secrets/my-app.env
    # healthcheck:
    #   test: ["CMD", "curl", "--fail", "http://127.0.0.1:3000/health"]
    #   interval: 10s
    #   timeout: 5s
    #   retries: 5
"#;

/// Pin state of one action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinStatus {
    /// "owner/repo@tag"
    pub action: String,
    /// `None` = still on the mutable tag.
    pub sha: Option<String>,
}

/// Result of `gitpilot pipeline init`.
#[derive(Debug, Clone, Serialize)]
pub struct PipelineInitResult {
    pub workflow: PathBuf,
    pub config: PathBuf,
    pub kind: ProjectKind,
    pub deploy_enabled: bool,
    pub pins: Vec<PinStatus>,
    pub warnings: Vec<String>,
}

/// Result of `gitpilot pipeline pin`.
#[derive(Debug, Clone, Serialize)]
pub struct PinResult {
    pub workflow: PathBuf,
    pub pins: Vec<PinStatus>,
    pub warnings: Vec<String>,
}

/// Resolves `owner/repo@tag` to a commit SHA (gh in production, a stub in tests).
pub type Resolver<'a> = &'a dyn Fn(&str) -> Result<String>;

pub fn init(
    ui: &dyn Ui,
    project_path: &Path,
    with_deploy: bool,
    force: bool,
) -> Result<PipelineInitResult> {
    init_with(ui, project_path, with_deploy, force, &gh_resolve)
}

/// [`init`] with an injectable pin resolver.
pub fn init_with(
    ui: &dyn Ui,
    project_path: &Path,
    with_deploy: bool,
    force: bool,
    resolve: Resolver,
) -> Result<PipelineInitResult> {
    let project = util::project_path(Some(project_path.to_path_buf()))?;
    let workflow = project.join(".github/workflows/gitpilot.yml");
    if workflow.exists() && !force {
        bail!(
            "Workflow already exists: {}. Use --force to replace the generated workflow.",
            workflow.display()
        );
    }
    let mut settings = if config::pipeline_file(&project).exists() {
        config::read_pipeline(&project)?
    } else {
        let kind = project::detect(&project)?;
        let name = project
            .file_name()
            .context("Invalid project path")?
            .to_string_lossy()
            .to_string();
        let default_branch =
            crate::git::current_branch(&project).unwrap_or_else(|_| "main".to_owned());
        PipelineConfig {
            name,
            kind,
            default_branch,
            ci: Some(detect_ci(&project, kind)),
            ..PipelineConfig::default()
        }
    };
    if with_deploy {
        ui.info("Enabling Docker/GHCR build and self-hosted runner deployments.");
        ui.info(
            "IMPORTANT: runners, private registry access, compose files, health URLs and environments must be configured before it can deploy.",
        );
        settings.deploy.enabled = true;
    }
    let mut warnings = Vec::new();
    if settings.pin_actions {
        warnings = pin_actions_with(&mut settings, false, resolve);
        report_pins(ui, &settings, &warnings);
    }
    let yaml = generate(ui, &project, &settings)?;
    write_managed(&workflow, &yaml, &mut settings, force)?;
    config::write_pipeline(&project, &settings)?;
    if settings.deploy.enabled {
        let example = project.join("deploy/compose.yml.example");
        if !example.exists() {
            util::safe_write(&example, COMPOSE_EXAMPLE, false)?;
        }
    }
    Ok(PipelineInitResult {
        workflow,
        config: config::pipeline_file(&project),
        kind: settings.kind,
        deploy_enabled: settings.deploy.enabled,
        pins: pin_statuses(&settings),
        warnings,
    })
}

fn pin_statuses(settings: &PipelineConfig) -> Vec<PinStatus> {
    required_actions(settings.kind)
        .into_iter()
        .map(|action| PinStatus {
            action: action.to_owned(),
            sha: settings.actions.get(action).cloned(),
        })
        .collect()
}

fn report_pins(ui: &dyn Ui, settings: &PipelineConfig, warnings: &[String]) {
    ui.event(Event::ActionPins {
        pins: pin_statuses(settings),
    });
    for warning in warnings {
        ui.warn(warning.clone());
    }
    if !warnings.is_empty() {
        ui.notice(
            "Unpinned actions keep their tag. Fix the cause, then run: gitpilot pipeline pin",
        );
    }
}

/// Re-resolve every action to its current commit SHA and regenerate the workflow.
pub fn pin(ui: &dyn Ui, project_path: &Path) -> Result<PinResult> {
    pin_with(ui, project_path, &gh_resolve)
}

fn pin_with(ui: &dyn Ui, project_path: &Path, resolve: Resolver) -> Result<PinResult> {
    let project = util::project_path(Some(project_path.to_path_buf()))?;
    let mut settings = config::read_pipeline(&project)?;
    if !settings.managed {
        bail!(
            "The workflow is not managed by GitPilot (ejected: managed = false in gitpilot.toml)."
        );
    }
    settings.pin_actions = true;
    let warnings = pin_actions_with(&mut settings, true, resolve);
    report_pins(ui, &settings, &warnings);
    let yaml = generate(ui, &project, &settings)?;
    let workflow = workflow_path(&project);
    write_managed(&workflow, &yaml, &mut settings, true)?;
    config::write_pipeline(&project, &settings)?;
    Ok(PinResult {
        workflow,
        pins: pin_statuses(&settings),
        warnings,
    })
}

/// Result of `gitpilot pipeline validate` (problems are also emitted as warnings).
#[derive(Debug, Clone, Serialize)]
pub struct ValidateReport {
    pub name: String,
    pub kind: ProjectKind,
    pub workflow: PathBuf,
    pub deploy_enabled: bool,
    /// The workflow file differs from what GitPilot would generate now.
    pub modified: bool,
    /// Actions still on mutable tags although `pin_actions` is on.
    pub unpinned: Vec<String>,
    /// gitpilot.toml `managed` (false after eject).
    pub managed: bool,
    /// The workflow starts with GitPilot's marker (or the pre-v0.5 header).
    pub marker: bool,
    /// The file is not what GitPilot last wrote (hash mismatch): someone edited it.
    /// Offer re-sync (overwrite with generated) or eject (stop managing).
    pub hand_edited: bool,
}

pub fn validate(ui: &dyn Ui, project_path: &Path) -> Result<ValidateReport> {
    let project = util::project_path(Some(project_path.to_path_buf()))?;
    let settings = config::read_pipeline(&project)?;
    let yaml = generate(ui, &project, &settings)?;
    let path = project.join(".github/workflows/gitpilot.yml");
    if !path.is_file() {
        bail!("Missing generated workflow. Run: gitpilot pipeline init");
    }
    let current = fs::read_to_string(&path)?;
    let modified = body(&yaml) != body(&current);
    let marker = has_marker(&current);
    let hand_edited = settings.managed
        && if settings.workflow_hash.is_empty() {
            modified
        } else {
            content_hash(&current) != settings.workflow_hash
        };
    if !settings.managed {
        ui.notice("workflow is not managed by GitPilot (ejected); it is never regenerated.");
    } else if modified {
        ui.warn("workflow has been modified since generation. Review the differences.");
    }
    if hand_edited {
        ui.warn(
            "workflow was edited by hand. Re-sync to overwrite it with the generated version (gitpilot pipeline resync) or stop managing it (gitpilot pipeline eject).",
        );
    }
    let mut unpinned = Vec::new();
    if settings.pin_actions {
        unpinned = required_actions(settings.kind)
            .into_iter()
            .filter(|a| !settings.actions.contains_key(*a))
            .map(str::to_owned)
            .collect();
        if !unpinned.is_empty() {
            ui.warn(format!(
                "unpinned actions (mutable tags): {}. Run: gitpilot pipeline pin",
                unpinned.join(", ")
            ));
        }
    }
    Ok(ValidateReport {
        name: settings.name,
        kind: settings.kind,
        workflow: path,
        deploy_enabled: settings.deploy.enabled,
        modified,
        unpinned,
        managed: settings.managed,
        marker,
        hand_edited,
    })
}

/// Regenerate GitPilot's (managed) workflow from `settings` and save both files.
pub fn rewrite_managed(ui: &dyn Ui, project: &Path, settings: &mut PipelineConfig) -> Result<()> {
    if !settings.managed {
        bail!("The workflow is not managed by GitPilot (ejected).");
    }
    let yaml = generate(ui, project, settings)?;
    let workflow = workflow_path(project);
    let exists = workflow.exists();
    write_managed(&workflow, &yaml, settings, exists)?;
    config::write_pipeline(project, settings)
}

/// Result of `gitpilot pipeline resync` / `eject`.
#[derive(Debug, Clone, Serialize)]
pub struct ManagedResult {
    pub workflow: PathBuf,
    pub managed: bool,
    pub workflow_hash: String,
}

/// Overwrite GitPilot's workflow with the generated version (recorded pins, no network)
/// and record its hash. Refuses ejected projects and files without the marker.
pub fn resync(ui: &dyn Ui, project_path: &Path) -> Result<ManagedResult> {
    let project = util::project_path(Some(project_path.to_path_buf()))?;
    let mut settings = config::read_pipeline(&project)?;
    if !settings.managed {
        bail!(
            "The workflow is not managed by GitPilot (ejected). Set managed = true in gitpilot.toml to manage it again."
        );
    }
    if settings.ci.is_none() {
        // Files from before [ci] existed: detect once and record it in gitpilot.toml.
        let detected = detect_ci(&project, settings.kind);
        if !detected.is_empty() {
            ui.info("Added [ci] to gitpilot.toml (detected: throwaway database / build-time values). Review it.");
        }
        settings.ci = Some(detected);
    }
    let yaml = generate(ui, &project, &settings)?;
    let workflow = workflow_path(&project);
    write_managed(&workflow, &yaml, &mut settings, true)?;
    config::write_pipeline(&project, &settings)?;
    Ok(ManagedResult {
        workflow,
        managed: true,
        workflow_hash: settings.workflow_hash,
    })
}

/// Stop managing the workflow: `managed = false` in gitpilot.toml. The workflow file is
/// left exactly as it is.
pub fn eject(project_path: &Path) -> Result<ManagedResult> {
    let project = util::project_path(Some(project_path.to_path_buf()))?;
    let mut settings = config::read_pipeline(&project)?;
    settings.managed = false;
    config::write_pipeline(&project, &settings)?;
    Ok(ManagedResult {
        workflow: workflow_path(&project),
        managed: false,
        workflow_hash: settings.workflow_hash,
    })
}

/// npm, pnpm, yarn and corepack are `.cmd` shims on Windows; `Command::new("npm")` only
/// looks for `npm.exe` and fails, so name the shim explicitly.
pub fn local_program(program: &str) -> String {
    if cfg!(windows) && matches!(program, "npm" | "npx" | "pnpm" | "yarn" | "corepack") {
        format!("{program}.cmd")
    } else {
        program.to_owned()
    }
}

/// Python interpreter used to create the isolated environment.
fn python_launcher() -> Option<Vec<&'static str>> {
    let candidates: &[&[&'static str]] = if cfg!(windows) {
        &[&["py", "-3"], &["python"], &["python3"]]
    } else {
        &[&["python3"], &["python"]]
    };
    candidates.iter().find_map(|c| {
        process::command(c[0])
            .args(&c[1..])
            .arg("--version")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|_| c.to_vec())
    })
}

/// Local Python CI runs in a per-project virtualenv under the user cache directory, so
/// `pip install` never touches the global interpreter and nothing is written to the repo.
fn local_python_env(ui: &dyn Ui, project: &Path) -> Result<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    project.hash(&mut hasher);
    let name = project
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "project".to_owned());
    let dir = directories::BaseDirs::new()
        .context("No user cache directory")?
        .cache_dir()
        .join("gitpilot")
        .join("venvs")
        .join(format!("{name}-{:016x}", hasher.finish()));
    let python = if cfg!(windows) {
        dir.join("Scripts").join("python.exe")
    } else {
        dir.join("bin").join("python")
    };
    if !python.exists() {
        let launcher =
            python_launcher().context("Python 3 not found (tried py, python, python3)")?;
        ui.info(format!("Creating isolated virtualenv: {}", dir.display()));
        let dir_arg = dir.display().to_string();
        let mut args: Vec<&str> = launcher[1..].to_vec();
        args.extend(["-m", "venv", &dir_arg]);
        let status = ui
            .run_child(&ChildCommand::new(
                ChildPurpose::LocalCi,
                launcher[0],
                &args,
            ))
            .context("Could not create virtualenv")?;
        if !status.success() {
            bail!("python -m venv failed with {status}");
        }
    } else {
        ui.info(format!("Using isolated virtualenv: {}", dir.display()));
    }
    Ok(python)
}

/// Result of `gitpilot pipeline run`.
#[derive(Debug, Clone, Serialize)]
pub struct LocalCiResult {
    pub project: String,
    /// Steps that ran and passed.
    pub steps: Vec<CiStepPlan>,
    /// Security scan report (when `[security] enabled`); it passed.
    pub security: Option<ScanReport>,
}

/// Run the detected CI steps locally, then the security scan. A failing scan returns
/// [`crate::error::SecurityGateFailed`] (with the report).
pub fn run_local(ui: &dyn Ui, project_path: &Path, yes: bool) -> Result<LocalCiResult> {
    let project = util::project_path(Some(project_path.to_path_buf()))?;
    let settings = config::read_pipeline(&project)?;
    if project::detect(&project)? != settings.kind {
        bail!("Detected project type differs from gitpilot.toml. Fix the config first.");
    }
    let static_site = settings.kind == ProjectKind::Static;
    let plan: Vec<CiStepPlan> = if static_site {
        vec![]
    } else {
        steps(&project, settings.kind)?
            .iter()
            .map(|step| CiStepPlan {
                name: step.name.to_owned(),
                command: shell(step),
            })
            .collect()
    };
    ui.event(Event::LocalCiPlan {
        project: settings.name.clone(),
        static_site,
        steps: plan,
    });
    util::ask(
        ui,
        ConfirmKind::LocalCi,
        "Execute project code and build scripts locally?",
        yes,
    )?;
    if static_site {
        if !project.join("index.html").is_file() {
            bail!("Missing index.html");
        }
        ui.info("Static website check passed.");
        return Ok(LocalCiResult {
            project: settings.name,
            steps: vec![CiStepPlan {
                name: "Check HTML entry point".to_owned(),
                command: "test -f index.html".to_owned(),
            }],
            security: None,
        });
    }
    let python = if settings.kind == ProjectKind::Python {
        Some(local_python_env(ui, &project)?)
    } else {
        None
    };
    let mut done = Vec::new();
    for step in steps(&project, settings.kind)? {
        let label = format!("{}: {}", step.name, shell(&step));
        ui.step_started(StepKind::LocalCi, &label);
        let program = match (&python, step.program) {
            (Some(venv_python), "python") => venv_python.display().to_string(),
            _ => local_program(step.program),
        };
        let command = ChildCommand::new(ChildPurpose::LocalCi, &program, &step.args)
            .cwd(Some(&project))
            .env("CI", "true");
        let status = ui.run_child(&command);
        let ok = matches!(&status, Ok(s) if s.success());
        ui.step_finished(StepKind::LocalCi, &label, ok);
        let status = status.with_context(|| format!("Missing local tool: {program}"))?;
        if !status.success() {
            bail!("CI stopped: {} failed with {status}", step.name);
        }
        done.push(CiStepPlan {
            name: step.name.to_owned(),
            command: shell(&step),
        });
    }
    ui.info("\nAll configured local CI checks passed.");
    let mut security = None;
    if settings.security.enabled {
        ui.info("\n[GitPilot CI] Security scan (same gate as the GitHub workflow)");
        let report = scan::run(ui, ScanRequest::new(project.clone()))?;
        scan::enforce_gate(&report)?;
        security = Some(report);
    }
    Ok(LocalCiResult {
        project: settings.name,
        steps: done,
        security,
    })
}

/// GitHub Actions runs as shown by `gh run list`.
pub fn status(ui: &dyn Ui, project_path: &Path) -> Result<()> {
    auth::require()?;
    let path = util::project_path(Some(project_path.to_path_buf()))?;
    let repo = github::repo_from_cwd(&path)?;
    process::interactive(
        ui,
        ChildPurpose::GitHub,
        "gh",
        &[
            "run",
            "list",
            "--repo",
            &repo,
            "--workflow",
            "gitpilot.yml",
            "--limit",
            "10",
        ],
        None,
    )
}

/// One GitHub Actions run of [`runs`].
#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    pub id: u64,
    pub title: String,
    pub workflow: String,
    pub branch: String,
    pub event: String,
    /// queued / in_progress / completed
    pub status: String,
    /// success / failure / cancelled / ... (empty while running)
    pub conclusion: String,
    pub created_at: String,
    pub url: String,
}

/// Typed list of recent runs for the project's repository (all workflows).
pub fn runs(project_path: &Path, limit: u32) -> Result<Vec<RunSummary>> {
    auth::require()?;
    let path = util::project_path(Some(project_path.to_path_buf()))?;
    let repo = github::repo_from_cwd(&path)?;
    let limit = limit.to_string();
    let text = process::capture(
        "gh",
        &[
            "run",
            "list",
            "--repo",
            &repo,
            "--limit",
            &limit,
            "--json",
            "databaseId,displayTitle,workflowName,headBranch,event,status,conclusion,createdAt,url",
        ],
        None,
    )?;
    parse_runs(&text)
}

fn parse_runs(json: &str) -> Result<Vec<RunSummary>> {
    let value: Value = serde_json::from_str(json).context("Invalid gh run list JSON")?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    Ok(value
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| RunSummary {
            id: r["databaseId"].as_u64().unwrap_or_default(),
            title: text(&r["displayTitle"]),
            workflow: text(&r["workflowName"]),
            branch: text(&r["headBranch"]),
            event: text(&r["event"]),
            status: text(&r["status"]),
            conclusion: text(&r["conclusion"]),
            created_at: text(&r["createdAt"]),
            url: text(&r["url"]),
        })
        .collect())
}

/// `gh run watch` (interactive: the CLI attaches the terminal).
pub fn watch(ui: &dyn Ui, project_path: &Path) -> Result<()> {
    auth::require()?;
    let path = util::project_path(Some(project_path.to_path_buf()))?;
    let repo = github::repo_from_cwd(&path)?;
    process::interactive(
        ui,
        ChildPurpose::Watch,
        "gh",
        &["run", "watch", "--repo", &repo],
        None,
    )
}

/// Result of `gitpilot deploy`.
#[derive(Debug, Clone, Serialize)]
pub struct DeployResult {
    pub repository: String,
    pub target: Target,
    pub git_ref: String,
}

/// Dispatch the deployment workflow. Always asks (never skipped by --yes).
pub fn deploy(ui: &dyn Ui, project_path: &Path, target: Target) -> Result<DeployResult> {
    auth::require()?;
    let path = util::project_path(Some(project_path.to_path_buf()))?;
    let settings = config::read_pipeline(&path)?;
    if !settings.deploy.enabled {
        bail!(
            "Deployment not enabled. Generate it with: gitpilot pipeline init --with-deploy --force"
        );
    }
    if !path.join(".github/workflows/gitpilot.yml").exists() {
        bail!("Missing GitPilot workflow; run pipeline init");
    }
    let repo = github::repo_from_cwd(&path)?;
    ui.event(Event::DeployPlan {
        repository: repo.clone(),
        target,
        git_ref: settings.default_branch.clone(),
    });
    let question = if target == Target::Production {
        "Trigger PRODUCTION deployment? This may change a live server."
    } else {
        "Trigger staging deployment?"
    };
    util::ask(ui, ConfirmKind::Deploy(target), question, false)?;
    let input = format!("target={target}");
    process::interactive(
        ui,
        ChildPurpose::GitHub,
        "gh",
        &[
            "workflow",
            "run",
            "gitpilot.yml",
            "--repo",
            &repo,
            "--ref",
            &settings.default_branch,
            "-f",
            &input,
        ],
        None,
    )?;
    Ok(DeployResult {
        repository: repo,
        target,
        git_ref: settings.default_branch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shell_escapes_values() {
        assert_eq!(sh_quote("--release"), "--release");
        assert_eq!(sh_quote("it's dangerous"), "'it'\\''s dangerous'");
    }
    #[test]
    fn branch_rejects_injection() {
        assert!(!safe_ci_identity("main'; echo bad"));
        assert!(safe_ci_identity("release/1.0"));
    }
    #[test]
    fn generated_rust_workflow_contains_tests() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let cfg = PipelineConfig {
            kind: ProjectKind::Rust,
            ..PipelineConfig::default()
        };
        let output = generate_yaml(tmp.path(), &cfg).unwrap();
        assert!(output.contains("cargo test"));
        assert!(output.contains("pull_request:"));
        assert!(!output.contains("deploy_production:"));
    }
    #[test]
    fn deployment_generation_requires_dockerfile() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let mut cfg = PipelineConfig {
            kind: ProjectKind::Rust,
            ..PipelineConfig::default()
        };
        cfg.deploy.enabled = true;
        assert!(generate_yaml(tmp.path(), &cfg).is_err());
    }

    const SHA_A: &str = "1111111111111111111111111111111111111111";
    const SHA_B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn actions_are_pinned_to_commit_shas_when_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("go.mod"), "module x\n").unwrap();
        let mut cfg = PipelineConfig {
            kind: ProjectKind::Go,
            ..PipelineConfig::default()
        };
        cfg.actions
            .insert("actions/old@v1".to_owned(), SHA_A.to_owned());
        let warnings = pin_actions_with(&mut cfg, false, &|_| Ok(SHA_A.to_owned()));
        assert!(warnings.is_empty());
        assert!(
            !cfg.actions.contains_key("actions/old@v1"),
            "stale pins dropped"
        );
        let y = generate_yaml(tmp.path(), &cfg).unwrap();
        assert!(y.contains(&format!("uses: actions/checkout@{SHA_A} # v7")));
        assert!(y.contains(&format!("uses: actions/setup-go@{SHA_A} # v6")));
        assert!(!y.contains("@v7\n"), "no mutable tags left");
    }

    #[test]
    fn unresolvable_actions_stay_on_tags_with_warning() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let mut cfg = PipelineConfig {
            kind: ProjectKind::Rust,
            ..PipelineConfig::default()
        };
        let warnings = pin_actions_with(&mut cfg, false, &|_| anyhow::bail!("offline"));
        assert_eq!(warnings.len(), 1);
        assert!(
            generate_yaml(tmp.path(), &cfg)
                .unwrap()
                .contains("uses: actions/checkout@v7")
        );
    }

    #[test]
    fn refresh_re_resolves_existing_pins() {
        let mut cfg = PipelineConfig {
            kind: ProjectKind::Rust,
            ..PipelineConfig::default()
        };
        cfg.actions.insert(CHECKOUT.to_owned(), SHA_A.to_owned());
        let new_sha = "2222222222222222222222222222222222222222";
        pin_actions_with(&mut cfg, false, &|_| Ok(new_sha.to_owned()));
        assert_eq!(cfg.actions[CHECKOUT], SHA_A);
        pin_actions_with(&mut cfg, true, &|_| Ok(new_sha.to_owned()));
        assert_eq!(cfg.actions[CHECKOUT], new_sha);
    }

    #[test]
    fn go_uses_existing_setup_go_major() {
        assert_eq!(SETUP_GO, "actions/setup-go@v6");
    }

    #[test]
    fn yarn_classic_vs_berry_install_flags() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("package.json"), r#"{"scripts":{}}"#).unwrap();
        fs::write(tmp.path().join("yarn.lock"), "").unwrap();
        let classic = steps(tmp.path(), ProjectKind::Node).unwrap();
        assert_eq!(classic[0].args, vec!["install", "--frozen-lockfile"]);
        fs::write(
            tmp.path().join("package.json"),
            r#"{"packageManager":"yarn@4.5.0","scripts":{}}"#,
        )
        .unwrap();
        let berry = steps(tmp.path(), ProjectKind::Node).unwrap();
        assert_eq!(berry[0].args, vec!["install", "--immutable"]);
    }

    #[test]
    fn python_compile_check_skips_virtualenvs() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("requirements.txt"), "").unwrap();
        let s = steps(tmp.path(), ProjectKind::Python).unwrap();
        let compile = s.iter().find(|s| s.name == "Syntax check").unwrap();
        assert!(compile.args.contains(&PY_COMPILE_EXCLUDE));
        let re = regex::Regex::new(PY_COMPILE_EXCLUDE).unwrap();
        assert!(re.is_match("./.venv/lib/site.py"));
        assert!(re.is_match(".\\venv\\Lib\\x.py"));
        assert!(!re.is_match("./src/app.py"));
    }

    #[test]
    fn windows_node_shims_get_cmd_suffix() {
        let expected = if cfg!(windows) { "npm.cmd" } else { "npm" };
        assert_eq!(local_program("npm"), expected);
        assert_eq!(local_program("cargo"), "cargo");
    }

    fn rust_project_with_docker() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        fs::write(tmp.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        tmp
    }

    #[test]
    fn security_job_runs_all_scanners_with_pinned_images() {
        let tmp = rust_project_with_docker();
        let cfg = PipelineConfig {
            kind: ProjectKind::Rust,
            ..PipelineConfig::default()
        };
        let y = generate_yaml(tmp.path(), &cfg).unwrap();
        assert!(y.contains("  security:"));
        assert!(y.contains("fetch-depth: 0"));
        assert!(y.contains("zricethezav/gitleaks:v8.30.1' git /src"));
        assert!(
            y.contains("semgrep scan --metrics=off --error --config 'p/default' --severity ERROR")
        );
        assert!(y.contains("fs --scanners vuln --severity HIGH,CRITICAL --exit-code 1"));
        assert!(y.contains("fs --scanners misconfig"));
        assert!(y.contains("aquasec/trivy:0.69.3"));
        assert!(y.contains("schedule:"));
        assert!(y.contains("if: github.event_name != 'schedule'"));
        assert!(
            !y.contains("uses: aquasecurity/"),
            "no third-party scanner actions"
        );
    }

    #[test]
    fn security_can_be_disabled_or_tuned() {
        let tmp = rust_project_with_docker();
        let mut cfg = PipelineConfig {
            kind: ProjectKind::Rust,
            ..PipelineConfig::default()
        };
        cfg.security.enabled = false;
        let y = generate_yaml(tmp.path(), &cfg).unwrap();
        assert!(!y.contains("  security:") && !y.contains("schedule:"));

        cfg.security.enabled = true;
        cfg.security.sast = false;
        cfg.security.fail_on = crate::scan::Severity::Medium;
        cfg.security.ignore = vec!["tests/fixtures/**".to_owned()];
        let y = generate_yaml(tmp.path(), &cfg).unwrap();
        assert!(!y.contains("semgrep"));
        assert!(y.contains("--severity MEDIUM,HIGH,CRITICAL"));
        assert!(y.contains("--skip-dirs 'tests/fixtures/**'"));
    }

    #[test]
    fn deploy_jobs_are_locked_to_default_branch_and_scan_image() {
        let tmp = rust_project_with_docker();
        let mut cfg = PipelineConfig {
            kind: ProjectKind::Rust,
            ..PipelineConfig::default()
        };
        cfg.deploy.enabled = true;
        let y = generate_yaml(tmp.path(), &cfg).unwrap();
        let guard = "github.ref == 'refs/heads/main'";
        for job in [
            "  build_image:",
            "  deploy_staging:",
            "  deploy_production:",
        ] {
            let start = y.find(job).unwrap();
            let body = &y[start..];
            let if_line = body
                .lines()
                .find(|l| l.trim_start().starts_with("if:"))
                .unwrap();
            assert!(
                if_line.contains(guard),
                "{job} missing branch guard: {if_line}"
            );
        }
        assert!(y.contains("needs: [ci, security]"));
        assert!(y.contains("image --scanners vuln --severity HIGH,CRITICAL --exit-code 1"));
        assert!(y.contains("group: gitpilot-deploy-production"));
        assert!(y.contains("trap 'docker logout ghcr.io"));
        assert!(y.contains("options: [none, staging, production]"));
    }

    // ------------------------------------------------ engine events (RecordingUi)

    use crate::ui::RecordingUi;

    fn rust_project_with_config(pins: bool) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let cfg = PipelineConfig {
            name: "x".to_owned(),
            kind: ProjectKind::Rust,
            pin_actions: pins,
            ..PipelineConfig::default()
        };
        config::write_pipeline(tmp.path(), &cfg).unwrap();
        tmp
    }

    #[test]
    fn pin_failures_are_reported_as_warning_events() {
        let tmp = rust_project_with_config(true);
        let ui = RecordingUi::default();
        let result = pin_with(&ui, tmp.path(), &|_| anyhow::bail!("offline")).unwrap();
        assert_eq!(
            result.pins,
            vec![PinStatus {
                action: CHECKOUT.to_owned(),
                sha: None
            }]
        );
        assert!(ui.has(|e| matches!(e, Event::ActionPins { pins } if pins[0].sha.is_none())));
        let warnings = ui.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("actions/checkout@v7: offline"));
        assert!(ui.has(|e| matches!(
            e,
            Event::Notice { message } if message.contains("gitpilot pipeline pin")
        )));
        assert!(ui.confirmations().is_empty());
    }

    #[test]
    fn init_pins_writes_workflow_and_validate_is_clean() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let ui = RecordingUi::default();
        let result = init_with(&ui, tmp.path(), false, false, &|_| Ok(SHA_A.to_owned())).unwrap();
        assert_eq!(result.kind, ProjectKind::Rust);
        assert_eq!(result.pins[0].sha.as_deref(), Some(SHA_A));
        assert!(result.warnings.is_empty() && ui.warnings().is_empty());
        let yaml = fs::read_to_string(&result.workflow).unwrap();
        assert!(yaml.contains(&format!("actions/checkout@{SHA_A} # v7")));

        let ui = RecordingUi::default();
        let report = validate(&ui, tmp.path()).unwrap();
        assert!(!report.modified && report.unpinned.is_empty());
        assert!(ui.warnings().is_empty(), "{:?}", ui.warnings());

        // Hand-edited workflow -> warning event, still valid.
        fs::write(&result.workflow, "name: changed\n").unwrap();
        let ui = RecordingUi::default();
        assert!(validate(&ui, tmp.path()).unwrap().modified);
        assert!(ui.warnings()[0].starts_with("workflow has been modified"));
        // Existing workflow is not replaced without force.
        assert!(init_with(&ui, tmp.path(), false, false, &|_| Ok(SHA_A.to_owned())).is_err());
    }

    #[test]
    fn validate_warns_about_unpinned_actions_and_kind_mismatch() {
        let tmp = rust_project_with_config(true);
        let ui = RecordingUi::default();
        let yaml = generate(&ui, tmp.path(), &config::read_pipeline(tmp.path()).unwrap()).unwrap();
        util::safe_write(
            &tmp.path().join(".github/workflows/gitpilot.yml"),
            &yaml,
            false,
        )
        .unwrap();
        let report = validate(&ui, tmp.path()).unwrap();
        assert_eq!(report.unpinned, vec![CHECKOUT.to_owned()]);
        assert!(
            ui.warnings()
                .iter()
                .any(|w| w.starts_with("unpinned actions (mutable tags): actions/checkout@v7"))
        );

        let mut cfg = config::read_pipeline(tmp.path()).unwrap();
        cfg.kind = ProjectKind::Go;
        let ui = RecordingUi::default();
        assert!(generate(&ui, tmp.path(), &cfg).is_ok());
        assert_eq!(
            ui.warnings(),
            vec!["configured kind Go differs from detected Rust".to_owned()]
        );
    }

    fn static_site() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("index.html"), "<h1>hi</h1>").unwrap();
        let mut cfg = PipelineConfig {
            name: "site".to_owned(),
            kind: ProjectKind::Static,
            ..PipelineConfig::default()
        };
        cfg.security.enabled = false;
        config::write_pipeline(tmp.path(), &cfg).unwrap();
        tmp
    }

    #[test]
    fn local_ci_shows_plan_then_asks_before_running_anything() {
        let tmp = static_site();
        let ui = RecordingUi::answering(false);
        let err = run_local(&ui, tmp.path(), false).unwrap_err();
        assert!(crate::error::find::<crate::error::Cancelled>(&err).is_some());
        let events = ui.events();
        assert!(matches!(
            &events[0],
            Event::LocalCiPlan { project, static_site: true, .. } if project == "site"
        ));
        assert_eq!(ui.confirmations()[0].kind, ConfirmKind::LocalCi);
        assert!(!ui.has(|e| matches!(e, Event::Info { .. })));

        let ui = RecordingUi::answering(true);
        let result = run_local(&ui, tmp.path(), false).unwrap();
        assert!(result.security.is_none());
        assert!(ui.has(|e| matches!(
            e,
            Event::Info { message } if message == "Static website check passed."
        )));

        let ui = RecordingUi::answering(false);
        run_local(&ui, tmp.path(), true).unwrap();
        assert!(ui.confirmations().is_empty(), "--yes skips the prompt");
    }

    #[test]
    fn npm_init_placeholder_test_script_is_not_run_in_ci() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"test":"echo \"Error: no test specified\" && exit 1"}}"#,
        )
        .unwrap();
        fs::write(tmp.path().join("package-lock.json"), "{}").unwrap();
        let names: Vec<String> = steps(tmp.path(), ProjectKind::Node)
            .unwrap()
            .into_iter()
            .map(|s| s.name.to_owned())
            .collect();
        assert_eq!(names, ["Install dependencies"]);
        fs::write(
            tmp.path().join("package.json"),
            r#"{"scripts":{"test":"node --test"}}"#,
        )
        .unwrap();
        let names: Vec<String> = steps(tmp.path(), ProjectKind::Node)
            .unwrap()
            .into_iter()
            .map(|s| s.name.to_owned())
            .collect();
        assert_eq!(names, ["Install dependencies", "Tests"]);
    }

    #[test]
    fn node_workflows_pin_setup_node_v7_1_0() {
        assert_eq!(SETUP_NODE, "actions/setup-node@v7.1.0");
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("package.json"),
            r#"{"name":"x","scripts":{"test":"node --test"}}"#,
        )
        .unwrap();
        fs::write(tmp.path().join("package-lock.json"), "{}").unwrap();
        let ui = RecordingUi::default();
        let result = init_with(&ui, tmp.path(), false, false, &|a| {
            Ok(if a == SETUP_NODE { SHA_B } else { SHA_A }.to_owned())
        })
        .unwrap();
        let yaml = fs::read_to_string(&result.workflow).unwrap();
        assert!(
            yaml.contains(&format!("actions/setup-node@{SHA_B} # v7.1.0")),
            "{yaml}"
        );
        assert!(!yaml.contains("setup-node@v"));
    }

    #[test]
    fn managed_marker_hash_resync_and_eject() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Cargo.toml"), "[package]\nname='x'\n").unwrap();
        let ui = RecordingUi::default();
        let result = init_with(&ui, tmp.path(), false, false, &|_| Ok(SHA_A.to_owned())).unwrap();
        let yaml = fs::read_to_string(&result.workflow).unwrap();
        assert!(yaml.starts_with("# managed-by: gitpilot\n"));
        let cfg = config::read_pipeline(tmp.path()).unwrap();
        assert!(cfg.managed);
        assert_eq!(cfg.workflow_hash, content_hash(&yaml));
        let report = validate(&ui, tmp.path()).unwrap();
        assert!(report.marker && report.managed && !report.hand_edited);

        // Hand edit keeping the marker -> detected, re-sync restores the generated file.
        fs::write(&result.workflow, format!("{yaml}# my tweak\n")).unwrap();
        let ui = RecordingUi::default();
        let report = validate(&ui, tmp.path()).unwrap();
        assert!(report.hand_edited && report.marker);
        assert!(ui.warnings().iter().any(|w| w.contains("edited by hand")));
        resync(&ui, tmp.path()).unwrap();
        assert_eq!(fs::read_to_string(&result.workflow).unwrap(), yaml);
        assert!(
            !validate(&RecordingUi::default(), tmp.path())
                .unwrap()
                .hand_edited
        );

        // Eject: managed = false, file untouched, pin/resync refuse, no hand-edit flag.
        fs::write(&result.workflow, format!("{yaml}# mine now\n")).unwrap();
        let ejected = eject(tmp.path()).unwrap();
        assert!(!ejected.managed);
        assert!(!config::read_pipeline(tmp.path()).unwrap().managed);
        assert!(
            fs::read_to_string(&result.workflow)
                .unwrap()
                .ends_with("# mine now\n")
        );
        assert!(resync(&ui, tmp.path()).is_err());
        assert!(pin_with(&ui, tmp.path(), &|_| Ok(SHA_A.to_owned())).is_err());
        assert!(
            !validate(&RecordingUi::default(), tmp.path())
                .unwrap()
                .hand_edited
        );
    }

    #[test]
    fn files_without_the_marker_are_never_overwritten() {
        let tmp = rust_project_with_config(false);
        let workflow = workflow_path(tmp.path());
        util::safe_write(&workflow, "name: hand written\n", false).unwrap();
        let ui = RecordingUi::default();
        let err = init_with(&ui, tmp.path(), false, true, &|_| Ok(SHA_A.to_owned())).unwrap_err();
        assert!(err.to_string().contains("not managed by GitPilot"), "{err}");
        assert!(resync(&ui, tmp.path()).is_err());
        assert_eq!(
            fs::read_to_string(&workflow).unwrap(),
            "name: hand written\n"
        );
        // The pre-v0.5 header still counts as GitPilot's own file.
        util::safe_write(
            &workflow,
            "# Generated by GitPilot. Review before committing.\nname: x\n",
            true,
        )
        .unwrap();
        assert!(has_marker(&fs::read_to_string(&workflow).unwrap()));
        resync(&ui, tmp.path()).unwrap();
        assert!(
            fs::read_to_string(&workflow)
                .unwrap()
                .starts_with(MANAGED_MARKER)
        );
    }

    #[test]
    fn parses_gh_run_list_json() {
        let runs = parse_runs(
            r#"[{"databaseId":44254705734,"displayTitle":"v0.2.1 smoke","workflowName":"GitPilot CI/CD","headBranch":"main","event":"push","status":"completed","conclusion":"success","createdAt":"2026-11-18T06:00:00Z","url":"https://github.com/o/r/actions/runs/44254705734"}]"#,
        )
        .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, 44254705734);
        assert_eq!(runs[0].conclusion, "success");
    }
}
