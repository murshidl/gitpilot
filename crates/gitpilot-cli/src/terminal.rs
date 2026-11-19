//! Terminal front end: renders engine events as v0.2.1 printed them, asks with
//! Dialoguer, and runs user-visible child processes attached to this terminal.

use std::process::ExitStatus;

use dialoguer::{Confirm, theme::ColorfulTheme};
use gitpilot_core::import::{ChecksState, HealthReport, Level, PrInfo, Proposal};
use gitpilot_core::scan::{DockerState, ScanReport, Severity, ToolsReport};
use gitpilot_core::types::Visibility;
use gitpilot_core::ui::{ChildCommand, Confirmation, Event, SecretScope, StepKind, Ui};

pub struct TerminalUi;

impl Ui for TerminalUi {
    fn event(&self, event: Event) {
        match event {
            Event::StepStarted {
                kind: StepKind::LocalCi,
                label,
            } => println!("\n[GitPilot CI] {label}"),
            Event::StepStarted { .. } | Event::StepFinished { .. } => {}
            Event::Info { message } => println!("{message}"),
            Event::Notice { message } => eprintln!("{message}"),
            Event::Warning { message } => eprintln!("WARNING: {message}"),
            Event::StagedFiles { files } => {
                if files.is_empty() {
                    println!("No new changes to commit.");
                } else {
                    println!("\nStaged changes:\n{}", files.join("\n"));
                }
            }
            Event::Unstaged => {
                eprintln!("Unstaged the files GitPilot staged; your working tree is unchanged.")
            }
            Event::SecretFindings {
                scope, findings, ..
            } => {
                eprintln!(
                    "\n{}",
                    match scope {
                        SecretScope::StagedFiles => "Secret scan of staged files:",
                        SecretScope::UnpushedCommits => "Secret scan of commits to push:",
                    }
                );
                for f in &findings {
                    let marker = if f.severity >= Severity::High {
                        "BLOCK"
                    } else {
                        "warn "
                    };
                    eprintln!(
                        "  {marker} {} {}  [{} {}]",
                        f.location(),
                        f.title,
                        f.scanner,
                        f.rule
                    );
                }
            }
            // The full scanner table is printed with the report.
            Event::ScannerStatus { .. } => {}
            Event::ActionPins { pins } => {
                for pin in pins {
                    match pin.sha {
                        Some(sha) => println!("Pinned {} -> {sha}", pin.action),
                        None => println!("NOT pinned {} (mutable tag)", pin.action),
                    }
                }
            }
            Event::PublishPlan {
                account,
                repository,
                source,
                visibility,
            } => {
                println!("\nGitHub account: @{account}");
                println!("Repository: {repository}");
                println!("Source directory: {}", source.display());
                println!(
                    "Requested visibility: {}",
                    visibility.to_string().to_uppercase()
                );
                if visibility == Visibility::Public {
                    println!(
                        "WARNING: Public repositories expose all commits, files and history to everyone."
                    );
                }
            }
            Event::DeployPlan {
                repository,
                target,
                git_ref,
            } => {
                println!("Repository: {repository}");
                println!("Deploy target: {target}");
                println!("Git ref: {git_ref}");
            }
            Event::LocalCiPlan {
                project,
                static_site,
                steps,
            } => {
                println!("Local CI plan for {project}:");
                if static_site {
                    println!("  Confirm index.html exists");
                } else {
                    for step in steps {
                        println!("  {} -> {}", step.name, step.command);
                    }
                }
            }
            Event::PullRequestOpened { number, url } => {
                println!("\nPull request #{number}: {url}");
            }
            Event::ChildOutput { line, stderr, .. } => {
                if stderr {
                    eprintln!("{line}");
                } else {
                    println!("{line}");
                }
            }
        }
    }

    fn confirm(&self, confirmation: &Confirmation) -> bool {
        Confirm::with_theme(&ColorfulTheme::default())
            .with_prompt(&confirmation.prompt)
            .default(confirmation.default)
            .interact()
            .unwrap_or_else(|error| {
                eprintln!("Prompt failed ({error}); treating as \"no\".");
                false
            })
    }

    /// git, gh (including `gh auth login` and `gh run watch`) and local builds share this
    /// terminal, exactly as in v0.2.1.
    fn run_child(&self, command: &ChildCommand) -> std::io::Result<ExitStatus> {
        command.run_inherited()
    }
}

