//! `project new --template`: create a ready-to-publish project from a bundled template
//! (no network needed) or from the official Next.js generator.
//!
//! Every new project gets a README, `.gitignore`, `.gitattributes` (eol=lf),
//! `gitpilot.toml` + a generated, SHA-pinned workflow (pins resolved with `gh`; without
//! `gh` the tags stay and a warning is shown), `git init -b main` and a first commit made
//! through the staged-file review + secret gate. Optionally it is published (the existing
//! publish flow: private by default, PUBLIC needs its own confirmation).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::github::{self, PublishResult};
use crate::pipeline::{self, PinStatus};
use crate::project::{self, ProjectKind};
use crate::types::Visibility;
use crate::ui::{ChildCommand, ChildPurpose, StepKind, Ui, UiExt};
use crate::{auth, config, git, process, security, util};

/// Exact create-next-app release used by the `nextjs` template (never `@latest`).
pub const CREATE_NEXT_APP: &str = "create-next-app@16.4.6";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[serde(rename_all = "kebab-case")]
pub enum Template {
    /// Cargo binary with one unit test.
    Rust,
    /// TypeScript library with typecheck/lint/test/build scripts and an npm lockfile.
    NodeTs,
    /// pyproject.toml + src/ package + pytest tests.
    Python,
    /// index.html + styles.css.
    Static,
    /// Small HTTP service with a non-root Dockerfile and HEALTHCHECK.
    Docker,
    /// Next.js app from the official generator (needs Node.js/npm and network).
    Nextjs,
}

impl Template {
    pub const ALL: [Template; 6] = [
        Template::Rust,
        Template::NodeTs,
        Template::Python,
        Template::Static,
        Template::Docker,
        Template::Nextjs,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Template::Rust => "rust",
            Template::NodeTs => "node-ts",
            Template::Python => "python",
            Template::Static => "static",
            Template::Docker => "docker",
            Template::Nextjs => "nextjs",
        }
    }

    pub fn kind(self) -> ProjectKind {
        match self {
            Template::Rust => ProjectKind::Rust,
            Template::NodeTs | Template::Nextjs => ProjectKind::Node,
            Template::Python => ProjectKind::Python,
            Template::Static => ProjectKind::Static,
            Template::Docker => ProjectKind::Docker,
        }
    }
}

