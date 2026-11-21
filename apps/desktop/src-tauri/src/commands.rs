//! Tauri commands: the only entry points the web view has into the engine.
//!
//! Rules: every engine call runs on a blocking worker thread (never the main thread);
//! every path is validated by [`crate::paths`]; nothing takes a shell string; one
//! long-running operation per project (and one GitHub auth operation) at a time.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gitpilot_core::editor::{self, Editor, EditorKind};
use gitpilot_core::error::{Cancelled, MissingScope, SecretsBlocked, SecurityGateFailed};
use gitpilot_core::git::{self, GitStatus, PushOutcome, SyncOutcome};
use gitpilot_core::import::{
    self, CiMode, HealthReport, ImportBlocked, ImportOutcome, ImportRequest, PrInfo, Proposal,
};
use gitpilot_core::pipeline::{self, RunSummary};
use gitpilot_core::pipeline::{ManagedResult, ValidateReport};
use gitpilot_core::project::{self, ProjectKind};
use gitpilot_core::scaffold::{self, NewProjectRequest, NewProjectResult, Template, TemplateInfo};
use gitpilot_core::scan::{self, ScanReport, ScanRequest, ToolsReport};
use gitpilot_core::types::Visibility;
use gitpilot_core::{auth, process};
use serde::Serialize;
use serde_json::Value;
use tauri::{AppHandle, State};

use crate::bridge::{Cancels, Confirmations, TauriUi};
use crate::paths;

// ------------------------------------------------------------------ errors

/// Error shape the web view receives: `{kind, message, details?}`.
#[derive(Debug, Clone, Serialize)]
pub struct CommandError {
    /// secrets_blocked | security_gate_failed | missing_scope | import_blocked | cancelled |
    /// busy | invalid | error
    pub kind: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl CommandError {
    fn new(kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            details: None,
        }
    }
}

impl From<anyhow::Error> for CommandError {
    fn from(error: anyhow::Error) -> Self {
        let message = format!("{error:#}");
        let typed = |kind, details: Option<Value>| CommandError {
            kind,
            message: message.clone(),
            details,
        };
        if let Some(blocked) = gitpilot_core::error::find::<SecretsBlocked>(&error) {
            typed("secrets_blocked", serde_json::to_value(blocked).ok())
        } else if let Some(gate) = gitpilot_core::error::find::<SecurityGateFailed>(&error) {
            typed("security_gate_failed", serde_json::to_value(gate).ok())
        } else if let Some(missing) = gitpilot_core::error::find::<MissingScope>(&error) {
            typed("missing_scope", serde_json::to_value(missing).ok())
        } else if let Some(blocked) = gitpilot_core::error::find::<ImportBlocked>(&error) {
            typed("import_blocked", serde_json::to_value(blocked).ok())
        } else if gitpilot_core::error::find::<Cancelled>(&error).is_some() {
            typed("cancelled", None)
        } else {
            typed("error", None)
        }
    }
}

type CmdResult<T> = Result<T, CommandError>;

fn invalid(error: anyhow::Error) -> CommandError {
    CommandError::new("invalid", format!("{error:#}"))
}

// ------------------------------------------------------------------ state

/// Shared app state (cheap to clone into worker threads).
#[derive(Clone, Default)]
pub struct AppState {
    pub confirmations: Arc<Confirmations>,
    pub cancels: Arc<Cancels>,
    busy: Arc<Mutex<HashSet<String>>>,
}

/// Held while an operation runs; frees the key on drop (also on panic).
pub struct BusyGuard {
    busy: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.busy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl AppState {
    /// Claim `key` (a project path or "github-auth") or fail with `busy`.
    pub fn begin(&self, key: &str) -> CmdResult<BusyGuard> {
        let mut busy = self
            .busy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !busy.insert(key.to_owned()) {
            return Err(CommandError::new(
                "busy",
                if key == AUTH_KEY {
                    "A GitHub login is still waiting. Enter the code shown in GitPilot on the GitHub page, or press Cancel."
                } else {
                    "Another GitPilot operation is still running for this project (press Cancel there to stop it)."
                },
            ));
        }
        Ok(BusyGuard {
            busy: self.busy.clone(),
            key: key.to_owned(),
        })
    }

    fn ui(&self, app: &AppHandle, op_id: &str) -> CmdResult<TauriUi<AppHandle>> {
        let op_id = valid_op_id(op_id)?;
        Ok(
            TauriUi::new(Arc::new(app.clone()), op_id, self.confirmations.clone())
                .cancellable(self.cancels.clone()),
        )
    }
}

const AUTH_KEY: &str = "github-auth";

/// Engine result -> command result; anything after a Cancel press is `cancelled`.
fn finish<T>(ui: &TauriUi<AppHandle>, result: anyhow::Result<T>) -> CmdResult<T> {
    match result {
        Err(_) if ui.was_cancelled() => Err(CommandError::new("cancelled", "Cancelled.")),
        other => other.map_err(CommandError::from),
    }
}

fn valid_op_id(op_id: &str) -> CmdResult<&str> {
    if op_id.is_empty()
        || op_id.len() > 64
        || !op_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(CommandError::new("invalid", "Invalid operation id"));
    }
    Ok(op_id)
}

/// Run blocking engine code on Tauri's blocking pool.
async fn blocking<T, F>(f: F) -> CmdResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> CmdResult<T> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| CommandError::new("error", format!("Worker failed: {e}")))?
}

