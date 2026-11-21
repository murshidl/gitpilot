mod cli;
mod commands;
mod terminal;
mod wizard;

use anyhow::Result;
use clap::Parser;
use gitpilot_core::scan::ScanRequest;
use gitpilot_core::types::{Visibility, selected_visibility};
use gitpilot_core::{auth, config, github, pipeline, util};

use crate::cli::{
    AuthAction, BranchAction, Cli, Commands, ConfigAction, EnvAction, LocalAction, PipelineAction,
    PrAction, ProjectAction, RepoAction, ServerAction, WorkspaceAction,
};
use crate::commands::UI;

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        // No command is the FIRST-RUN workflow: connect GitHub, then manage projects.
        None | Some(Commands::Wizard) => wizard::run()?,
        Some(Commands::Auth { action }) => match action {
            AuthAction::Login => commands::login()?,
            AuthAction::Status | AuthAction::Accounts => auth::status(UI)?,
            AuthAction::Refresh => commands::refresh()?,
            AuthAction::Switch { user } => commands::switch(user.as_deref())?,
            AuthAction::Logout { user } => auth::logout(UI, user.as_deref())?,
        },
        Some(Commands::Config { action }) => match action {
            ConfigAction::Show => commands::config_show()?,
            ConfigAction::SetRoot { path } => commands::set_root(&path)?,
        },
        Some(Commands::Workspace { action }) => match action {
            WorkspaceAction::Init => commands::workspace_init()?,
            WorkspaceAction::Scan => commands::project_list()?,
        },
        Some(Commands::Project { action }) => match action {
            ProjectAction::New {
                name,
                template,
                public,
                private,
                publish,
                open,
                develop,
            } => {
                let visibility =
                    selected_visibility(public, private).unwrap_or(Visibility::Private);
                match template {
                    None => commands::project_new(&name, visibility)?,
                    Some(template) => commands::project_create(
                        &name, template, visibility, publish, open, develop,
                    )?,
                }
            }
            ProjectAction::Import {
                path,
                mode,
                yes_pr,
                dry_run,
                public,
                fix_gitignore,
            } => commands::project_import(
                &util::project_path(path)?,
                mode,
                yes_pr,
                dry_run,
                public,
                fix_gitignore,
            )?,
            ProjectAction::Pr {
                path,
                number,
                merge,
            } => commands::project_pr(&util::project_path(path)?, number, merge)?,
            ProjectAction::Add { path } => commands::project_add(&path)?,
            ProjectAction::Remove { project } => commands::project_remove(&project)?,
            ProjectAction::List => commands::project_list()?,
            ProjectAction::Detect { path } => commands::project_detect(&util::project_path(path)?)?,
            ProjectAction::Clone { repo } => commands::project_clone(&repo)?,
        },
        Some(Commands::Publish {
            path,
            name,
            public,
            private,
            yes,
        }) => {
            let visibility = selected_visibility(public, private);
            commands::publish(&util::project_path(path)?, name.as_deref(), visibility, yes)?;
        }
        Some(Commands::Push { path, message, yes }) => {
            commands::push(&util::project_path(path)?, &message, yes)?;
        }
        Some(Commands::Sync { path }) => commands::sync(&util::project_path(path)?)?,
        Some(Commands::Repo { action }) => match action {
            RepoAction::Link { repo, path } => {
                commands::repo_link(&repo, &util::project_path(path)?)?
            }
            RepoAction::List { owner } => github::list(UI, owner.as_deref())?,
            RepoAction::Info { path } => github::info(UI, &util::project_path(path)?)?,
        },
        Some(Commands::Pipeline { action }) => match action {
            PipelineAction::Init {
                path,
                with_deploy,
                force,
            } => {
                commands::pipeline_init(&util::project_path(path)?, with_deploy, force)?;
            }
            PipelineAction::Pin { path } => commands::pipeline_pin(&util::project_path(path)?)?,
            PipelineAction::Validate { path } => {
                commands::pipeline_validate(&util::project_path(path)?)?
            }
            PipelineAction::Resync { path } => {
                commands::pipeline_resync(&util::project_path(path)?)?
            }
            PipelineAction::Eject { path } => commands::pipeline_eject(&util::project_path(path)?)?,
            PipelineAction::Run { path, yes } => {
                commands::pipeline_run(&util::project_path(path)?, yes)?
            }
            PipelineAction::Status { path } => pipeline::status(UI, &util::project_path(path)?)?,
            PipelineAction::Watch { path } => pipeline::watch(UI, &util::project_path(path)?)?,
            PipelineAction::Failures { run, open, path } => {
                commands::pipeline_failures(&util::project_path(path)?, run, open)?
            }
        },
        Some(Commands::Scan {
            path,
            fail_on,
            only,
            no_history,
            no_docker,
            json,
            image,
            tools,
        }) => {
            if tools {
                let path = path.or_else(|| {
                    std::env::current_dir()
                        .ok()
                        .filter(|d| config::pipeline_file(d).exists())
                });
                commands::scan_tools(path)?;
            } else {
                commands::scan(
                    ScanRequest {
                        path: util::project_path(path)?,
                        fail_on,
                        only,
                        no_history,
                        no_docker,
                        image,
                    },
                    json,
                )?;
            }
        }
        Some(Commands::Deploy { target, path }) => {
            commands::deploy(&util::project_path(path)?, &target)?
        }
        Some(Commands::Branch { action }) => match action {
            BranchAction::List { path } => commands::branch_list(&util::project_path(path)?)?,
            BranchAction::New {
                name,
                from,
                no_push,
                path,
            } => {
                commands::branch_new(&util::project_path(path)?, &name, from.as_deref(), !no_push)?
            }
            BranchAction::Switch { name, path } => {
                commands::branch_switch(&util::project_path(path)?, &name)?
            }
            BranchAction::Push { path } => commands::branch_push(&util::project_path(path)?)?,
            BranchAction::SetupDevelop { path } => {
                commands::setup_develop(&util::project_path(path)?)?
            }
            BranchAction::Update { from, rebase, path } => {
                commands::branch_update(&util::project_path(path)?, &from, rebase)?
            }
            BranchAction::Continue { path } => {
                commands::branch_continue(&util::project_path(path)?)?
            }
            BranchAction::Abort { path } => commands::branch_abort(&util::project_path(path)?)?,
            BranchAction::ForcePush { path } => {
                commands::branch_force_push(&util::project_path(path)?)?
            }
            BranchAction::DeleteLocal { name, path } => {
                commands::branch_delete_local(&util::project_path(path)?, &name)?
            }
        },
        Some(Commands::Pr { action }) => match action {
            PrAction::List { path } => commands::pr_list(&util::project_path(path)?)?,
            PrAction::Open {
                base,
                from,
                title,
                path,
            } => commands::pr_open(
                &util::project_path(path)?,
                &base,
                title.as_deref(),
                from.as_deref(),
            )?,
            PrAction::Merge { number, path } => {
                commands::pr_merge(&util::project_path(path)?, number)?
            }
        },
        Some(Commands::Server { action }) => match action {
            ServerAction::Add {
                name,
                host,
                user,
                port,
                method,
                dir,
                replace,
            } => commands::server_add(&name, host, user, port, method, dir, replace)?,
            ServerAction::List => commands::server_list()?,
            ServerAction::Test { name } => commands::server_test(&name)?,
            ServerAction::Remove { name } => commands::server_remove(&name)?,
        },
        Some(Commands::Env { action }) => match action {
            EnvAction::Add {
                name,
                server,
                auto,
                approval,
                health_url,
                branch,
                path,
            } => commands::env_add(
                &util::project_path(path)?,
                &name,
                &server,
                auto,
                approval,
                health_url,
                branch,
            )?,
            EnvAction::List { path } => commands::env_list(&util::project_path(path)?)?,
            EnvAction::Remove { name, path } => {
                commands::env_remove(&util::project_path(path)?, &name)?
            }
        },
        Some(Commands::Untrack {
            items,
            message,
            dry_run,
            yes,
            path,
        }) => commands::untrack(&util::project_path(path)?, &items, &message, dry_run, yes)?,
        Some(Commands::Local { action }) => match action {
            LocalAction::Plan { path } => commands::local_plan(&util::project_path(path)?)?,
            LocalAction::Up {
                postgres,
                write_files,
                port,
                yes,
                path,
            } => commands::local_up(
                &util::project_path(path)?,
                gitpilot_core::local_deploy::UpRequest {
                    postgres,
                    write_files,
                    port,
                    yes,
                },
            )?,
            LocalAction::Status { path } => commands::local_status(&util::project_path(path)?)?,
            LocalAction::Logs { tail, path } => {
                commands::local_logs(&util::project_path(path)?, tail)?
            }
            LocalAction::Down { path } => commands::local_down(&util::project_path(path)?)?,
        },
        Some(Commands::Status { path }) => commands::status(path)?,
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("\nError: {error:#}");
        std::process::exit(1);
    }
}
