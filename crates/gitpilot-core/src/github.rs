use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::Value;

use crate::auth;
use crate::config;
use crate::types::Visibility;
use crate::ui::{ChildPurpose, ConfirmKind, Event, StepKind, Ui};
use crate::{git, process, project, util};

fn validate_repo(repo: &str) -> Result<()> {
    let parts: Vec<&str> = repo.split('/').collect();
    if parts.len() != 2 {
        bail!("Repository must be OWNER/NAME, for example murshidl/my-project");
    }
    for part in parts {
        util::valid_name(part)?;
    }
    Ok(())
}

fn normalize_remote(url: &str) -> String {
    url.trim()
        .trim_end_matches('/')
        .trim_end_matches(".git")
        .replace("git@github.com:", "https://github.com/")
        .replace("ssh://git@github.com/", "https://github.com/")
        .to_ascii_lowercase()
}

type RepoCache = std::collections::HashMap<std::path::PathBuf, (String, String)>;
static REPO_CACHE: std::sync::Mutex<Option<RepoCache>> = std::sync::Mutex::new(None);

fn repo_cache() -> std::sync::MutexGuard<'static, Option<RepoCache>> {
    REPO_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Drop cached OWNER/NAME lookups (with the account cache, see `auth::enable_session_cache`).
pub fn clear_repo_cache() {
    *repo_cache() = None;
}

/// OWNER/NAME of the project's GitHub repository. With the app's session cache on, the
/// answer is reused while origin's URL is unchanged (one `gh` call less per CI badge).
pub fn repo_from_cwd(path: &Path) -> Result<String> {
    git::require_repo(path)?;
    let origin = git::origin_config_url(path).unwrap_or_default();
    if auth::session_cache_enabled()
        && let Some((cached_origin, repo)) = repo_cache().as_ref().and_then(|c| c.get(path))
        && *cached_origin == origin
    {
        return Ok(repo.clone());
    }
    let repo = repo_from_gh(path)?;
    if auth::session_cache_enabled() {
        repo_cache()
            .get_or_insert_with(Default::default)
            .insert(path.to_path_buf(), (origin, repo.clone()));
    }
    Ok(repo)
}

fn repo_from_gh(path: &Path) -> Result<String> {
    let text = process::capture(
        "gh",
        &[
            "repo",
            "view",
            "--json",
            "nameWithOwner",
            "--jq",
            ".nameWithOwner",
        ],
        Some(path),
    )?;
    validate_repo(&text)?;
    Ok(text)
}

/// Result of `gitpilot publish`.
#[derive(Debug, Clone, Serialize)]
pub struct PublishResult {
    pub repository: String,
    pub url: String,
    pub visibility: Visibility,
    pub history_scanned: bool,
}

pub fn publish(
    ui: &dyn Ui,
    path: &Path,
    name: Option<&str>,
    selected: Option<Visibility>,
    yes: bool,
) -> Result<PublishResult> {
    let account = auth::require()?;
    let path = util::project_path(Some(path.to_path_buf()))?;
    let app = config::load()?;
    let visibility = selected.unwrap_or_else(|| project::infer_visibility(&path, &app));
    let name = name
        .map(str::to_owned)
        .or_else(|| path.file_name().map(|s| s.to_string_lossy().into_owned()))
        .context("No repository name could be inferred")?;
    util::valid_name(&name)?;
    let repo = format!("{account}/{name}");
    ui.event(Event::PublishPlan {
        account: account.clone(),
        repository: repo.clone(),
        source: path.clone(),
        visibility,
    });
    // Fail fast, before touching the local repository, if the name is already taken.
    let exists = process::succeeded("gh", &["repo", "view", &repo, "--json", "name"], None)?;
    if exists {
        bail!(
            "GitHub repository {repo} already exists. Use 'gitpilot repo link {repo}' and 'gitpilot sync'."
        );
    }
    if visibility == Visibility::Public {
        // Public publication always needs a separate deliberate confirmation.
        util::ask(
            ui,
            ConfirmKind::PublicRepository,
            "This repository will be PUBLIC on GitHub. Continue?",
            false,
        )?;
    }
    git::check_ready_for_publish(ui, &path)?;
    // Fail before committing anything if workflows would be pushed without the scope.
    git::ensure_workflow_scope_if_needed(&path)?;
    // Stage, review, secret-scan and commit locally; one confirmation covers create + push.
    git::publish_push(ui, &path, yes)?;
    let source = path.to_string_lossy().into_owned();
    let flag = if visibility == Visibility::Public {
        "--public"
    } else {
        "--private"
    };
    let label = format!("gh repo create {repo}");
    ui.event(Event::StepStarted {
        kind: StepKind::CreateRepository,
        label: label.clone(),
    });
    let created = process::interactive(
        ui,
        ChildPurpose::GitHub,
        "gh",
        &[
            "repo", "create", &repo, flag, "--source", &source, "--remote", "origin",
        ],
        None,
    );
    ui.event(Event::StepFinished {
        kind: StepKind::CreateRepository,
        label,
        ok: created.is_ok(),
    });
    created?;
    let pushed = git::push_new_repository(ui, &path)?;
    Ok(PublishResult {
        url: format!("https://github.com/{repo}"),
        repository: repo,
        visibility,
        history_scanned: pushed.history_scanned,
    })
}

/// Result of `gitpilot repo link`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LinkOutcome {
    /// origin already points at this repository; nothing changed.
    AlreadyLinked {
        origin: String,
    },
    Added {
        repository: String,
        remote: String,
    },
}