fn project(path: &str) -> CmdResult<PathBuf> {
    paths::validate_project(path).map_err(invalid)
}

fn path_key(path: &std::path::Path) -> String {
    path.display().to_string()
}

// ------------------------------------------------------------------ app / account

#[derive(Debug, Serialize)]
pub struct AppInfo {
    pub version: &'static str,
    pub platform: &'static str,
    pub editors: Vec<Editor>,
}

#[tauri::command]
pub async fn app_info() -> CmdResult<AppInfo> {
    blocking(|| {
        Ok(AppInfo {
            version: gitpilot_core::VERSION,
            platform: std::env::consts::OS,
            editors: editor::detect(),
        })
    })
    .await
}

#[derive(Debug, Serialize)]
pub struct AuthStatus {
    pub gh_installed: bool,
    pub git_installed: bool,
    pub logged_in: bool,
    /// Active account.
    pub user: Option<String>,
    /// All accounts gh knows for github.com.
    pub accounts: Vec<String>,
    /// OAuth scopes of the active token (`None` = gh does not report them).
    pub scopes: Option<Vec<String>>,
    /// Required scopes the active token lacks (e.g. `workflow`) -> "Fix" button.
    pub missing_scopes: Vec<String>,
    /// Accounts came from `gh auth status --json` (else parsed from text).
    pub structured: bool,
}

/// Account names from `gh auth status` ("Logged in to github.com account NAME (keyring)").
pub fn parse_accounts(text: &str) -> Vec<String> {
    let re = regex::Regex::new(r"Logged in to github\.com account ([A-Za-z0-9-]+)").unwrap();
    let mut out: Vec<String> = Vec::new();
    for c in re.captures_iter(text) {
        if !out.iter().any(|a| a == &c[1]) {
            out.push(c[1].to_owned());
        }
    }
    out
}

fn valid_user(user: &str) -> CmdResult<&str> {
    if user.is_empty()
        || user.len() > 39
        || user.starts_with('-')
        || !user.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(CommandError::new("invalid", "Invalid GitHub user name"));
    }
    Ok(user)
}

#[tauri::command]
pub async fn auth_status() -> CmdResult<AuthStatus> {
    blocking(|| {
        let gh_installed = process::ensure_installed("gh").is_ok();
        let git_installed = process::ensure_installed("git").is_ok();
        let mut status = AuthStatus {
            gh_installed,
            git_installed,
            logged_in: false,
            user: None,
            accounts: vec![],
            scopes: None,
            missing_scopes: vec![],
            structured: false,
        };
        if !gh_installed {
            return Ok(status);
        }
        // The Account screen always asks gh (Refresh after an external `gh auth` change).
        auth::invalidate_session();
        status.logged_in = auth::is_authenticated();
        status.structured = auth::status_json_supported();
        let accounts = auth::accounts().unwrap_or_default();
        status.accounts = accounts.iter().map(|a| a.login.clone()).collect();
        if let Some(active) = accounts.iter().find(|a| a.active) {
            status.scopes = active.scopes.clone();
            status.missing_scopes = active.missing_scopes();
        }
        status.user = if status.logged_in {
            auth::whoami().ok()
        } else {
            None
        };
        Ok(status)
    })
    .await
}

/// Add the `workflow` scope to the active login (Account -> "Fix").
#[tauri::command]
pub async fn auth_refresh(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
) -> CmdResult<String> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let _guard = state.begin(AUTH_KEY)?;
        finish(&ui, auth::refresh(&ui))
    })
    .await
}

#[tauri::command]
pub async fn auth_login(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
) -> CmdResult<String> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let _guard = state.begin(AUTH_KEY)?;
        finish(&ui, auth::login(&ui))
    })
    .await
}

#[tauri::command]
pub async fn auth_switch(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    user: String,
) -> CmdResult<String> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    valid_user(&user)?;
    blocking(move || {
        let _guard = state.begin(AUTH_KEY)?;
        finish(&ui, auth::switch(&ui, Some(&user)))
    })
    .await
}

#[tauri::command]
pub async fn auth_logout(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    user: String,
) -> CmdResult<()> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    valid_user(&user)?;
    blocking(move || {
        let _guard = state.begin(AUTH_KEY)?;
        finish(&ui, auth::logout(&ui, Some(&user)))
    })
    .await
}

// ------------------------------------------------------------------ projects

#[derive(Debug, Serialize)]
pub struct ProjectRow {
    /// "Private/name", "Public/name" or "registered/name".
    pub label: String,
    pub group: String,
    pub name: String,
    pub path: String,
    pub kind: Option<ProjectKind>,
    pub kind_label: String,
}

/// Display group of a core label: "private/x" -> "Private" (the CLI keeps its lowercase
/// labels; the app shows the workspace folder names).
pub fn display_group(group: &str) -> String {
    match group {
        "private" => "Private".to_owned(),
        "public" => "Public".to_owned(),
        other => other.to_owned(),
    }
}

fn row(label: String, path: PathBuf, kind: Option<ProjectKind>) -> ProjectRow {
    let (group, name) = label
        .split_once('/')
        .map(|(g, n)| (display_group(g), n.to_owned()))
        .unwrap_or_else(|| (String::new(), label.clone()));
    let label = if group.is_empty() {
        label
    } else {
        format!("{group}/{name}")
    };
    ProjectRow {
        kind_label: kind.map_or_else(|| "Unknown".to_owned(), |k| k.to_string()),
        label,
        group,
        name,
        path: dunce::simplified(&path).display().to_string(),
        kind,
    }
}

