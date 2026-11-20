//! Thin command handlers: call the engine with `TerminalUi`, print typed results the way
//! v0.2.1 did.

use std::path::{Path, PathBuf};

use anyhow::Result;
use gitpilot_core::branches;
use gitpilot_core::error::{self, SecurityGateFailed};
use gitpilot_core::github::LinkOutcome;
use gitpilot_core::import::{self, CiMode, ImportOutcome, ImportRequest, PrInfo};
use gitpilot_core::scaffold::{self, NewProjectRequest, Template};
use gitpilot_core::scan::ScanRequest;
use gitpilot_core::servers::{self, ConnectMethod, Server};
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
    develop: bool,
) -> Result<()> {
    let result = scaffold::create(
        UI,
        &NewProjectRequest {
            name: name.to_owned(),
            template,
            visibility,
            publish,
            yes: false,
            develop,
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
    if let Some(d) = &result.develop {
        for note in &d.notes {
            println!("{note}");
        }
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
    fix_gitignore: bool,
) -> Result<()> {
    if fix_gitignore {
        let added = import::add_gitignore_rules(path)?;
        if added.is_empty() {
            println!(".gitignore already has GitPilot's baseline rules.");
        } else {
            println!("Added to .gitignore: {}", added.join(" "));
        }
    }
    let report = import::analyze(path)?;
    terminal::print_health(&report);
    if report.blocking {
        anyhow::bail!(
            "Import blocked: fix the FAIL items above (.env files not ignored: add --fix-gitignore), then run gitpilot project import again."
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
        ImportOutcome::PublishInto {
            repository, branch, ..
        } => {
            println!("\nPushed {branch} into the empty repository {repository}");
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

pub fn project_remove(project: &str) -> Result<()> {
    let name = project::unregister(project)?;
    println!("{name} removed from GitPilot (the folder is unchanged).");
    Ok(())
}

pub fn branch_list(path: &Path) -> Result<()> {
    branches::fetch(UI, path)?;
    let list = branches::list(path)?;
    for b in &list.branches {
        let place = match (b.local, b.remote) {
            (true, true) => "here + GitHub",
            (true, false) => "here only",
            (false, true) => "GitHub only",
            (false, false) => "",
        };
        println!(
            "{} {:<24} {:<13} {}{}  {}",
            if b.current { "*" } else { " " },
            b.name,
            place,
            if b.ahead > 0 && b.remote {
                format!("↑{} ", b.ahead)
            } else {
                String::new()
            },
            if b.behind > 0 {
                format!("↓{} ", b.behind)
            } else {
                String::new()
            },
            b.last_commit
        );
    }
    if !list.has_develop {
        println!("\nNo develop branch yet: gitpilot branch setup-develop");
    }
    Ok(())
}

pub fn branch_new(path: &Path, name: &str, from: Option<&str>, push: bool) -> Result<()> {
    let b = branches::create(UI, path, name, from, push)?;
    println!(
        "On new branch {}{}",
        b.name,
        if b.remote {
            " (pushed to origin)"
        } else {
            " (local only)"
        }
    );
    Ok(())
}

pub fn branch_switch(path: &Path, name: &str) -> Result<()> {
    branches::switch(UI, path, name)?;
    println!("Switched to {name}");
    Ok(())
}

pub fn branch_push(path: &Path) -> Result<()> {
    let pushed = branches::push_branch(UI, path)?;
    println!("Pushed {} to origin", pushed.branch);
    Ok(())
}

pub fn setup_develop(path: &Path) -> Result<()> {
    let d = branches::setup_develop(UI, path)?;
    for note in &d.notes {
        println!("{note}");
    }
    Ok(())
}

pub fn pr_list(path: &Path) -> Result<()> {
    let prs = branches::list_prs(path)?;
    if prs.is_empty() {
        println!("No open pull requests.");
    }
    for pr in &prs {
        terminal::print_pr(pr);
    }
    Ok(())
}

pub fn pr_open(path: &Path, base: &str, title: Option<&str>, from: Option<&str>) -> Result<()> {
    let pr = branches::open_pr(UI, path, base, title, from)?;
    terminal::print_pr(&pr);
    println!("Merge when green: gitpilot pr merge {}", pr.number);
    Ok(())
}

pub fn pr_merge(path: &Path, number: u64) -> Result<()> {
    let out = branches::merge_pr(UI, path, number)?;
    println!(
        "PR #{} merged ({}){}{}",
        out.pr.number,
        out.method,
        if out.branch_deleted {
            ", branch deleted"
        } else {
            ""
        },
        if out.local_updated {
            ", local branch updated"
        } else {
            ""
        }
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

pub fn deploy(path: &Path, target: &str) -> Result<()> {
    let has_env = gitpilot_core::deploy::list_environments(path)
        .map(|envs| envs.iter().any(|e| e.name == target))
        .unwrap_or(false);
    if has_env {
        let out = gitpilot_core::deploy::deploy(UI, path, target)?;
        println!(
            "Deploy to {} dispatched ({}).",
            out.environment, out.repository
        );
        println!("Follow it: gitpilot pipeline status --path <project>");
        return Ok(());
    }
    let legacy = match target {
        "staging" => Target::Staging,
        "production" => Target::Production,
        other => anyhow::bail!(
            "No environment '{other}' in gitpilot.toml (gitpilot env list), and it is not staging/production."
        ),
    };
    pipeline::deploy(UI, path, legacy)?;
    println!("Workflow dispatched. Run: gitpilot pipeline status --path <project>");
    Ok(())
}

fn store() -> Result<servers::Store> {
    servers::Store::default_location()
}

pub fn server_add(
    name: &str,
    host: String,
    user: String,
    port: u16,
    method: ConnectMethod,
    dir: String,
    replace: bool,
) -> Result<()> {
    let entry = store()?.add(
        name,
        Server {
            host,
            user,
            port,
            method,
            deploy_dir: dir,
        },
        replace,
    )?;
    println!(
        "Server {} saved: {} port {} ({}), deploys under {}",
        entry.name,
        entry.server.destination(),
        entry.server.port,
        entry.server.method,
        entry.server.deploy_dir
    );
    println!("Next: gitpilot server test {}", entry.name);
    Ok(())
}

pub fn server_list() -> Result<()> {
    let list = store()?.list()?;
    if list.is_empty() {
        println!("No servers. Add one: gitpilot server add NAME --host HOST --user USER");
    }
    for e in list {
        println!(
            "{:<12} {:<6} {}:{}  {}",
            e.name,
            e.server.method,
            e.server.destination(),
            e.server.port,
            e.server.deploy_dir
        );
    }
    Ok(())
}

pub fn server_test(name: &str) -> Result<()> {
    let server = store()?.get(name)?;
    let check = servers::check(UI, name, &server)?;
    println!("\nServer {name}: {}", server.destination());
    println!("  OS        {} {} {}", check.os, check.arch, check.distro);
    println!("  Docker    {}", check.docker);
    println!("  Compose   {}", check.compose);
    println!("  curl      {}", if check.curl { "yes" } else { "missing" });
    println!(
        "  sudo      {}",
        if check.sudo_passwordless {
            "passwordless"
        } else {
            "asks for a password (runner service needs one manual sudo step)"
        }
    );
    println!("  Deploy dir {} ({})", server.deploy_dir, check.deploy_dir);
    if !check.runners.is_empty() {
        println!("  Runners   {}", check.runners.join(", "));
    }
    if check.ready() {
        println!("Ready for deployments.");
    } else {
        anyhow::bail!("Server {name} is not ready: {}", check.problems.join(" "));
    }
    Ok(())
}

pub fn server_remove(name: &str) -> Result<()> {
    store()?.remove(name)?;
    println!("Server {name} removed from this PC (nothing changed on the server or GitHub).");
    Ok(())
}

pub fn env_add(
    path: &Path,
    name: &str,
    server_name: &str,
    auto: bool,
    approval: bool,
    health_url: Option<String>,
    branch: Option<String>,
) -> Result<()> {
    let server = store()?.get(server_name)?;
    let result = gitpilot_core::deploy::add_environment(
        UI,
        path,
        &gitpilot_core::deploy::AddEnvironment {
            name: name.to_owned(),
            server_name: server_name.to_owned(),
            server,
            auto_deploy: auto,
            approval,
            health_url,
            branch,
        },
    )?;
    let e = &result.environment;
    println!(
        "\nEnvironment {} -> server {} ({}){}{}",
        e.name,
        e.server,
        e.method,
        if e.auto_deploy {
            ", deploys on every push"
        } else {
            ", deploys on demand"
        },
        if e.approval && e.github_environment {
            ", approval required"
        } else {
            ""
        }
    );
    if let Some(r) = &result.runner {
        println!(
            "Runner {} {} registered for {}",
            r.label, r.version, r.repository
        );
    }
    for v in &result.github_values {
        println!("GitHub {v} set");
    }
    println!("Workflow regenerated: {}", result.workflow.display());
    println!(
        "Next: review deploy/compose.yml, then gitpilot push -m \"Add {} deploy\"",
        e.name
    );
    Ok(())
}

pub fn env_list(path: &Path) -> Result<()> {
    let envs = gitpilot_core::deploy::list_environments(path)?;
    if envs.is_empty() {
        println!("No environments. Add one: gitpilot env add uat --server <server> --auto");
    }
    for e in envs {
        println!(
            "{:<10} server {:<10} {:<6} {}{}  health {}",
            e.name,
            e.server,
            e.method,
            if e.auto_deploy { "auto" } else { "manual" },
            if e.approval { " +approval" } else { "" },
            e.health_url
        );
    }
    Ok(())
}

pub fn env_remove(path: &Path, name: &str) -> Result<()> {
    let workflow = gitpilot_core::deploy::remove_environment(UI, path, name)?;
    println!(
        "Environment {name} removed; workflow regenerated: {}",
        workflow.display()
    );
    println!(
        "The GitHub environment, its secrets and the server are unchanged (delete them on GitHub if no longer needed)."
    );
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

// ------------------------------------------------------------------ v0.5.1

pub fn pipeline_failures(path: &Path, run: Option<u64>, open: bool) -> Result<()> {
    let f = gitpilot_core::ci_failures::failure_details(path, run)?;
    println!(
        "Run {} ({}) on {}: {}",
        f.run_id, f.workflow, f.branch, f.conclusion
    );
    println!("{}", f.url);
    for job in &f.jobs {
        println!("\nFailed job: {}", job.name);
        for step in &job.steps {
            println!(
                "  step {}: {} ({})",
                step.number, step.name, step.conclusion
            );
        }
    }
    if !f.lines.is_empty() {
        println!("\nLast log lines ({} of {}):", f.lines.len(), f.total_lines);
        for l in &f.lines {
            println!("  {}", l.text);
        }
    }
    if !f.locations.is_empty() {
        println!("\nReferenced files:");
        for r in &f.locations {
            println!(
                "  {}:{}{}",
                r.file,
                r.line,
                if r.exists {
                    ""
                } else {
                    "  (not in this checkout)"
                }
            );
        }
    }
    for h in &f.hints {
        println!("\nHint: {}\n  {}", h.title, h.detail);
        if let Some(url) = &h.url {
            println!("  {url}");
        }
    }
    if open && let Some(r) = f.locations.iter().find(|r| r.exists) {
        let chosen = editor::find(None)?;
        editor::open(&chosen, path, Some(Path::new(&r.file)), Some(r.line))?;
    }
    Ok(())
}

pub fn untrack(
    path: &Path,
    items: &[String],
    message: &str,
    dry_run: bool,
    yes: bool,
) -> Result<()> {
    use gitpilot_core::untrack;
    if items.is_empty() {
        let s = untrack::suggestions(path)?;
        if s.is_empty() {
            println!("Nothing suspicious is tracked (build output, .env, keys).");
        }
        for x in s {
            println!("  {:<40} {} ({} file(s))", x.path, x.kind, x.files);
        }
        println!("Stop tracking: gitpilot untrack <path>...");
        return Ok(());
    }
    let plan = untrack::plan(path, items)?;
    println!(
        "{} tracked file(s) leave Git (they stay on disk).",
        plan.file_count
    );
    if !plan.gitignore_diff.is_empty() {
        println!("{}", plan.gitignore_diff);
    }
    if plan.on_github {
        println!(
            "WARNING: already in GitHub's history; rotate secrets. History is never rewritten automatically: {}",
            untrack::HISTORY_GUIDE
        );
    }
    if dry_run {
        return Ok(());
    }
    let out = untrack::stop_tracking(UI, path, items, message, yes)?;
    println!(
        "Committed {}: {} file(s) no longer tracked. Push with: gitpilot sync",
        out.commit, out.file_count
    );
    Ok(())
}

fn print_update(out: &branches::UpdateOutcome) {
    match out.state {
        branches::UpdateState::UpToDate => {
            println!("{} is up to date with {}.", out.branch, out.base)
        }
        branches::UpdateState::Updated => {
            println!("Updated {}.", out.branch);
            if out.needs_force_push {
                println!("Rebased a branch that is on GitHub: gitpilot branch force-push");
            } else {
                println!("Push it: gitpilot branch push");
            }
        }
        branches::UpdateState::Conflicts => {
            println!("Conflicts in:");
            for f in &out.conflicted {
                println!("  {f}");
            }
            println!(
                "Resolve them (remove the <<<<<<< ======= >>>>>>> markers), then: gitpilot branch continue   (or: gitpilot branch abort)"
            );
        }
    }
}

pub fn branch_update(path: &Path, from: &str, rebase: bool) -> Result<()> {
    let mode = if rebase {
        branches::UpdateMode::Rebase
    } else {
        branches::UpdateMode::Merge
    };
    print_update(&branches::update_from(UI, path, from, mode)?);
    Ok(())
}

pub fn branch_continue(path: &Path) -> Result<()> {
    print_update(&branches::continue_update(UI, path)?);
    Ok(())
}

pub fn branch_abort(path: &Path) -> Result<()> {
    let kind = branches::abort_update(UI, path)?;
    println!("Aborted the {kind:?}; the branch is back where it was.");
    Ok(())
}

pub fn branch_force_push(path: &Path) -> Result<()> {
    let p = branches::force_push_rebased(UI, path)?;
    println!("Pushed {} (force-with-lease)", p.branch);
    Ok(())
}

pub fn branch_delete_local(path: &Path, name: &str) -> Result<()> {
    branches::delete_local(UI, path, name)?;
    println!("Deleted the local copy of {name}.");
    Ok(())
}

pub fn local_plan(path: &Path) -> Result<()> {
    let p = gitpilot_core::local_deploy::plan(path)?;
    if !p.supported {
        println!("{}", p.reason.unwrap_or_default());
        return Ok(());
    }
    println!("Source: {}", p.source);
    println!("URL:    {}", p.url);
    println!("Docker: {:?}", p.docker);
    for f in &p.files {
        println!(
            "{}: {}",
            f.path,
            if f.exists {
                "exists (used as is)"
            } else {
                "would be added (--write-files)"
            }
        );
    }
    if p.postgres_suggested {
        println!("Prisma + PostgreSQL: add --postgres for a local database container.");
    }
    for n in &p.notes {
        println!("Note: {n}");
    }
    println!("Compose file (outside the repository): {}", p.compose_file);
    Ok(())
}

pub fn local_up(path: &Path, request: gitpilot_core::local_deploy::UpRequest) -> Result<()> {
    let r = gitpilot_core::local_deploy::up(UI, path, &request)?;
    println!(
        "{} {}",
        if r.healthy {
            "Running and healthy:"
        } else {
            "Started, not answering yet:"
        },
        r.url
    );
    Ok(())
}

pub fn local_status(path: &Path) -> Result<()> {
    let s = gitpilot_core::local_deploy::status(path)?;
    if s.services.is_empty() {
        println!("Not running.");
    }
    for x in &s.services {
        println!("  {:<10} {:<10} {}", x.service, x.state, x.health);
    }
    if s.running {
        println!("{}", s.url);
    }
    Ok(())
}

pub fn local_logs(path: &Path, tail: u32) -> Result<()> {
    for l in gitpilot_core::local_deploy::logs(path, tail)? {
        println!("{l}");
    }
    Ok(())
}

pub fn local_down(path: &Path) -> Result<()> {
    gitpilot_core::local_deploy::down(UI, path)?;
    println!("Stopped (database volume kept).");
    Ok(())
}