pub fn link(ui: &dyn Ui, repo: &str, path: &Path) -> Result<LinkOutcome> {
    auth::require()?;
    validate_repo(repo)?;
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    let response = process::capture(
        "gh",
        &[
            "repo",
            "view",
            repo,
            "--json",
            "nameWithOwner,isPrivate,url",
        ],
        None,
    )?;
    let value: Value = serde_json::from_str(&response)?;
    let canonical_name = value["nameWithOwner"]
        .as_str()
        .context("Missing repository name")?;
    let url = value["url"].as_str().context("Missing repository URL")?;
    let visibility = if value["isPrivate"].as_bool() == Some(true) {
        "PRIVATE"
    } else {
        "PUBLIC"
    };
    ui.event(Event::Info {
        message: format!("Linking to {canonical_name} [{visibility}]"),
    });
    let remote = format!("{url}.git");
    if let Some(existing) = git::origin(&path)? {
        if normalize_remote(&existing) == normalize_remote(url) {
            return Ok(LinkOutcome::AlreadyLinked { origin: existing });
        }
        bail!(
            "An origin remote already exists: {existing}. GitPilot will not replace it automatically."
        );
    }
    util::ask(
        ui,
        ConfirmKind::LinkOrigin,
        "Add this origin? Existing local/remote history will NOT be merged automatically.",
        false,
    )?;
    process::interactive(
        ui,
        ChildPurpose::Git,
        "git",
        &["remote", "add", "origin", &remote],
        Some(&path),
    )?;
    Ok(LinkOutcome::Added {
        repository: canonical_name.to_owned(),
        remote,
    })
}

/// Repository list as shown by `gh` (tab separated: visibility, name, url).
pub fn list(ui: &dyn Ui, owner: Option<&str>) -> Result<()> {
    let account = auth::require()?;
    let owner = owner.unwrap_or(&account);
    util::valid_name(owner)?;
    process::interactive(
        ui,
        ChildPurpose::GitHub,
        "gh",
        &[
            "repo",
            "list",
            owner,
            "--limit",
            "100",
            "--json",
            "name,visibility,url",
            "--jq",
            ".[] | [.visibility, .name, .url] | @tsv",
        ],
        None,
    )
}

/// One repository of [`repositories`].
#[derive(Debug, Clone, Serialize)]
pub struct RepoSummary {
    pub name: String,
    pub visibility: String,
    pub url: String,
}

/// Typed repository list (for front ends that render it themselves).
pub fn repositories(owner: Option<&str>) -> Result<Vec<RepoSummary>> {
    let account = auth::require()?;
    let owner = owner.unwrap_or(&account);
    util::valid_name(owner)?;
    let text = process::capture(
        "gh",
        &[
            "repo",
            "list",
            owner,
            "--limit",
            "100",
            "--json",
            "name,visibility,url",
        ],
        None,
    )?;
    let value: Value = serde_json::from_str(&text).context("Invalid gh repo list JSON")?;
    Ok(value
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| RepoSummary {
            name: r["name"].as_str().unwrap_or_default().to_owned(),
            visibility: r["visibility"].as_str().unwrap_or_default().to_owned(),
            url: r["url"].as_str().unwrap_or_default().to_owned(),
        })
        .collect())
}

/// Remote repository info as shown by `gh` (`gitpilot repo info`).
pub fn info(ui: &dyn Ui, path: &Path) -> Result<()> {
    auth::require()?;
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    process::interactive(
        ui,
        ChildPurpose::GitHub,
        "gh",
        &[
            "repo",
            "view",
            "--json",
            "nameWithOwner,isPrivate,defaultBranchRef,url",
            "--jq",
            "{name: .nameWithOwner, private: .isPrivate, defaultBranch: .defaultBranchRef.name, url: .url}",
        ],
        Some(&path),
    )
}

/// Typed remote repository info.
#[derive(Debug, Clone, Serialize)]
pub struct RepoInfo {
    pub name: String,
    pub private: bool,
    pub default_branch: String,
    pub url: String,
}

pub fn repo_info(path: &Path) -> Result<RepoInfo> {
    auth::require()?;
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    let text = process::capture(
        "gh",
        &[
            "repo",
            "view",
            "--json",
            "nameWithOwner,isPrivate,defaultBranchRef,url",
        ],
        Some(&path),
    )?;
    parse_repo_info(&text)
}

fn parse_repo_info(json: &str) -> Result<RepoInfo> {
    let value: Value = serde_json::from_str(json).context("Invalid gh repo view JSON")?;
    Ok(RepoInfo {
        name: value["nameWithOwner"]
            .as_str()
            .context("Missing repository name")?
            .to_owned(),
        private: value["isPrivate"].as_bool().unwrap_or(true),
        default_branch: value["defaultBranchRef"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        url: value["url"].as_str().unwrap_or_default().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalizes_git_url_formats() {
        assert_eq!(
            normalize_remote("git@github.com:USER/repo.git"),
            "https://github.com/user/repo"
        );
        assert_eq!(
            normalize_remote("https://github.com/USER/repo.git"),
            "https://github.com/user/repo"
        );
    }

    #[test]
    fn parses_repo_info() {
        let info = parse_repo_info(
            r#"{"nameWithOwner":"o/r","isPrivate":true,"defaultBranchRef":{"name":"main"},"url":"https://github.com/o/r"}"#,
        )
        .unwrap();
        assert_eq!(info.name, "o/r");
        assert!(info.private);
        assert_eq!(info.default_branch, "main");
    }
}