#[tauri::command]
pub async fn projects_list() -> CmdResult<Vec<ProjectRow>> {
    blocking(|| {
        Ok(project::list()?
            .into_iter()
            .map(|p| row(p.label, p.path, p.kind))
            .collect())
    })
    .await
}

#[tauri::command]
pub async fn project_add(path: String) -> CmdResult<ProjectRow> {
    blocking(move || {
        let folder = paths::validate_new_folder(&path).map_err(invalid)?;
        let (name, path) = project::register(&folder)?;
        let kind = project::detect(&path).ok();
        // A workspace folder (or one registered before) keeps its existing entry.
        let label = project::label_for(&path)?.unwrap_or_else(|| format!("registered/{name}"));
        Ok(row(label, path, kind))
    })
    .await
}

#[derive(Debug, Serialize)]
pub struct ChangedFile {
    /// Two-letter `git status --short` code (e.g. " M", "??").
    pub status: String,
    pub file: String,
}

#[derive(Debug, Serialize)]
pub struct ProjectDetail {
    pub path: String,
    pub kind_label: String,
    pub is_repo: bool,
    pub git: Option<GitStatus>,
    pub changes: Vec<ChangedFile>,
    pub github_url: Option<String>,
    pub has_pipeline_config: bool,
    /// Why `git` is missing (e.g. not a repository).
    pub note: Option<String>,
    /// Changed files that differ only in CRLF/LF line endings.
    pub eol_only: Vec<String>,
    /// A merge/rebase waiting for Continue / Abort.
    pub in_progress: Option<branches::InProgress>,
}

pub fn parse_short_status(text: &str) -> Vec<ChangedFile> {
    text.lines()
        .filter(|l| l.len() > 3)
        .map(|l| ChangedFile {
            status: l[..2].to_owned(),
            file: l[3..].trim_matches('"').to_owned(),
        })
        .collect()
}

#[tauri::command]
pub async fn project_detail(path: String) -> CmdResult<ProjectDetail> {
    blocking(move || {
        let path = project(&path)?;
        let kind_label =
            project::detect(&path).map_or_else(|_| "Unknown".to_owned(), |k| k.to_string());
        let has_pipeline_config = gitpilot_core::config::pipeline_file(&path).exists();
        let display = dunce::simplified(&path).display().to_string();
        match git::status(&path) {
            Ok(status) => Ok(ProjectDetail {
                path: display,
                kind_label,
                is_repo: true,
                changes: parse_short_status(&status.changes),
                github_url: paths::github_web_url(&status.origin),
                eol_only: if status.changes.is_empty() {
                    vec![]
                } else {
                    git::eol_only_changes(&path).unwrap_or_default()
                },
                in_progress: branches::in_progress(&path),
                git: Some(status),
                has_pipeline_config,
                note: None,
            }),
            Err(error) => Ok(ProjectDetail {
                path: display,
                kind_label,
                is_repo: false,
                git: None,
                changes: vec![],
                github_url: None,
                has_pipeline_config,
                note: Some(format!("{error:#}")),
                eol_only: vec![],
                in_progress: None,
            }),
        }
    })
    .await
}

/// CI badge state of a project.
#[derive(Debug, Serialize)]
pub struct CiState {
    /// origin is a github.com repository.
    pub on_github: bool,
    /// The checkout has at least one `.github/workflows/*.yml`.
    pub has_workflow: bool,
    /// Latest Actions run (any workflow).
    pub run: Option<RunSummary>,
}

pub fn has_workflow_files(path: &std::path::Path) -> bool {
    std::fs::read_dir(path.join(".github/workflows"))
        .map(|d| {
            d.flatten().any(|e| {
                let n = e.file_name().to_string_lossy().to_ascii_lowercase();
                n.ends_with(".yml") || n.ends_with(".yaml")
            })
        })
        .unwrap_or(false)
}

/// CI badge: not on GitHub / no workflow / latest run.
#[tauri::command]
pub async fn project_ci(path: String) -> CmdResult<CiState> {
    blocking(move || {
        let path = project(&path)?;
        let on_github = git::origin(&path)
            .ok()
            .flatten()
            .and_then(|o| paths::github_web_url(&o))
            .is_some()
            || gitpilot_core::git::origin_config_url(&path)
                .and_then(|o| paths::github_web_url(&o))
                .is_some();
        let has_workflow = has_workflow_files(&path);
        if !on_github {
            return Ok(CiState {
                on_github,
                has_workflow,
                run: None,
            });
        }
        Ok(CiState {
            on_github,
            has_workflow,
            run: pipeline::runs(&path, 1)?.into_iter().next(),
        })
    })
    .await
}

#[tauri::command]
pub async fn runs_list(path: String, limit: Option<u32>) -> CmdResult<Vec<RunSummary>> {
    blocking(move || {
        let path = project(&path)?;
        Ok(pipeline::runs(&path, limit.unwrap_or(15).clamp(1, 50))?)
    })
    .await
}

// ------------------------------------------------------------------ push / sync / scan

pub fn valid_message(message: &str) -> CmdResult<String> {
    let message = message.trim();
    if message.is_empty() {
        return Err(CommandError::new("invalid", "Enter a commit message."));
    }
    if message.len() > 5000 || message.contains('\0') {
        return Err(CommandError::new("invalid", "Invalid commit message."));
    }
    Ok(message.to_owned())
}

