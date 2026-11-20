//! Generates the per-command permissions (`allow-<command>`); `capabilities/main.json`
//! grants exactly these to the main window, so a command that is not listed in both
//! places cannot be called from the web view.

const COMMANDS: &[&str] = &[
    "app_info",
    "auth_status",
    "auth_login",
    "auth_switch",
    "auth_logout",
    "projects_list",
    "project_add",
    "project_detail",
    "project_ci",
    "runs_list",
    "push",
    "sync",
    "scan",
    "scan_tools",
    "open_editor",
    "open_folder",
    "open_url",
    "confirm_answer",
    "cancel_op",
    "auth_refresh",
    "templates_list",
    "project_new",
    "project_clone",
    "import_analyze",
    "import_fix_gitignore",
    "import_preview",
    "import_apply",
    "pr_status",
    "pr_merge",
    "pipeline_state",
    "pipeline_resync",
    "pipeline_eject",
    "servers_list",
    "server_add",
    "server_remove",
    "server_test",
    "env_list",
    "env_add",
    "env_remove",
    "deploy_env",
    "project_remove",
    "branches_list",
    "branches_fetch",
    "branch_create",
    "branch_switch",
    "branch_push",
    "develop_setup",
    "prs_list",
    "pr_open",
    "pr_merge_branch",
];

fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new()
            .app_manifest(tauri_build::AppManifest::new().commands(COMMANDS)),
    )
    .expect("failed to run tauri-build");
}