pub fn print_report(report: &ScanReport) {
    println!("\nGitPilot security scan: {}", report.project);
    println!("\nScanners:");
    for run in &report.scanners {
        println!(
            "  {:<12} {:<9} [{}] {}",
            run.category, run.tool, run.mode, run.outcome
        );
    }
    if report.findings.is_empty() {
        println!("\nNo findings.");
    } else {
        println!();
        for f in &report.findings {
            println!(
                "{:<9} {:<10} {:<40} {}  [{} {}]",
                f.severity.label(),
                f.category.label(),
                f.location(),
                f.title,
                f.scanner,
                f.rule
            );
            if let Some(fix) = &f.fix {
                println!("{:<21}-> {fix}", "");
            }
        }
    }
    println!(
        "\nSummary: {} critical, {} high, {} medium, {} low, {} info",
        report.count(Severity::Critical),
        report.count(Severity::High),
        report.count(Severity::Medium),
        report.count(Severity::Low),
        report.count(Severity::Info)
    );
    let missing = report.incomplete();
    if missing > 0 {
        println!("NOTE: {missing} scanner(s) did not run; coverage is incomplete (see above).");
    }
    println!(
        "Gate (fail on {} and above): {}",
        report.fail_on.label(),
        if report.passed { "PASSED" } else { "FAILED" }
    );
}

pub fn print_tools(report: &ToolsReport) {
    println!(
        "Docker: {}",
        match report.docker_state {
            DockerState::Available => "available (used as fallback)",
            DockerState::EngineDown => "installed, but the engine is not running",
            DockerState::Missing => "not available",
        }
    );
    for tool in &report.tools {
        match &tool.mode {
            None if tool.engine_down => println!(
                "  {:<9} docker engine not running -> {}",
                tool.name, tool.install_hint
            ),
            None => println!("  {:<9} missing -> {}", tool.name, tool.install_hint),
            Some(mode) => println!("  {:<9} {mode}", tool.name),
        }
    }
    println!("  builtin   always available (high-confidence secret patterns)");
}

pub fn print_health(report: &HealthReport) {
    println!("\nGitPilot health report: {}", report.path.display());
    println!("Technology: {}", report.technology_label);
    if let Some(pm) = &report.package_manager {
        println!(
            "Package manager: {pm}{}",
            report
                .lockfile
                .as_ref()
                .map(|l| format!(" ({l})"))
                .unwrap_or_default()
        );
    }
    for script in &report.scripts {
        println!("  script {:<10} {}", script.name, script.command);
    }
    if report.dockerfile || !report.compose.is_empty() {
        println!(
            "Docker: {}{}",
            if report.dockerfile { "Dockerfile " } else { "" },
            report.compose.join(" ")
        );
    }
    println!();
    for check in &report.checks {
        let mark = match check.level {
            Level::Ok => "OK  ",
            Level::Warn => "WARN",
            Level::Fail => "FAIL",
        };
        println!("[{mark}] {}", check.title);
        if let Some(detail) = &check.detail {
            println!("       {detail}");
        }
    }
    for f in report.secret_findings.iter().take(20) {
        println!("       {} {} {}", f.severity.label(), f.location(), f.title);
    }
    println!(
        "\nResult: {}",
        if report.blocking {
            "BLOCKED (fix the FAIL items)"
        } else {
            "ready"
        }
    );
}

pub fn print_proposal(proposal: &Proposal) {
    println!("\nProposed changes (mode {}):", proposal.mode);
    for file in &proposal.writes {
        println!("  write  {file}");
    }
    for file in &proposal.deletions {
        println!("  delete {file}");
    }
    match &proposal.base {
        Some(base) => println!(
            "  via branch {} -> pull request into {base}",
            proposal.branch
        ),
        None => println!("  via git init + publish (new GitHub repository)"),
    }
    for warning in &proposal.warnings {
        eprintln!("WARNING: {warning}");
    }
}

pub fn print_pr(pr: &PrInfo) {
    println!(
        "\nPR #{} [{}] {} -> {}: {}",
        pr.number,
        pr.state.to_ascii_lowercase(),
        pr.head,
        pr.base,
        pr.url
    );
    for check in &pr.checks {
        let state = if check.status == "completed" {
            check.conclusion.as_str()
        } else {
            check.status.as_str()
        };
        println!("  {:<12} {}", state, check.name);
    }
    println!(
        "Checks: {}",
        match pr.checks_state {
            ChecksState::None => "none reported yet",
            ChecksState::Pending => "running",
            ChecksState::Success => "green (merge with --merge)",
            ChecksState::Failure => "FAILING",
        }
    );
}