#[tauri::command]
pub async fn push(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    message: String,
) -> CmdResult<PushOutcome> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    let message = valid_message(&message)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        // yes = false: the commit is always confirmed in the app's review modal.
        finish(&ui, git::push_changes(&ui, &path, &message, false))
    })
    .await
}

#[tauri::command]
pub async fn sync(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<SyncOutcome> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, git::sync(&ui, &path))
    })
    .await
}

/// Full scan with project settings (= `gitpilot scan`). The gate result is
/// `report.passed`; the report is returned either way.
#[tauri::command]
pub async fn scan(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<ScanReport> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, scan::run(&ui, ScanRequest::new(path)))
    })
    .await
}

#[tauri::command]
pub async fn scan_tools(path: String) -> CmdResult<ToolsReport> {
    blocking(move || {
        let path = project(&path)?;
        Ok(scan::tools(Some(path))?)
    })
    .await
}

// ------------------------------------------------------------------ new project

#[tauri::command]
pub fn templates_list() -> Vec<TemplateInfo> {
    scaffold::templates()
}

/// `project new --template` (folder created inside the workspace root).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn project_new(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    name: String,
    template: Template,
    visibility: Visibility,
    publish: bool,
    develop: Option<bool>,
) -> CmdResult<NewProjectResult> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    scaffold::valid_project_name(name.trim()).map_err(invalid)?;
    blocking(move || {
        let _guard = state.begin(&format!("new:{}", name.trim()))?;
        finish(
            &ui,
            scaffold::create(
                &ui,
                &NewProjectRequest {
                    name: name.trim().to_owned(),
                    template,
                    visibility,
                    publish,
                    // The publish step is confirmed in the wizard modal (PUBLIC separately).
                    yes: false,
                    develop: develop.unwrap_or(false) && publish,
                },
            ),
        )
    })
    .await
}

/// OWNER/NAME for "clone from GitHub".
pub fn valid_repo(repo: &str) -> CmdResult<&str> {
    let repo = repo.trim();
    let ok = repo.split_once('/').is_some_and(|(owner, name)| {
        !name.contains('/')
            && gitpilot_core::util::valid_name(owner).is_ok()
            && gitpilot_core::util::valid_name(name).is_ok()
            && !owner.starts_with('-')
            && !name.starts_with('-')
    });
    if !ok {
        return Err(CommandError::new(
            "invalid",
            "Enter the repository as OWNER/NAME, e.g. murshidl/my-project.",
        ));
    }
    Ok(repo)
}

/// Clone OWNER/NAME into Private/ or Public/ (existing clone flow).
#[tauri::command]
pub async fn project_clone(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    repo: String,
) -> CmdResult<ProjectRow> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    let repo = valid_repo(&repo)?.to_owned();
    blocking(move || {
        let _guard = state.begin(&format!("clone:{repo}"))?;
        let path = finish(&ui, project::clone_remote(&ui, &repo))?;
        let path = dunce::canonicalize(&path).unwrap_or(path);
        let kind = project::detect(&path).ok();
        let label = project::list()?
            .into_iter()
            .find(|p| dunce::canonicalize(&p.path).ok().as_ref() == Some(&path))
            .map(|p| p.label)
            .unwrap_or_else(|| format!("registered/{}", path.display()));
        Ok(row(label, path, kind))
    })
    .await
}

// ------------------------------------------------------------------ import

/// Read-only health report of a known project (pick + register it with `project_add`).
#[tauri::command]
pub async fn import_analyze(path: String) -> CmdResult<HealthReport> {
    blocking(move || {
        let path = project(&path)?;
        Ok(import::analyze(&path)?)
    })
    .await
}

/// Appends GitPilot's missing baseline rules to the project's `.gitignore`; returns them.
#[tauri::command]
pub async fn import_fix_gitignore(path: String) -> CmdResult<Vec<String>> {
    blocking(move || {
        let path = project(&path)?;
        Ok(import::add_gitignore_rules(&path)?)
    })
    .await
}

/// Files GitPilot would write (resolves action pins with gh; writes nothing).
#[tauri::command]
pub async fn import_preview(path: String, mode: CiMode) -> CmdResult<Proposal> {
    blocking(move || {
        let path = project(&path)?;
        let ui = gitpilot_core::RecordingUi::default();
        Ok(import::propose(&ui, &path, mode)?)
    })
    .await
}

/// Apply via pull request (or publish for a folder without git/origin).
#[tauri::command]
pub async fn import_apply(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    mode: CiMode,
    visibility: Option<Visibility>,
) -> CmdResult<ImportOutcome> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(
            &ui,
            import::apply(
                &ui,
                &ImportRequest {
                    path,
                    mode,
                    // Only used by the publish route (folder not on GitHub yet); PUBLIC
                    // gets its own red confirmation from the engine.
                    visibility: Some(visibility.unwrap_or(Visibility::Private)),
                    // Confirmed in the app's modal with the staged-file list.
                    yes: false,
                },
            ),
        )
    })
    .await
}

#[tauri::command]
pub async fn pr_status(path: String, number: Option<u64>) -> CmdResult<Option<PrInfo>> {
    blocking(move || {
        let path = project(&path)?;
        Ok(match number {
            Some(n) => Some(import::pr_status(&path, n)?),
            None => import::find_setup_pr(&path)?,
        })
    })
    .await
}

