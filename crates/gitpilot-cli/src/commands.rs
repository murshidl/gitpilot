//! Thin command handlers: call the engine with `TerminalUi`, print typed results the way
//! v0.2.1 did.

use std::path::{Path, PathBuf};

use anyhow::Result;
use gitpilot_core::error::{self, SecurityGateFailed};
use gitpilot_core::github::LinkOutcome;
use gitpilot_core::import::{self, CiMode, ImportOutcome, ImportRequest, PrInfo};
use gitpilot_core::scaffold::{self, NewProjectRequest, Template};
use gitpilot_core::scan::ScanRequest;
use gitpilot_core::types::{Target, Visibility};
use gitpilot_core::{auth, config, editor, git, github, pipeline, project, scan, util};

use crate::terminal::{self, TerminalUi};

pub const UI: &TerminalUi = &TerminalUi;

pub fn login() -> Result<()> {
    let account = auth::login(UI)?;
    println!("\nConnected as @{account}");
    Ok(())
}

pub fn refresh() -> Result<()> {
    let account = auth::refresh(UI)?;
    println!("\n@{account}: token now includes the workflow scope.");
    Ok(())
}

pub fn switch(user: Option<&str>) -> Result<()> {
    let account = auth::switch(UI, user)?;
    println!("Active GitHub account: @{account}");
    Ok(())
}

pub fn config_show() -> Result<()> {
    let info = config::info()?;
    println!(
        "GitPilot machine configuration: {}",
        info.config_file.display()
    );
    println!("Account (GitHub): managed separately by gh auth");
    println!("Project root: {}", info.project_root.display());
    println!("Default visibility: {}", info.default_visibility);
    println!("Registered external projects: {}", info.registered_projects);
    Ok(())
}

pub fn set_root(path: &Path) -> Result<()> {
    let root = config::set_root(path)?;
    println!("Project root saved: {}", root.display());
    Ok(())
}

pub fn workspace_init() -> Result<()> {
    let root = project::initialize_workspace()?;
    println!("Workspace ready: {}", root.display());
    println!("  Private/  -> suggested private GitHub repositories");
    println!("  Public/   -> suggested public GitHub repositories");
    println!("Projects are not uploaded automatically.");
    Ok(())
}

pub fn project_list() -> Result<()> {
    let projects = project::list()?;
    if projects.is_empty() {
        println!("No projects found. Start with: gitpilot workspace init");
        return Ok(());
    }
    for entry in projects {
        let kind = entry
            .kind
            .map(|k| k.to_string())
            .unwrap_or_else(|| "Unknown / documents".to_owned());
        println!("{}  [{kind}]\n  {}", entry.label, entry.path.display());
    }
    Ok(())
}

pub fn project_new(name: &str, visibility: Visibility) -> Result<()> {
    let folder = project::new_local(name, visibility)?;
    println!("Created {visibility} project: {}", folder.display());
    Ok(())
}

pub fn project_create(
    name: &str,
    template: Template,
    visibility: Visibility,
    publish: bool,
    open: bool,
) -> Result<()> {
    let result = scaffold::create(
        UI,
        &NewProjectRequest {
            name: name.to_owned(),
            template,
            visibility,
            publish,
            yes: false,
        },
    )?;
    println!(
        "\nCreated {} project from the {} template: {}",
        result.visibility,
        result.template,
        result.path.display()
    );
    println!(
        "First commit {} ({} files)",
        result.commit,
        result.files.len()
    );
    println!("Workflow: {}", result.workflow.display());
    if let Some(published) = &result.published {
        println!("Published: {} [{}]", published.url, published.visibility);
        println!("Actions: {}/actions", published.url);
    } else {
        println!(
            "Publish later: gitpilot publish --path \"{}\"",
            result.path.display()
        );
    }
    if open {
        let chosen = editor::find(None)?;
        editor::open(&chosen, &result.path, None, None)?;
        println!("Opened in {}", chosen.name);
    }
    Ok(())
}

pub fn project_import(
    path: &Path,
    mode: CiMode,
    yes: bool,
    dry_run: bool,
    public: bool,
) -> Result<()> {
    let report = import::analyze(path)?;
    terminal::print_health(&report);
    if report.blocking {
        anyhow::bail!(
            "Import blocked: fix the FAIL items above, then run gitpilot project import again."
        );
    }
    let proposal = import::propose(UI, path, mode)?;
    terminal::print_proposal(&proposal);
    if dry_run {
        return Ok(());
    }
    let outcome = import::apply(
        UI,
        &ImportRequest {
            path: path.to_path_buf(),
            mode,
            visibility: Some(if public {
                Visibility::Public
            } else {
                Visibility::Private
            }),
            yes,
        },
    )?;
    match outcome {
        ImportOutcome::PullRequest { pr, .. } => {
            terminal::print_pr(&pr);
            println!(
                "Next: gitpilot project pr --path \"{}\" --number {} [--merge]",
                path.display(),
                pr.number
            );
        }
        ImportOutcome::Publish { result, .. } => {
            println!("\nPublished: {} [{}]", result.url, result.visibility);
        }
    }
    Ok(())
}

pub fn project_pr(path: &Path, number: Option<u64>, merge: bool) -> Result<()> {
    let pr: PrInfo = match number {
        Some(n) => import::pr_status(path, n)?,
        None => import::find_setup_pr(path)?
            .ok_or_else(|| anyhow::anyhow!("No gitpilot/setup pull request found"))?,
    };
    terminal::print_pr(&pr);
    if merge {
        let merged = import::merge(UI, path, pr.number)?;
        println!(
            "PR #{} is {}",
            merged.number,
            merged.state.to_ascii_lowercase()
        );
    }
    Ok(())
}

