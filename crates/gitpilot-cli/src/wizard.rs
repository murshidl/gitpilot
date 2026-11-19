use std::path::PathBuf;

use anyhow::Result;
use dialoguer::{Confirm, Input, Select, theme::ColorfulTheme};

use gitpilot_core::auth;
use gitpilot_core::scan::ScanRequest;
use gitpilot_core::types::{Target, Visibility};

use crate::commands::{self, UI};

fn input(label: &str) -> Result<String> {
    Ok(Input::<String>::with_theme(&ColorfulTheme::default())
        .with_prompt(label)
        .interact_text()?)
}

fn path() -> Result<PathBuf> {
    let raw = input("Project directory (full path)")?;
    Ok(PathBuf::from(
        raw.trim().trim_matches('"').trim_matches('\''),
    ))
}

fn execute(choice: usize) -> Result<bool> {
    match choice {
        0 => {
            if auth::is_authenticated() {
                commands::switch(None)?;
            } else {
                commands::login()?;
            }
        }
        1 => commands::workspace_init()?,
        2 => commands::project_list()?,
        3 => {
            let path = path()?;
            let public = Confirm::with_theme(&ColorfulTheme::default())
                .with_prompt("Publish as PUBLIC? (No = private)")
                .default(false)
                .interact()?;
            let visibility = if public {
                Visibility::Public
            } else {
                Visibility::Private
            };
            commands::publish(&path, None, Some(visibility), false)?;
        }
        4 => {
            let path = path()?;
            let cd = Confirm::with_theme(&ColorfulTheme::default())
                .with_prompt("Include Docker/GHCR deployment jobs? Requires self-hosted runners + Dockerfile")
                .default(false)
                .interact()?;
            commands::pipeline_init(&path, cd, false)?;
        }
        5 => {
            let path = path()?;
            commands::push(&path, "Update with GitPilot", false)?;
        }
        6 => {
            let path = path()?;
            commands::sync(&path)?;
        }
        7 => {
            let path = path()?;
            gitpilot_core::pipeline::status(UI, &path)?;
        }
        8 => {
            let path = path()?;
            let options = ["Staging", "PRODUCTION (manual approval required)"];
            let env = Select::with_theme(&ColorfulTheme::default())
                .with_prompt("Deployment target")
                .items(&options)
                .default(0)
                .interact()?;
            commands::deploy(
                &path,
                if env == 0 {
                    Target::Staging
                } else {
                    Target::Production
                },
            )?;
        }
        9 => {
            let repo = input("GitHub repository (OWNER/NAME)")?;
            commands::project_clone(&repo)?;
        }
        10 => {
            let path = path()?;
            commands::scan(ScanRequest::new(path), None)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub fn run() -> Result<()> {
    println!("\n==============================================");
    println!("  GITPILOT  |  GitHub + CI/CD manager");
    println!("==============================================");
    if !auth::is_authenticated() {
        println!("\nSTEP 1: Connect GitHub before using repository operations.");
        commands::login()?;
    }
    // Also help users who logged in using `gh` before installing GitPilot.
    auth::setup_git(UI)?;
    println!("\nActive GitHub account: @{}", auth::whoami()?);
    loop {
        let options = [
            "Switch GitHub account",
            "Initialize Private/Public workspace",
            "List/discover projects",
            "Publish a project to GitHub",
            "Generate CI/CD workflow",
            "Commit and push changes",
            "Safely sync an existing repo",
            "Show GitHub Actions runs",
            "Trigger deployment",
            "Clone from GitHub (on this PC)",
            "Security scan (secrets, code, dependencies, config)",
            "Exit",
        ];
        println!();
        let choice = Select::with_theme(&ColorfulTheme::default())
            .with_prompt("Choose an action")
            .items(&options)
            .default(0)
            .interact()?;
        match execute(choice) {
            Ok(true) => {}
            Ok(false) => break,
            Err(error) => eprintln!("\nAction failed: {error:#}\n"),
        }
    }
    Ok(())
}