/// Squash-merge GitPilot's setup PR (engine refuses unless checks are green; the
/// `merge_pr` confirmation is always asked).
#[tauri::command]
pub async fn pr_merge(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    number: u64,
) -> CmdResult<PrInfo> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, import::merge(&ui, &path, number))
    })
    .await
}

// ------------------------------------------------------------------ managed workflow

/// `pipeline validate` state (managed / hand edited) or `None` without gitpilot.toml.
#[tauri::command]
pub async fn pipeline_state(path: String) -> CmdResult<Option<ValidateReport>> {
    blocking(move || {
        let path = project(&path)?;
        if !gitpilot_core::config::pipeline_file(&path).exists()
            || !gitpilot_core::pipeline::workflow_path(&path).exists()
        {
            return Ok(None);
        }
        let ui = gitpilot_core::RecordingUi::default();
        Ok(Some(gitpilot_core::pipeline::validate(&ui, &path)?))
    })
    .await
}

#[tauri::command]
pub async fn pipeline_resync(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<ManagedResult> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, gitpilot_core::pipeline::resync(&ui, &path))
    })
    .await
}

#[tauri::command]
pub async fn pipeline_eject(path: String) -> CmdResult<ManagedResult> {
    blocking(move || {
        let path = project(&path)?;
        Ok(gitpilot_core::pipeline::eject(&path)?)
    })
    .await
}

// ------------------------------------------------------------------ servers + environments

fn server_store() -> CmdResult<gitpilot_core::servers::Store> {
    Ok(gitpilot_core::servers::Store::default_location()?)
}

#[tauri::command]
pub async fn servers_list() -> CmdResult<Vec<gitpilot_core::servers::ServerEntry>> {
    blocking(|| Ok(server_store()?.list()?)).await
}

/// Add (or replace) a connected server. Values are validated by the engine.
#[tauri::command]
pub async fn server_add(
    name: String,
    server: gitpilot_core::servers::Server,
    replace: bool,
) -> CmdResult<gitpilot_core::servers::ServerEntry> {
    blocking(move || {
        server_store()?
            .add(name.trim(), server, replace)
            .map_err(invalid)
    })
    .await
}

#[tauri::command]
pub async fn server_remove(name: String) -> CmdResult<()> {
    blocking(move || server_store()?.remove(&name).map_err(invalid)).await
}

/// Test connection (SSH key login, Docker, Compose, curl, sudo, deploy folder).
#[tauri::command]
pub async fn server_test(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    name: String,
) -> CmdResult<gitpilot_core::servers::ServerCheck> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let server = server_store()?.get(&name).map_err(invalid)?;
        let _guard = state.begin(&format!("server:{name}"))?;
        finish(&ui, gitpilot_core::servers::check(&ui, &name, &server))
    })
    .await
}

#[tauri::command]
pub async fn env_list(path: String) -> CmdResult<Vec<gitpilot_core::config::EnvironmentConfig>> {
    blocking(move || {
        let path = project(&path)?;
        if !gitpilot_core::config::pipeline_file(&path).exists() {
            return Ok(vec![]);
        }
        Ok(gitpilot_core::deploy::list_environments(&path)?)
    })
    .await
}

/// Connect the project to a server as an environment (runner install or deploy key,
/// GitHub environment, workflow regeneration).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn env_add(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    name: String,
    server: String,
    auto_deploy: bool,
    approval: bool,
    health_url: Option<String>,
    branch: Option<String>,
) -> CmdResult<gitpilot_core::deploy::EnvironmentResult> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let spec = server_store()?.get(&server).map_err(invalid)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(
            &ui,
            gitpilot_core::deploy::add_environment(
                &ui,
                &path,
                &gitpilot_core::deploy::AddEnvironment {
                    name: name.trim().to_owned(),
                    server_name: server,
                    server: spec,
                    auto_deploy,
                    approval,
                    health_url: health_url.filter(|u| !u.trim().is_empty()),
                    branch: branch.filter(|b| !b.trim().is_empty()),
                },
            ),
        )
    })
    .await
}

#[tauri::command]
pub async fn env_remove(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    name: String,
) -> CmdResult<String> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(
            &ui,
            gitpilot_core::deploy::remove_environment(&ui, &path, &name),
        )
        .map(|p| p.display().to_string())
    })
    .await
}

/// Dispatch a deploy (always confirmed in the modal; red for production-like names).
#[tauri::command]
pub async fn deploy_env(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    name: String,
) -> CmdResult<gitpilot_core::deploy::DeployDispatch> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, gitpilot_core::deploy::deploy(&ui, &path, &name))
    })
    .await
}

// ------------------------------------------------------------------ branches + PRs

use gitpilot_core::branches;
use gitpilot_core::{ci_failures, local_deploy, untrack};

/// "Remove from GitPilot": registered projects are forgotten, workspace folders hidden.
/// The folder and its files are never touched.
#[tauri::command]
pub async fn project_remove(path: String) -> CmdResult<String> {
    blocking(move || {
        let path = project(&path)?;
        project::remove_from_list(&path).map_err(invalid)
    })
    .await
}

#[tauri::command]
pub async fn branches_list(path: String) -> CmdResult<branches::BranchList> {
    blocking(move || {
        let path = project(&path)?;
        Ok(branches::list(&path)?)
    })
    .await
}

