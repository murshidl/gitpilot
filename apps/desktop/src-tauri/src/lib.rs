//! GitPilot desktop app: a Tauri 2 shell around `gitpilot-core`.
//!
//! The web view (React, `apps/desktop/src`) calls the commands in [`commands`]; engine
//! progress, confirmations and child output come back as events through
//! [`bridge::TauriUi`].

pub mod bridge;
pub mod commands;
pub mod paths;

pub fn run() {
    // git/gh/docker must not flash console windows behind a GUI app on Windows.
    gitpilot_core::process::hide_console_windows(true);
    // CI badges and Actions polling reuse the verified account (invalidated on
    // login/switch/logout/refresh) instead of ~4 gh calls each.
    gitpilot_core::auth::enable_session_cache(true);
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(commands::AppState::default())
        .invoke_handler(tauri::generate_handler![
            commands::app_info,
            commands::auth_status,
            commands::auth_login,
            commands::auth_switch,
            commands::auth_logout,
            commands::projects_list,
            commands::project_add,
            commands::project_detail,
            commands::project_ci,
            commands::runs_list,
            commands::push,
            commands::sync,
            commands::scan,
            commands::scan_tools,
            commands::open_editor,
            commands::open_folder,
            commands::open_url,
            commands::confirm_answer,
            commands::cancel_op,
            commands::auth_refresh,
            commands::templates_list,
            commands::project_new,
            commands::project_clone,
            commands::import_analyze,
            commands::import_fix_gitignore,
            commands::import_preview,
            commands::import_apply,
            commands::pr_status,
            commands::pr_merge,
            commands::pipeline_state,
            commands::pipeline_resync,
            commands::pipeline_eject,
            commands::servers_list,
            commands::server_add,
            commands::server_remove,
            commands::server_test,
            commands::env_list,
            commands::env_add,
            commands::env_remove,
            commands::deploy_env,
            commands::project_remove,
            commands::branches_list,
            commands::branches_fetch,
            commands::branch_create,
            commands::branch_switch,
            commands::branch_push,
            commands::develop_setup,
            commands::prs_list,
            commands::pr_open,
            commands::pr_merge_branch,
            commands::run_failure,
            commands::untrack_suggestions,
            commands::untrack_search,
            commands::untrack_plan,
            commands::untrack_apply,
            commands::update_info,
            commands::branch_update,
            commands::branch_continue,
            commands::branch_abort,
            commands::branch_force_push,
            commands::branch_delete_local,
            commands::local_plan,
            commands::local_up,
            commands::local_status,
            commands::local_logs,
            commands::local_down,
            commands::import_fix_line_endings,
        ])
        .run(tauri::generate_context!())
        .expect("error while running GitPilot");
}