impl std::fmt::Display for Template {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// A template card for front ends.
#[derive(Debug, Clone, Serialize)]
pub struct TemplateInfo {
    pub id: Template,
    pub title: &'static str,
    pub description: &'static str,
    pub kind: ProjectKind,
    /// Programs needed to create it (all templates need git).
    pub requires: Vec<&'static str>,
    /// Creation downloads packages (create-next-app).
    pub needs_network: bool,
}

pub fn templates() -> Vec<TemplateInfo> {
    Template::ALL
        .iter()
        .map(|&t| {
            let (title, description) = match t {
                Template::Rust => (
                    "Rust",
                    "Cargo binary with a unit test; fmt, clippy, test and release build in CI.",
                ),
                Template::NodeTs => (
                    "Node.js + TypeScript",
                    "TypeScript library with ESLint, node:test and an npm lockfile.",
                ),
                Template::Python => ("Python", "pyproject.toml, src/ package and pytest tests."),
                Template::Static => ("Static website", "index.html + styles.css, checked in CI."),
                Template::Docker => (
                    "Docker service",
                    "Small HTTP service; non-root Dockerfile with HEALTHCHECK.",
                ),
                Template::Nextjs => (
                    "Next.js",
                    "Official create-next-app (TypeScript, App Router, ESLint, Tailwind).",
                ),
            };
            TemplateInfo {
                id: t,
                title,
                description,
                kind: t.kind(),
                requires: if t == Template::Nextjs {
                    vec!["git", "node", "npm"]
                } else {
                    vec!["git"]
                },
                needs_network: t == Template::Nextjs,
            }
        })
        .collect()
}

// ------------------------------------------------------------------ names

/// Project/repository names for new projects: `util::valid_name`, starting with a letter
/// or digit (never `-`), at most 100 characters (GitHub's limit).
pub fn valid_project_name(name: &str) -> Result<()> {
    util::valid_name(name)?;
    if !name.as_bytes()[0].is_ascii_alphanumeric() || name.len() > 100 {
        bail!("Invalid name '{name}'. Start with a letter or digit; at most 100 characters.");
    }
    if name.to_ascii_lowercase().ends_with(".git") {
        bail!("Invalid name '{name}': must not end with .git");
    }
    Ok(())
}

/// Cargo package name: lowercase, `.` -> `-`, never starting with a digit.
pub fn crate_name(name: &str) -> String {
    let n = name.to_ascii_lowercase().replace('.', "-");
    if n.starts_with(|c: char| c.is_ascii_digit()) {
        format!("app-{n}")
    } else {
        n
    }
}

/// npm package name: lowercase (npm rejects capitals).
pub fn npm_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Python import/distribution name: lowercase, `-`/`.` -> `_`, never starting with a digit.
pub fn py_name(name: &str) -> String {
    let n = name.to_ascii_lowercase().replace(['-', '.'], "_");
    if n.starts_with(|c: char| c.is_ascii_digit()) {
        format!("app_{n}")
    } else {
        n
    }
}

/// Fill placeholders. Line endings are normalized to LF: `include_str!` embeds the
/// template bytes exactly as checked out, and a Windows checkout with
/// `core.autocrlf=true` would otherwise put CRLF into every generated file.
fn render(text: &str, name: &str) -> String {
    text.replace("\r\n", "\n")
        .replace("{{name}}", name)
        .replace("{{crate_name}}", &crate_name(name))
        .replace("{{npm_name}}", &npm_name(name))
        .replace("{{py_name}}", &py_name(name))
}

// ------------------------------------------------------------------ bundled files

struct TemplateFile {
    /// Destination (may contain `{{py_name}}`).
    path: &'static str,
    content: &'static str,
}

macro_rules! file {
    ($path:literal, $source:literal) => {
        TemplateFile {
            path: $path,
            content: include_str!(concat!("../templates/", $source)),
        }
    };
}

fn bundled(template: Template) -> Vec<TemplateFile> {
    match template {
        Template::Rust => vec![
            file!("Cargo.toml", "rust/Cargo.toml.tmpl"),
            file!("Cargo.lock", "rust/Cargo.lock.tmpl"),
            file!("src/main.rs", "rust/src/main.rs.tmpl"),
        ],
        Template::NodeTs => vec![
            file!("package.json", "node-ts/package.json.tmpl"),
            file!("package-lock.json", "node-ts/package-lock.json.tmpl"),
            file!("tsconfig.json", "node-ts/tsconfig.json.tmpl"),
            file!("eslint.config.js", "node-ts/eslint.config.js.tmpl"),
            file!("src/index.ts", "node-ts/src/index.ts.tmpl"),
            file!("src/index.test.ts", "node-ts/src/index.test.ts.tmpl"),
        ],
        Template::Python => vec![
            file!("pyproject.toml", "python/pyproject.toml.tmpl"),
            file!(
                "src/{{py_name}}/__init__.py",
                "python/src/pkg/__init__.py.tmpl"
            ),
            file!(
                "tests/test_greeting.py",
                "python/tests/test_greeting.py.tmpl"
            ),
        ],
        Template::Static => vec![
            file!("index.html", "static/index.html.tmpl"),
            file!("styles.css", "static/styles.css.tmpl"),
        ],
        Template::Docker => vec![
            file!("Dockerfile", "docker/Dockerfile.tmpl"),
            file!("app.py", "docker/app.py.tmpl"),
            file!(".dockerignore", "docker/.dockerignore.tmpl"),
        ],
        Template::Nextjs => vec![],
    }
}

/// Ignore rules per template on top of GitPilot's baseline.
fn extra_ignore(template: Template) -> &'static str {
    match template {
        Template::NodeTs | Template::Nextjs => "*.tsbuildinfo\ncoverage/\n",
        Template::Python | Template::Docker => "*.egg-info/\n.pytest_cache/\n*.pyc\n",
        Template::Rust | Template::Static => "",
    }
}

pub const GITATTRIBUTES: &str =
    "* text=auto eol=lf\n*.bat text eol=crlf\n*.cmd text eol=crlf\n*.ps1 text eol=crlf\n";