/// Fetch from origin, then list (fresh GitHub state).
#[tauri::command]
pub async fn branches_fetch(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<branches::BranchList> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(
            &ui,
            branches::fetch(&ui, &path).and_then(|()| branches::list(&path)),
        )
    })
    .await
}

#[tauri::command]
pub async fn branch_create(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    name: String,
    from: Option<String>,
    push: bool,
) -> CmdResult<branches::BranchInfo> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    branches::valid_branch_name(name.trim()).map_err(invalid)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        let from = from.filter(|f| !f.trim().is_empty());
        finish(
            &ui,
            branches::create(&ui, &path, name.trim(), from.as_deref(), push),
        )
    })
    .await
}

#[tauri::command]
pub async fn branch_switch(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    name: String,
) -> CmdResult<()> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    branches::valid_branch_name(&name).map_err(invalid)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::switch(&ui, &path, &name))
    })
    .await
}

#[tauri::command]
pub async fn branch_push(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<String> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::push_branch(&ui, &path)).map(|p| p.branch)
    })
    .await
}

#[tauri::command]
pub async fn develop_setup(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<branches::DevelopSetup> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::setup_develop(&ui, &path))
    })
    .await
}

#[tauri::command]
pub async fn prs_list(path: String) -> CmdResult<Vec<PrInfo>> {
    blocking(move || {
        let path = project(&path)?;
        Ok(branches::list_prs(&path)?)
    })
    .await
}

#[tauri::command]
pub async fn pr_open(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    base: String,
    title: Option<String>,
    head: Option<String>,
) -> CmdResult<PrInfo> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    branches::valid_branch_name(&base).map_err(invalid)?;
    let head = head.filter(|h| !h.trim().is_empty());
    if let Some(h) = &head {
        branches::valid_branch_name(h).map_err(invalid)?;
    }
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(
            &ui,
            branches::open_pr(&ui, &path, &base, title.as_deref(), head.as_deref()),
        )
    })
    .await
}

/// Merge any PR of the project when its checks are green (always asks).
#[tauri::command]
pub async fn pr_merge_branch(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    number: u64,
) -> CmdResult<branches::MergeOutcome> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::merge_pr(&ui, &path, number))
    })
    .await
}

// ------------------------------------------------------------------ open

#[tauri::command]
pub async fn open_editor(
    path: String,
    file: Option<String>,
    line: Option<u32>,
    editor: Option<EditorKind>,
) -> CmdResult<()> {
    blocking(move || {
        let path = project(&path)?;
        let file = paths::validate_file_arg(file.as_deref()).map_err(invalid)?;
        let chosen = editor::find(editor)?;
        editor::open(&chosen, &path, file.as_deref(), line).map_err(invalid)
    })
    .await
}

#[tauri::command]
pub async fn open_folder(path: String) -> CmdResult<()> {
    blocking(move || {
        let path = project(&path)?;
        Ok(editor::open_folder(&path)?)
    })
    .await
}

/// Hosts the app may open in the browser: GitHub (repositories, Actions runs,
/// advisories), GitHub's docs (history clean-up guide) and Semgrep's rule pages.
pub const OPENABLE_HOSTS: [&str; 3] = ["github.com", "docs.github.com", "semgrep.dev"];

/// Only `https://` URLs on [`OPENABLE_HOSTS`].
pub fn valid_github_url(url: &str) -> CmdResult<&str> {
    editor::validate_url(url).map_err(invalid)?;
    let host = editor::url_host(url);
    if !host.as_deref().is_some_and(|h| OPENABLE_HOSTS.contains(&h)) {
        return Err(CommandError::new(
            "invalid",
            "Only github.com, docs.github.com and semgrep.dev links can be opened.",
        ));
    }
    Ok(url)
}

#[tauri::command]
pub async fn open_url(url: String) -> CmdResult<()> {
    valid_github_url(&url)?;
    blocking(move || Ok(editor::open_url(&url)?)).await
}

/// Stop a running operation (kills its child process; an open confirmation = "no").
#[tauri::command]
pub fn cancel_op(state: State<'_, AppState>, op_id: String) -> bool {
    state.cancels.cancel(&op_id)
}