pub fn pipeline_resync(path: &Path) -> Result<()> {
    let result = pipeline::resync(UI, path)?;
    println!("Workflow re-synced: {}", result.workflow.display());
    println!("Review `git diff`, then commit and push.");
    Ok(())
}

pub fn pipeline_eject(path: &Path) -> Result<()> {
    let result = pipeline::eject(path)?;
    println!(
        "GitPilot no longer manages {} (managed = false in gitpilot.toml).",
        result.workflow.display()
    );
    Ok(())
}

pub fn project_add(path: &Path) -> Result<()> {
    let (name, path) = project::register(path)?;
    println!("Registered {name}: {}", path.display());
    Ok(())
}

pub fn project_detect(path: &Path) -> Result<()> {
    let info = project::describe(path)?;
    println!("Path: {}", info.path.display());
    println!("Detected technology: {}", info.kind);
    println!("Suggested visibility: {}", info.suggested_visibility);
    if info.has_pipeline_config {
        println!("Pipeline config: gitpilot.toml found");
    } else {
        println!("Pipeline config: not configured");
    }
    Ok(())
}

pub fn project_clone(repo: &str) -> Result<()> {
    let destination = project::clone_remote(UI, repo)?;
    println!("Cloned into {}", destination.display());
    Ok(())
}

pub fn publish(
    path: &Path,
    name: Option<&str>,
    visibility: Option<Visibility>,
    yes: bool,
) -> Result<()> {
    let result = github::publish(UI, path, name, visibility, yes)?;
    println!("\nPublished: {} [{}]", result.url, result.visibility);
    println!("If publishing CI workflows, GitHub Actions will run after push.");
    Ok(())
}

pub fn push(path: &Path, message: &str, yes: bool) -> Result<()> {
    git::push_changes(UI, path, message, yes)?;
    Ok(())
}

pub fn sync(path: &Path) -> Result<()> {
    let outcome = git::sync(UI, path)?;
    println!("Sync complete: {}", outcome.branch);
    Ok(())
}

pub fn repo_link(repo: &str, path: &Path) -> Result<()> {
    match github::link(UI, repo, path)? {
        LinkOutcome::AlreadyLinked { origin } => println!("Already linked: {origin}"),
        LinkOutcome::Added { .. } => {
            println!("Origin added. Run gitpilot sync only if histories can fast-forward.")
        }
    }
    Ok(())
}

pub fn pipeline_init(path: &Path, with_deploy: bool, force: bool) -> Result<()> {
    let result = pipeline::init(UI, path, with_deploy, force)?;
    println!("Generated: {}", result.workflow.display());
    println!("Config: {}", result.config.display());
    println!("Review the generated workflow, then commit and push it.");
    Ok(())
}

pub fn pipeline_pin(path: &Path) -> Result<()> {
    pipeline::pin(UI, path)?;
    println!("Workflow regenerated. Review `git diff`, then commit and push.");
    Ok(())
}

pub fn pipeline_validate(path: &Path) -> Result<()> {
    let report = pipeline::validate(UI, path)?;
    println!(
        "Pipeline configuration valid for {} ({})",
        report.name, report.kind
    );
    println!("Workflow: {}", report.workflow.display());
    println!(
        "Deployment: {}",
        if report.deploy_enabled {
            "ENABLED (requires runner/server setup)"
        } else {
            "CI only"
        }
    );
    Ok(())
}

pub fn pipeline_run(path: &Path, yes: bool) -> Result<()> {
    match pipeline::run_local(UI, path, yes) {
        Ok(result) => {
            if let Some(report) = &result.security {
                terminal::print_report(report);
            }
            Ok(())
        }
        Err(error) => {
            if let Some(failed) = error::find::<SecurityGateFailed>(&error) {
                terminal::print_report(&failed.report);
            }
            Err(error)
        }
    }
}

pub fn deploy(path: &Path, target: Target) -> Result<()> {
    pipeline::deploy(UI, path, target)?;
    println!("Workflow dispatched. Run: gitpilot pipeline status --path <project>");
    Ok(())
}

/// `gitpilot scan`: print the report, optionally write JSON, then apply the gate.
pub fn scan(request: ScanRequest, json: Option<PathBuf>) -> Result<()> {
    let report = scan::run(UI, request)?;
    terminal::print_report(&report);
    if let Some(path) = json {
        scan::write_json(&report, &path)?;
        println!("JSON report: {}", path.display());
    }
    scan::enforce_gate(&report)
}

pub fn scan_tools(path: Option<PathBuf>) -> Result<()> {
    terminal::print_tools(&scan::tools(path)?);
    Ok(())
}

pub fn status(path: Option<PathBuf>) -> Result<()> {
    if let Ok(name) = auth::whoami() {
        println!("GitHub: connected as @{name}");
    } else {
        println!("GitHub: not authenticated (gitpilot auth login)");
    }
    let state = git::status(&util::project_path(path)?)?;
    println!("Directory: {}", state.directory.display());
    println!("Branch: {}", state.branch);
    println!("Origin: {}", state.origin);
    if state.changes.is_empty() {
        println!("Working tree: clean");
    } else {
        println!("Working tree:\n{}", state.changes);
    }
    Ok(())
}