fn readme(template: Template, name: &str) -> String {
    let (run, test) = match template {
        Template::Rust => (
            "cargo run",
            "cargo fmt --all -- --check\ncargo clippy --all-targets -- -D warnings\ncargo test --locked",
        ),
        Template::NodeTs => (
            "npm ci\nnpm run build",
            "npm run typecheck\nnpm run lint\nnpm test",
        ),
        Template::Python => (
            "python -m venv .venv\n# Windows: .venv\\Scripts\\activate   Linux/macOS: source .venv/bin/activate\npip install -e \".[test]\"",
            "pytest -q",
        ),
        Template::Static => (
            "# open index.html in a browser",
            "# CI checks that index.html exists",
        ),
        Template::Docker => (
            "docker build -t {{npm_name}} .\ndocker run --rm -p 127.0.0.1:8000:8000 {{npm_name}}\n# http://127.0.0.1:8000/health",
            "docker build -t {{npm_name}} .",
        ),
        Template::Nextjs => ("npm ci\nnpm run dev", "npm run lint\nnpm run build"),
    };
    render(
        &format!(
            "# {{{{name}}}}\n\nCreated with GitPilot from the `{template}` template.\n\n## Run\n\n```\n{run}\n```\n\n## Check (what CI runs)\n\n```\n{test}\n```\n\nCI/CD: `.github/workflows/gitpilot.yml` is generated from `gitpilot.toml` (`gitpilot pipeline validate`, `gitpilot pipeline pin`).\nSecurity: `gitpilot scan` runs secret, SAST, dependency and IaC scanners locally.\n"
        ),
        name,
    )
}

// ------------------------------------------------------------------ create

/// What to create.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewProjectRequest {
    pub name: String,
    pub template: Template,
    pub visibility: Visibility,
    /// Create the GitHub repository and push right away (existing publish flow).
    pub publish: bool,
    /// Skip the publish confirmation (never the PUBLIC one).
    pub yes: bool,
    /// After publishing, create `develop` (CI on it, UAT deploys from it) and protect
    /// the default branch where the plan allows it.
    #[serde(default)]
    pub develop: bool,
}

/// Result of `project new --template`.
#[derive(Debug, Clone, Serialize)]
pub struct NewProjectResult {
    pub name: String,
    pub path: PathBuf,
    pub template: Template,
    pub kind: ProjectKind,
    pub visibility: Visibility,
    /// Files of the first commit.
    pub files: Vec<String>,
    /// First commit (short SHA).
    pub commit: String,
    pub workflow: PathBuf,
    pub pins: Vec<PinStatus>,
    pub warnings: Vec<String>,
    pub published: Option<PublishResult>,
    /// `develop` set up (see [`NewProjectRequest::develop`]).
    pub develop: Option<crate::branches::DevelopSetup>,
}

/// Create in the configured workspace (`<root>/Private|Public/<name>`).
pub fn create(ui: &dyn Ui, request: &NewProjectRequest) -> Result<NewProjectResult> {
    let root = project::initialize_workspace()?;
    let parent = root.join(match request.visibility {
        Visibility::Private => "Private",
        Visibility::Public => "Public",
    });
    create_in(ui, request, &parent, &pipeline::gh_resolve)
}

fn npx() -> String {
    pipeline::local_program("npx")
}

/// [`create`] into an explicit parent folder with an injectable action-pin resolver.
pub fn create_in(
    ui: &dyn Ui,
    request: &NewProjectRequest,
    parent: &Path,
    resolve: pipeline::Resolver,
) -> Result<NewProjectResult> {
    let name = request.name.trim();
    valid_project_name(name)?;
    process::ensure_installed("git")?;
    if request.template == Template::Nextjs {
        for program in ["node", "npm"] {
            process::ensure_installed(&pipeline::local_program(program)).with_context(|| {
                "The nextjs template runs create-next-app: install Node.js 20.9+ (includes npm), or pick the node-ts template."
            })?;
        }
    }
    fs::create_dir_all(parent).with_context(|| format!("Cannot create {}", parent.display()))?;
    let parent = util::project_path(Some(parent.to_path_buf()))?;
    let folder = parent.join(name);
    if folder.exists() {
        bail!(
            "{} already exists. GitPilot never overwrites an existing folder; choose another name.",
            folder.display()
        );
    }
    if request.publish {
        // Fail before creating anything when publishing cannot work.
        let account = auth::require()?;
        let repo = format!("{account}/{name}");
        if process::succeeded("gh", &["repo", "view", &repo, "--json", "name"], None)? {
            bail!("GitHub repository {repo} already exists. Choose another name.");
        }
        auth::ensure_scope(auth::WORKFLOW_SCOPE)?;
    }

    let built = build(ui, request.template, name, &parent, &folder, resolve);
    let (files, init) = match built {
        Ok(ok) => ok,
        Err(error) => {
            // Only this run created the folder (checked above), so it is ours to remove.
            if folder.exists() && fs::remove_dir_all(&folder).is_err() {
                ui.warn(format!(
                    "Could not remove the partly created folder {}; delete it before retrying.",
                    folder.display()
                ));
            }
            return Err(error);
        }
    };
    let commit = process::capture("git", &["rev-parse", "--short", "HEAD"], Some(&folder))?;
    let published = if request.publish {
        Some(
            github::publish(
                ui,
                &folder,
                Some(name),
                Some(request.visibility),
                request.yes,
            )
            .with_context(|| {
                format!(
                    "Project created at {} (committed {commit}), but publishing failed. Publish it later from GitPilot",
                    folder.display()
                )
            })?,
        )
    } else {
        None
    };
    let develop = if request.develop {
        Some(
            crate::branches::setup_develop(ui, &folder).with_context(|| {
                format!(
                    "Project created at {}, but setting up develop failed",
                    folder.display()
                )
            })?,
        )
    } else {
        None
    };
    Ok(NewProjectResult {
        name: name.to_owned(),
        path: folder,
        template: request.template,
        kind: request.template.kind(),
        visibility: request.visibility,
        files,
        commit,
        workflow: init.workflow,
        pins: init.pins,
        warnings: init.warnings,
        published,
        develop,
    })
}