#[tauri::command]
pub fn confirm_answer(state: State<'_, AppState>, id: u64, accepted: bool) -> bool {
    state.confirmations.answer(id, accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_engine_errors_keep_their_kind_and_details() {
        let blocked: anyhow::Error = SecretsBlocked::new(vec![], false).into();
        let e = CommandError::from(blocked.context("push failed"));
        assert_eq!(e.kind, "secrets_blocked");
        assert_eq!(e.details.as_ref().unwrap()["in_history"], false);
        assert!(e.message.starts_with("push failed: 0 secret(s)"));
        assert_eq!(
            CommandError::from(anyhow::Error::from(Cancelled)).kind,
            "cancelled"
        );
        assert_eq!(CommandError::from(anyhow::anyhow!("boom")).kind, "error");
        let json = serde_json::to_value(CommandError::from(anyhow::anyhow!("boom"))).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "error", "message": "boom"})
        );
    }

    #[test]
    fn one_operation_per_project() {
        let state = AppState::default();
        let guard = state.begin("/p").unwrap();
        assert_eq!(state.begin("/p").err().unwrap().kind, "busy");
        let other = state.begin("/q").unwrap();
        drop(guard);
        assert!(state.begin("/p").is_ok());
        drop(other);
    }

    #[test]
    fn input_validation() {
        assert!(valid_op_id("7f0c-11aa").is_ok());
        assert!(valid_op_id("").is_err());
        assert!(valid_op_id("a b").is_err());
        assert!(valid_user("murshidl").is_ok());
        assert!(valid_user("--hostname").is_err());
        assert!(valid_user("a;b").is_err());
        assert_eq!(valid_message("  fix  ").unwrap(), "fix");
        assert!(valid_message("   ").is_err());
        assert!(valid_github_url("https://github.com/o/r/actions/runs/1").is_ok());
        assert!(valid_github_url("https://evil.example/github.com").is_err());
        assert!(valid_github_url("https://github.com.evil.example/").is_err());
        assert!(valid_github_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn phase4_errors_inputs_and_labels() {
        let missing: anyhow::Error = MissingScope {
            scope: "workflow".into(),
            account: "murshidl".into(),
        }
        .into();
        let e = CommandError::from(missing);
        assert_eq!(e.kind, "missing_scope");
        assert_eq!(e.details.as_ref().unwrap()["scope"], "workflow");
        let blocked: anyhow::Error = ImportBlocked { failed: vec![] }.into();
        assert_eq!(CommandError::from(blocked).kind, "import_blocked");
        assert!(valid_repo("murshidl/app").is_ok());
        assert!(valid_repo("murshidl/app/extra").is_err());
        assert!(valid_repo("--upload-pack=x/y").is_err());
        assert!(valid_repo("a b/c").is_err());
        assert!(valid_repo("noslash").is_err());
        assert_eq!(display_group("private"), "Private");
        assert_eq!(display_group("public"), "Public");
        assert_eq!(display_group("registered"), "registered");
        let r = row("private/demo".into(), PathBuf::from("/x/demo"), None);
        assert_eq!(
            (r.group.as_str(), r.label.as_str()),
            ("Private", "Private/demo")
        );
        let r = row("registered/app".into(), PathBuf::from("/x/app"), None);
        assert_eq!(r.label, "registered/app");
    }

    #[test]
    fn v051_inputs_hosts_and_capabilities() {
        // Hint links: GitHub, its docs and Semgrep rule pages only.
        assert!(valid_github_url("https://docs.github.com/en/authentication").is_ok());
        assert!(valid_github_url("https://semgrep.dev/r/javascript.x").is_ok());
        assert!(valid_github_url("https://github.com/advisories?query=CVE-2026-1").is_ok());
        assert!(valid_github_url("https://semgrep.dev.evil.example/").is_err());
        assert!(valid_github_url("http://semgrep.dev/r/x").is_err());
        assert!(valid_github_url("https://user@semgrep.dev/").is_err());
        // Stop tracking: repository-relative paths only, 1..=50.
        assert_eq!(
            valid_items(&["node_modules/".into()]).unwrap(),
            vec!["node_modules"]
        );
        assert!(valid_items(&[]).is_err());
        assert!(valid_items(&["../etc".into()]).is_err());
        assert!(valid_items(&["--force".into()]).is_err());
        assert!(valid_items(&vec!["a".to_owned(); 51]).is_err());
        // Every new command is granted and nothing else (no shell/fs/http/opener).
        let caps: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/main.json")).unwrap();
        let perms: Vec<&str> = caps["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p.as_str().unwrap())
            .collect();
        for cmd in [
            "run-failure",
            "untrack-apply",
            "branch-update",
            "branch-continue",
            "branch-abort",
            "branch-force-push",
            "branch-delete-local",
            "local-up",
            "local-down",
            "import-fix-line-endings",
        ] {
            assert!(perms.contains(&format!("allow-{cmd}").as_str()), "{cmd}");
        }
        assert!(
            perms.iter().all(|p| p.starts_with("allow-")
                || p.starts_with("core:event:")
                || *p == "dialog:allow-open"),
            "{perms:?}"
        );
        assert_eq!(perms.len(), 50 + 17 + 3);
    }

    #[test]
    fn parses_accounts_and_short_status() {
        let text = "github.com\n  ✓ Logged in to github.com account murshidl (keyring)\n  - Active account: true\n\n  ✓ Logged in to github.com account comstar-bot (keyring)\n  - Active account: false\n";
        assert_eq!(parse_accounts(text), vec!["murshidl", "comstar-bot"]);
        let changes = parse_short_status(" M README.md\n?? creds.py\nR  a -> b\n");
        assert_eq!(changes.len(), 3);
        assert_eq!(changes[0].status, " M");
        assert_eq!(changes[0].file, "README.md");
        assert_eq!(changes[1].status, "??");
    }
}

// ------------------------------------------------------------------ v0.5.1: CI failures

/// Failed job/step, last log lines, file:line references and hints of a run (latest
/// failed run when `run_id` is missing). Read-only.
#[tauri::command]
pub async fn run_failure(path: String, run_id: Option<u64>) -> CmdResult<ci_failures::RunFailure> {
    blocking(move || {
        let path = project(&path)?;
        Ok(ci_failures::failure_details(&path, run_id)?)
    })
    .await
}

// ------------------------------------------------------------------ v0.5.1: stop tracking

fn valid_items(items: &[String]) -> CmdResult<Vec<String>> {
    if items.is_empty() || items.len() > 50 {
        return Err(CommandError::new("invalid", "Choose 1 to 50 paths."));
    }
    items
        .iter()
        .map(|i| untrack::valid_item(i).map_err(invalid))
        .collect()
}

#[tauri::command]
pub async fn untrack_suggestions(path: String) -> CmdResult<Vec<untrack::Suggestion>> {
    blocking(move || {
        let path = project(&path)?;
        Ok(untrack::suggestions(&path)?)
    })
    .await
}

#[tauri::command]
pub async fn untrack_search(path: String, query: String) -> CmdResult<Vec<String>> {
    if query.len() > 200 || query.contains('\0') {
        return Err(CommandError::new("invalid", "Invalid search"));
    }
    blocking(move || {
        let path = project(&path)?;
        Ok(untrack::search(&path, &query, 50)?)
    })
    .await
}

#[tauri::command]
pub async fn untrack_plan(path: String, items: Vec<String>) -> CmdResult<untrack::Plan> {
    let items = valid_items(&items)?;
    blocking(move || {
        let path = project(&path)?;
        untrack::plan(&path, &items).map_err(invalid)
    })
    .await
}

/// Untrack + .gitignore + commit through the staged gate (always confirmed in the modal).
#[tauri::command]
pub async fn untrack_apply(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    items: Vec<String>,
    message: String,
) -> CmdResult<untrack::Outcome> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    let items = valid_items(&items)?;
    let message = valid_message(&message)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(
            &ui,
            untrack::stop_tracking(&ui, &path, &items, &message, false),
        )
    })
    .await
}