fn build(
    ui: &dyn Ui,
    template: Template,
    name: &str,
    parent: &Path,
    folder: &Path,
    resolve: pipeline::Resolver,
) -> Result<(Vec<String>, pipeline::PipelineInitResult)> {
    if template == Template::Nextjs {
        run_create_next_app(ui, name, parent, folder)?;
    }
    let label = format!("Write {template} template files");
    ui.step_started(StepKind::Scaffold, &label);
    let written = write_files(template, name, folder);
    ui.step_finished(StepKind::Scaffold, &label, written.is_ok());
    written?;

    let init = pipeline::init_with(ui, folder, false, false, resolve)?;
    if project::detect(folder)? != template.kind() {
        bail!(
            "Internal error: generated project is not detected as {}",
            template.kind()
        );
    }
    git::ensure_local_repository(ui, folder)?;
    git::initial_commit(ui, folder, "Initial commit with GitPilot")?;
    let files = git::tracked_files(folder)?;
    Ok((files, init))
}

fn write_files(template: Template, name: &str, folder: &Path) -> Result<()> {
    if template != Template::Nextjs {
        fs::create_dir(folder).with_context(|| format!("Cannot create {}", folder.display()))?;
    }
    for file in bundled(template) {
        let rel = render(file.path, name);
        util::safe_write(&folder.join(&rel), &render(file.content, name), false)?;
    }
    // README, ignore rules, line endings: kept if the generator wrote its own.
    let readme_path = folder.join("README.md");
    if !readme_path.exists() {
        fs::write(&readme_path, readme(template, name))?;
    }
    let ignore = folder.join(".gitignore");
    let wanted = format!("{}{}", security::DEFAULT_IGNORE, extra_ignore(template));
    if ignore.exists() {
        // Generator's own rules stay; append GitPilot's baseline lines it lacks.
        let existing = fs::read_to_string(&ignore)?;
        let have: Vec<&str> = existing.lines().map(str::trim).collect();
        let missing: Vec<&str> = wanted
            .lines()
            .filter(|l| !l.starts_with('#') && !l.trim().is_empty() && !have.contains(&l.trim()))
            .collect();
        if !missing.is_empty() {
            let mut text = existing.trim_end().to_owned();
            text.push_str("\n\n# GitPilot baseline\n");
            text.push_str(&missing.join("\n"));
            text.push('\n');
            fs::write(&ignore, text)?;
        }
    } else {
        fs::write(&ignore, wanted)?;
    }
    let attributes = folder.join(".gitattributes");
    if !attributes.exists() {
        fs::write(&attributes, GITATTRIBUTES)?;
    }
    Ok(())
}