// ------------------------------------------------------------------ v0.5.1: update from base

#[derive(Debug, Serialize)]
pub struct UpdateInfo {
    pub in_progress: Option<branches::InProgress>,
    pub rebase: Option<branches::RebaseCheck>,
}

/// Merge/rebase state + whether the current branch may be rebased onto `base`.
#[tauri::command]
pub async fn update_info(path: String, base: Option<String>) -> CmdResult<UpdateInfo> {
    blocking(move || {
        let path = project(&path)?;
        let rebase = match (
            git::current_branch(&path).ok(),
            base.filter(|b| !b.is_empty()),
        ) {
            (Some(current), Some(base)) => {
                branches::valid_branch_name(&base).map_err(invalid)?;
                Some(branches::rebase_check(&path, &current, &base))
            }
            _ => None,
        };
        Ok(UpdateInfo {
            in_progress: branches::in_progress(&path),
            rebase,
        })
    })
    .await
}

#[tauri::command]
pub async fn branch_update(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    base: String,
    mode: branches::UpdateMode,
) -> CmdResult<branches::UpdateOutcome> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    branches::valid_branch_name(&base).map_err(invalid)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::update_from(&ui, &path, &base, mode))
    })
    .await
}

#[tauri::command]
pub async fn branch_continue(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<branches::UpdateOutcome> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::continue_update(&ui, &path))
    })
    .await
}

#[tauri::command]
pub async fn branch_abort(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<branches::UpdateMode> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::abort_update(&ui, &path))
    })
    .await
}

#[tauri::command]
pub async fn branch_force_push(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<String> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::force_push_rebased(&ui, &path)).map(|p| p.branch)
    })
    .await
}

#[tauri::command]
pub async fn branch_delete_local(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    name: String,
) -> CmdResult<()> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    branches::valid_branch_name(&name).map_err(invalid)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, branches::delete_local(&ui, &path, &name))
    })
    .await
}

// ------------------------------------------------------------------ v0.5.1: Deploy to This PC

#[tauri::command]
pub async fn local_plan(path: String) -> CmdResult<local_deploy::LocalPlan> {
    blocking(move || {
        let path = project(&path)?;
        Ok(local_deploy::plan(&path)?)
    })
    .await
}

/// Build + run with Docker Compose (always confirmed in the modal).
#[tauri::command]
pub async fn local_up(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
    postgres: bool,
    write_files: bool,
    port: Option<u16>,
) -> CmdResult<local_deploy::LocalResult> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(
            &ui,
            local_deploy::up(
                &ui,
                &path,
                &local_deploy::UpRequest {
                    postgres,
                    write_files,
                    port,
                    yes: false,
                },
            ),
        )
    })
    .await
}

#[tauri::command]
pub async fn local_status(path: String) -> CmdResult<local_deploy::LocalStatus> {
    blocking(move || {
        let path = project(&path)?;
        Ok(local_deploy::status(&path)?)
    })
    .await
}

#[tauri::command]
pub async fn local_logs(path: String, tail: Option<u32>) -> CmdResult<Vec<String>> {
    blocking(move || {
        let path = project(&path)?;
        Ok(local_deploy::logs(&path, tail.unwrap_or(200))?)
    })
    .await
}

#[tauri::command]
pub async fn local_down(
    app: AppHandle,
    state: State<'_, AppState>,
    op_id: String,
    path: String,
) -> CmdResult<()> {
    let state = state.inner().clone();
    let ui = state.ui(&app, &op_id)?;
    blocking(move || {
        let path = project(&path)?;
        let _guard = state.begin(&path_key(&path))?;
        finish(&ui, local_deploy::down(&ui, &path))
    })
    .await
}

/// Append `* text=auto eol=lf` to .gitattributes (line-ending-only changes).
#[tauri::command]
pub async fn import_fix_line_endings(path: String) -> CmdResult<Option<String>> {
    blocking(move || {
        let path = project(&path)?;
        Ok(import::add_gitattributes(&path)?)
    })
    .await
}