/// Arguments for the pinned create-next-app (every option explicit, so saved local
/// preferences cannot change the result; no git init, npm, no telemetry prompt).
pub fn create_next_app_args(name: &str) -> Vec<String> {
    [
        "--yes",
        CREATE_NEXT_APP,
        name,
        "--ts",
        "--app",
        "--src-dir",
        "--eslint",
        "--tailwind",
        "--import-alias",
        "@/*",
        "--use-npm",
        "--disable-git",
        "--no-react-compiler",
        "--no-agents-md",
        "--no-agent-feedback",
        "--yes",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect()
}

fn run_create_next_app(ui: &dyn Ui, name: &str, parent: &Path, folder: &Path) -> Result<()> {
    let label = format!("npx {CREATE_NEXT_APP} {name}");
    ui.step_started(StepKind::Generator, &label);
    let args = create_next_app_args(name);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let command = ChildCommand::new(ChildPurpose::Generator, &npx(), &args)
        .cwd(Some(parent))
        .env("NEXT_TELEMETRY_DISABLED", "1")
        .env("npm_config_fund", "false")
        .env("npm_config_audit", "false");
    let result = process::run(ui, &command);
    let ok = result.is_ok() && folder.join("package.json").is_file();
    ui.step_finished(StepKind::Generator, &label, ok);
    result.context("create-next-app failed (it needs Node.js 20.9+, npm and network access)")?;
    if !ok {
        bail!(
            "create-next-app finished but {} has no package.json",
            folder.display()
        );
    }
    Ok(())
}

/// The default workspace folder a new project would be created in (for previews).
pub fn destination(name: &str, visibility: Visibility) -> Result<PathBuf> {
    let app = config::load()?;
    Ok(app
        .project_root
        .join(match visibility {
            Visibility::Private => "Private",
            Visibility::Public => "Public",
        })
        .join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_validated_and_mapped_per_ecosystem() {
        assert!(valid_project_name("gitpilot-new-demo").is_ok());
        assert!(valid_project_name("-rf").is_err());
        assert!(valid_project_name("a b").is_err());
        assert!(valid_project_name("x.git").is_err());
        assert!(valid_project_name(&"a".repeat(101)).is_err());
        assert_eq!(crate_name("My.App"), "my-app");
        assert_eq!(crate_name("1st"), "app-1st");
        assert_eq!(npm_name("My-App"), "my-app");
        assert_eq!(py_name("my-app.v2"), "my_app_v2");
        assert_eq!(py_name("9lives"), "app_9lives");
    }

    #[test]
    fn templates_render_placeholders_everywhere() {
        for t in Template::ALL {
            for f in bundled(t) {
                let text = render(f.content, "Demo-App");
                assert!(
                    !text.contains("{{"),
                    "{t} {} has an unrendered placeholder",
                    f.path
                );
                assert!(!render(f.path, "Demo-App").contains("{{"));
            }
            assert!(!readme(t, "Demo-App").contains("{{"));
        }
        let lock = render(bundled(Template::NodeTs)[1].content, "Demo-App");
        assert!(lock.contains("\"name\": \"demo-app\""));
    }

    #[test]
    fn template_cards_and_ids() {
        let cards = templates();
        assert_eq!(cards.len(), 6);
        let ids: Vec<&str> = cards.iter().map(|c| c.id.id()).collect();
        assert_eq!(
            ids,
            ["rust", "node-ts", "python", "static", "docker", "nextjs"]
        );
        assert_eq!(
            serde_json::to_value(Template::NodeTs).unwrap(),
            serde_json::json!("node-ts")
        );
        assert!(cards[5].needs_network && cards[5].requires.contains(&"npm"));
    }

    #[test]
    fn rendered_templates_use_lf_even_from_a_crlf_checkout() {
        assert_eq!(render("a\r\nb {{name}}\r\n", "x"), "a\nb x\n");
        for t in Template::ALL {
            for f in bundled(t) {
                assert!(!render(f.content, "x").contains('\r'), "{t} {}", f.path);
            }
            assert!(!readme(t, "x").contains('\r'));
        }
    }

    #[test]
    fn create_next_app_is_pinned_and_non_interactive() {
        let args = create_next_app_args("site");
        assert_eq!(args[1], "create-next-app@16.4.6");
        assert!(!args.iter().any(|a| a.contains("latest")));
        for flag in ["--disable-git", "--use-npm", "--ts", "--yes"] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
    }

    #[test]
    fn docker_template_runs_as_non_root_with_healthcheck() {
        let dockerfile = &render(bundled(Template::Docker)[0].content, "svc");
        assert!(dockerfile.contains("\nUSER app\n"));
        assert!(dockerfile.contains("HEALTHCHECK"));
        assert!(!dockerfile.contains(":latest"));
    }
}
