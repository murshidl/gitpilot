//! Branches, pull requests and releases.
//!
//! Model (GitPilot's default for projects with UAT + production):
//! `feature/*` -> PR into `develop` (squash, branch deleted) -> deploy UAT after you
//! confirm; `develop` -> release PR into `main` (merge commit, so develop and main never
//! diverge) -> deploy production after you confirm (+ GitHub approval).
//!
//! Branches are created on this PC and pushed to `origin` (the GitHub copy) through the
//! usual history secret gate. Pull requests and merges happen on GitHub; GitPilot merges
//! only when every check is green, always asks first, never force-pushes and never
//! deletes `main` / `develop` or a branch that is not merged.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::import::{self, ChecksState, PrInfo};
use crate::ui::{ChildPurpose, ConfirmKind, Event, StepKind, Ui, UiExt};
use crate::{auth, config, git, github, process, util};

/// The long-lived integration branch GitPilot sets up.
pub const DEVELOP: &str = "develop";

/// Branch names GitPilot accepts: git-valid and shell/URL-safe
/// (`feature/login`, `fix/12-crash`, `release-1.2`).
pub fn valid_branch_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 100
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
        && !name.contains("..")
        && !name.contains("//")
        && !name.ends_with('/')
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && !name.contains("/.")
        && name != "HEAD";
    if !ok {
        bail!(
            "Invalid branch name '{name}': use letters, digits, '/', '.', '_' or '-' (e.g. feature/login)."
        );
    }
    Ok(())
}

fn git_out(path: &Path, args: &[&str]) -> Result<String> {
    process::capture("git", args, Some(path))
}

fn git_ok(path: &Path, args: &[&str]) -> bool {
    process::succeeded("git", args, Some(path)).unwrap_or(false)
}

fn git_visible(ui: &dyn Ui, path: &Path, args: &[&str]) -> Result<()> {
    process::interactive(ui, ChildPurpose::Git, "git", args, Some(path))
}

fn local_exists(path: &Path, name: &str) -> bool {
    git_ok(
        path,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )
}

fn remote_exists(path: &Path, name: &str) -> bool {
    git_ok(
        path,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/remotes/origin/{name}"),
        ],
    )
}

/// The project's default branch: gitpilot.toml, else origin/HEAD, else "main".
pub fn default_branch(path: &Path) -> String {
    config::read_pipeline(path)
        .ok()
        .map(|c| c.default_branch)
        .filter(|b| !b.is_empty())
        .or_else(|| git::origin_default_branch(path))
        .unwrap_or_else(|| "main".to_owned())
}

/// Branches GitPilot never deletes.
pub fn is_protected(name: &str, default: &str) -> bool {
    name == default || name == DEVELOP || name == "main" || name == "master"
}

/// One branch for front ends.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BranchInfo {
    pub name: String,
    /// Exists on this PC.
    pub local: bool,
    /// Exists on GitHub (`origin/<name>`, as of the last fetch).
    pub remote: bool,
    pub current: bool,
    /// Commits not on GitHub yet / on GitHub but not here.
    pub ahead: u32,
    pub behind: u32,
    pub last_commit: String,
    pub protected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BranchList {
    pub current: Option<String>,
    pub default_branch: String,
    pub has_develop: bool,
    pub branches: Vec<BranchInfo>,
    /// Uncommitted changes (`git status --short`), which switching carries along.
    pub dirty: Vec<String>,
}

/// Local + remote branches (no network; use [`fetch`] first for fresh remote state).
pub fn list(path: &Path) -> Result<BranchList> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    let current = git::current_branch(&path).ok();
    let default = default_branch(&path);
    let mut names: Vec<String> = Vec::new();
    let locals = git_out(
        &path,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )?;
    let remotes = git_out(
        &path,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/remotes/origin",
        ],
    )?;
    for n in locals.lines() {
        names.push(n.to_owned());
    }
    for r in remotes.lines() {
        if let Some(n) = r.strip_prefix("origin/")
            && n != "HEAD"
            && !n.is_empty()
            && !names.iter().any(|x| x == n)
        {
            names.push(n.to_owned());
        }
    }
    let mut branches: Vec<BranchInfo> = names
        .into_iter()
        .map(|name| {
            let local = local_exists(&path, &name);
            let remote = remote_exists(&path, &name);
            let (ahead, behind) = if local && remote {
                let range = format!("refs/heads/{name}...refs/remotes/origin/{name}");
                git_out(&path, &["rev-list", "--left-right", "--count", &range])
                    .ok()
                    .and_then(|t| {
                        let mut it = t.split_whitespace().map(|n| n.parse::<u32>().ok());
                        Some((it.next()??, it.next()??))
                    })
                    .unwrap_or((0, 0))
            } else if local {
                let count = git_out(
                    &path,
                    &["rev-list", "--count", &format!("refs/heads/{name}")],
                )
                .ok()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
                (count, 0)
            } else {
                (0, 0)
            };
            let reference = if local {
                format!("refs/heads/{name}")
            } else {
                format!("refs/remotes/origin/{name}")
            };
            let last_commit = git_out(&path, &["log", "-1", "--format=%h %s (%cr)", &reference])
                .unwrap_or_default();
            BranchInfo {
                current: current.as_deref() == Some(name.as_str()),
                protected: is_protected(&name, &default),
                name,
                local,
                remote,
                ahead,
                behind,
                last_commit,
            }
        })
        .collect();
    // default, develop, then the rest alphabetically
    branches.sort_by_key(|b| (b.name != default, b.name != DEVELOP, b.name.clone()));
    Ok(BranchList {
        has_develop: branches.iter().any(|b| b.name == DEVELOP),
        current,
        default_branch: default,
        branches,
        dirty: git::dirty_files(&path).unwrap_or_default(),
    })
}

/// `git fetch --prune origin` (visible step).
pub fn fetch(ui: &dyn Ui, path: &Path) -> Result<()> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    ui.step_started(StepKind::Fetch, "git fetch --prune origin");
    let r = git_visible(ui, &path, &["fetch", "--prune", "origin"]);
    ui.step_finished(StepKind::Fetch, "git fetch --prune origin", r.is_ok());
    r
}

/// Create `name` from `from` (default: the current branch; a branch that only exists on
/// GitHub is used as `origin/<from>`), switch to it, and optionally push it.
pub fn create(
    ui: &dyn Ui,
    path: &Path,
    name: &str,
    from: Option<&str>,
    push: bool,
) -> Result<BranchInfo> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    valid_branch_name(name)?;
    if local_exists(&path, name) || remote_exists(&path, name) {
        bail!("Branch {name} already exists. Switch to it instead.");
    }
    let base = match from {
        Some(b) => {
            valid_branch_name(b)?;
            if local_exists(&path, b) {
                b.to_owned()
            } else if remote_exists(&path, b) {
                format!("origin/{b}")
            } else {
                bail!("Base branch {b} not found (fetch first?)");
            }
        }
        None => "HEAD".to_owned(),
    };
    let label = format!("git switch -c {name} {base}");
    ui.step_started(StepKind::Branch, &label);
    let r = git_visible(ui, &path, &["switch", "--no-track", "-c", name, &base]);
    ui.step_finished(StepKind::Branch, &label, r.is_ok());
    r?;
    if push {
        push_branch(ui, &path)?;
    }
    list(&path)?
        .branches
        .into_iter()
        .find(|b| b.name == name)
        .context("Branch not found after creation")
}

/// Switch to `name` (a branch only on GitHub is checked out tracking origin/<name>).
/// Uncommitted changes move along; git refuses if they would be overwritten.
pub fn switch(ui: &dyn Ui, path: &Path, name: &str) -> Result<()> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    valid_branch_name(name)?;
    let remote_ref = format!("origin/{name}");
    let args: Vec<&str> = if local_exists(&path, name) {
        vec!["switch", name]
    } else if remote_exists(&path, name) {
        vec!["switch", "--track", "-c", name, &remote_ref]
    } else {
        bail!("No branch {name} here or on GitHub (fetch first?)");
    };
    let label = format!("git switch {name}");
    ui.step_started(StepKind::Branch, &label);
    let r = git_visible(ui, &path, &args).with_context(|| {
        format!("Could not switch to {name}: commit or stash your changes first if git refused")
    });
    ui.step_finished(StepKind::Branch, &label, r.is_ok());
    r
}

/// Push the current branch to origin (history secret gate over its new commits, no
/// force). Same as Push with nothing new to commit.
pub fn push_branch(ui: &dyn Ui, path: &Path) -> Result<git::Pushed> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::ensure_workflow_scope_if_needed(&path)?;
    git::push_new_repository(ui, &path)
}

/// Create `develop` from the default branch (on GitHub too), record it as the
/// integration branch in gitpilot.toml (CI runs on it; non-production environments
/// deploy from it) and try to protect the default branch (pull requests only).
#[derive(Debug, Clone, Serialize)]
pub struct DevelopSetup {
    pub created: bool,
    pub protected: bool,
    pub notes: Vec<String>,
}

pub fn setup_develop(ui: &dyn Ui, path: &Path) -> Result<DevelopSetup> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    if !git::dirty_files(&path)?.is_empty() {
        bail!("Uncommitted changes: Push or stash them before setting up develop.");
    }
    let default = default_branch(&path);
    let mut notes = Vec::new();
    let has_origin = git::origin(&path)?.is_some();
    if has_origin {
        let _ = git_visible(ui, &path, &["fetch", "origin"]);
    }
    // 1. develop from the default branch (GitHub's copy when there is one).
    let mut created = false;
    if local_exists(&path, DEVELOP) || remote_exists(&path, DEVELOP) {
        switch(ui, &path, DEVELOP)?;
    } else {
        let base = if remote_exists(&path, &default) {
            format!("origin/{default}")
        } else {
            default.clone()
        };
        let label = format!("git switch -c {DEVELOP} {base}");
        ui.step_started(StepKind::Branch, &label);
        let r = git_visible(ui, &path, &["switch", "--no-track", "-c", DEVELOP, &base]);
        ui.step_finished(StepKind::Branch, &label, r.is_ok());
        r?;
        created = true;
    }
    // 2. Record develop as integration branch (CI on develop) - committed on develop; it
    //    reaches the default branch with the first release PR.
    if let Ok(mut settings) = config::read_pipeline(&path)
        && settings.integration_branch != DEVELOP
    {
        settings.integration_branch = DEVELOP.to_owned();
        let mut files = vec![crate::import::CONFIG_FILE.to_owned()];
        if settings.managed && crate::pipeline::workflow_path(&path).exists() {
            crate::pipeline::rewrite_managed(ui, &path, &mut settings)?;
            files.push(crate::import::WORKFLOW_FILE.to_owned());
        } else {
            config::write_pipeline(&path, &settings)?;
        }
        if has_origin {
            git::ensure_workflow_scope_if_needed(&path)?;
        }
        git::commit_paths(
            ui,
            &path,
            &files,
            &[],
            ConfirmKind::CommitAndPush,
            "Commit the develop setup?",
            "GitPilot: run CI on develop",
            true,
        )?;
        notes.push(
            "gitpilot.toml: integration_branch = develop; CI now also runs on pushes to develop."
                .into(),
        );
    }
    // 3. Push develop (history gate over the commits not on the default branch).
    if has_origin {
        push_branch(ui, &path)?;
    } else {
        notes.push("No GitHub repository yet: develop is local only until you publish.".into());
    }
    // 4. Protect the default branch (pull requests only) where the plan allows it.
    let protected = has_origin && protect_default(ui, &path, &default, &mut notes);
    notes.push(format!(
        "You are on {DEVELOP}: create feature branches from it, merge them with pull requests."
    ));
    Ok(DevelopSetup {
        created,
        protected,
        notes,
    })
}

/// Pull requests required on the default branch (0 approvals: a solo developer can
/// still merge his own PRs). Needs a public repository or a paid plan for private ones.
fn protect_default(ui: &dyn Ui, path: &Path, default: &str, notes: &mut Vec<String>) -> bool {
    let Ok(repo) = github::repo_from_cwd(path) else {
        return false;
    };
    let body = r#"{"required_status_checks":null,"enforce_admins":false,"required_pull_request_reviews":{"required_approving_review_count":0},"restrictions":null,"allow_force_pushes":false,"allow_deletions":false}"#;
    let args: Vec<String> = [
        "api",
        "-X",
        "PUT",
        &format!("repos/{repo}/branches/{default}/protection"),
        "--input",
        "-",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let label = format!("Protect {default} (pull requests only)");
    ui.step_started(StepKind::Environment, &label);
    let ok = process::output_with_stdin("gh", &args, body.as_bytes())
        .map(|o| o.status.success())
        .unwrap_or(false);
    ui.step_finished(StepKind::Environment, &label, ok);
    if ok {
        notes.push(format!("{default} is protected on GitHub: changes only through pull requests, no force-push, no deletion."));
    } else {
        notes.push(format!(
            "GitHub did not allow branch protection for {repo} (private repositories need GitHub Pro/Team). GitPilot itself still never pushes {default} directly in the branch flow."
        ));
    }
    ok
}

// ------------------------------------------------------------------ pull requests

const PR_FIELDS: &str =
    "number,url,state,title,headRefName,baseRefName,mergeable,statusCheckRollup";

fn repo(path: &Path) -> Result<String> {
    auth::require()?;
    github::repo_from_cwd(path)
}

/// Open pull requests of the project's repository.
pub fn list_prs(path: &Path) -> Result<Vec<PrInfo>> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let repo = repo(&path)?;
    let json = process::capture(
        "gh",
        &[
            "pr", "list", "--repo", &repo, "--state", "open", "--limit", "30", "--json", PR_FIELDS,
        ],
        None,
    )?;
    let value: serde_json::Value =
        serde_json::from_str(&json).context("Invalid gh pr list JSON")?;
    value
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| import::parse_pr(&repo, &v.to_string()))
        .collect()
}

/// Open a pull request from the current branch into `base` (pushing the branch first).
pub fn open_pr(ui: &dyn Ui, path: &Path, base: &str, title: Option<&str>) -> Result<PrInfo> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    valid_branch_name(base)?;
    let head = git::current_branch(&path)?;
    if head == base {
        bail!("You are on {base}: switch to the branch you want to merge into {base}.");
    }
    let repo = repo(&path)?;
    if !git::dirty_files(&path)?.is_empty() {
        bail!("Uncommitted changes: Push them first (they would not be part of the pull request).");
    }
    push_branch(ui, &path)?;
    let default_title = if head == DEVELOP {
        format!("Release: {DEVELOP} → {base}")
    } else {
        format!("{head} → {base}")
    };
    let title = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&default_title);
    if title.len() > 200 || title.contains('\0') {
        bail!("Title too long");
    }
    let body = format!(
        "Opened with GitPilot.\n\nMerge in GitPilot when every check is green ({}).",
        if head == DEVELOP {
            "merge commit, keeps develop and main in line"
        } else {
            "squash merge, branch deleted afterwards"
        }
    );
    let label = format!("gh pr create {head} -> {base}");
    ui.step_started(StepKind::PullRequest, &label);
    let url = process::capture(
        "gh",
        &[
            "pr", "create", "--repo", &repo, "--base", base, "--head", &head, "--title", title,
            "--body", &body,
        ],
        Some(&path),
    );
    ui.step_finished(StepKind::PullRequest, &label, url.is_ok());
    let url = url?;
    let number = url
        .trim()
        .rsplit('/')
        .next()
        .and_then(|n| n.parse::<u64>().ok())
        .with_context(|| format!("Unexpected gh pr create output: {url}"))?;
    ui.event(Event::PullRequestOpened {
        number,
        url: url.trim().to_owned(),
    });
    pr(&path, number)
}

pub fn pr(path: &Path, number: u64) -> Result<PrInfo> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let repo = repo(&path)?;
    let n = number.to_string();
    let json = process::capture(
        "gh",
        &["pr", "view", &n, "--repo", &repo, "--json", PR_FIELDS],
        None,
    )?;
    import::parse_pr(&repo, &json)
}

/// How a PR is merged: release PRs (develop -> default) keep history with a merge
/// commit; everything else is squashed.
pub fn merge_method(head: &str, base: &str, default: &str) -> &'static str {
    if head == DEVELOP && base == default {
        "--merge"
    } else {
        "--squash"
    }
}

/// Result of [`merge_pr`].
#[derive(Debug, Clone, Serialize)]
pub struct MergeOutcome {
    pub pr: PrInfo,
    pub method: String,
    pub branch_deleted: bool,
    /// Your local base branch was fast-forwarded.
    pub local_updated: bool,
}

/// Merge PR `number` when every check is green (always asks), delete feature branches
/// (never main/develop), then bring the local base branch up to date.
pub fn merge_pr(ui: &dyn Ui, path: &Path, number: u64) -> Result<MergeOutcome> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let default = default_branch(&path);
    let info = pr(&path, number)?;
    if info.state != "OPEN" {
        bail!(
            "PR #{number} is {}, not open.",
            info.state.to_ascii_lowercase()
        );
    }
    match info.checks_state {
        ChecksState::Success => {}
        ChecksState::Pending => {
            bail!("PR #{number}: checks are still running; merge when they are green.")
        }
        ChecksState::Failure => bail!("PR #{number}: checks are failing; fix them first."),
        ChecksState::None => {
            bail!("PR #{number}: no checks reported yet; GitPilot merges only with green checks.")
        }
    }
    if info.mergeable == "CONFLICTING" {
        bail!("PR #{number} has merge conflicts with {}.", info.base);
    }
    let method = merge_method(&info.head, &info.base, &default);
    let delete = !is_protected(&info.head, &default);
    let what = if method == "--merge" {
        "Merge (merge commit)"
    } else {
        "Squash-merge"
    };
    util::ask(
        ui,
        ConfirmKind::MergePr,
        &format!(
            "{what} PR #{number} {} → {} in {}{}?",
            info.head,
            info.base,
            info.repository,
            if delete { " and delete the branch" } else { "" }
        ),
        false,
    )?;
    let n = number.to_string();
    let mut args = vec![
        "pr",
        "merge",
        n.as_str(),
        "--repo",
        info.repository.as_str(),
        method,
    ];
    if delete {
        args.push("--delete-branch");
    }
    let label = format!("gh pr merge {number} {method}");
    ui.step_started(StepKind::Merge, &label);
    let r = process::interactive(ui, ChildPurpose::GitHub, "gh", &args, Some(&path));
    ui.step_finished(StepKind::Merge, &label, r.is_ok());
    r?;
    // Bring the base branch here up to date (fetch + fast-forward, never a merge).
    let _ = git_visible(ui, &path, &["fetch", "--prune", "origin"]);
    let mut local_updated = false;
    let base = info.base.clone();
    if local_exists(&path, &base) && remote_exists(&path, &base) {
        let remote = format!("refs/remotes/origin/{base}");
        let current = git::current_branch(&path).ok();
        if current.as_deref() == Some(base.as_str()) {
            if git::dirty_files(&path)?.is_empty() {
                local_updated = git_ok(&path, &["merge", "--ff-only", &remote]);
            }
        } else if git_ok(
            &path,
            &[
                "merge-base",
                "--is-ancestor",
                &format!("refs/heads/{base}"),
                &remote,
            ],
        ) {
            local_updated = git_ok(&path, &["branch", "-f", &base, &remote]);
        }
    }
    if delete
        && local_exists(&path, &info.head)
        && git::current_branch(&path).ok().as_deref() != Some(info.head.as_str())
    {
        let _ = git_ok(&path, &["branch", "-D", &info.head]);
    }
    if !local_updated {
        ui.info(format!(
            "Sync {base} to get the merge into your local branch."
        ));
    }
    let pr = pr(&path, number)?;
    Ok(MergeOutcome {
        pr,
        method: method.trim_start_matches("--").to_owned(),
        branch_deleted: delete,
        local_updated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names() {
        for ok in ["feature/login", "fix/12-crash", "release-1.2", "develop"] {
            assert!(valid_branch_name(ok).is_ok(), "{ok}");
        }
        for bad in [
            "-x", "a..b", "a b", "feature/", "x.lock", "a//b", "HEAD", "a/.b", "a;rm", "",
        ] {
            assert!(valid_branch_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn merge_policy() {
        assert_eq!(merge_method("develop", "main", "main"), "--merge");
        assert_eq!(merge_method("feature/x", "develop", "main"), "--squash");
        assert_eq!(merge_method("hotfix/1", "main", "main"), "--squash");
        assert!(is_protected("main", "main") && is_protected("develop", "main"));
        assert!(!is_protected("feature/x", "main"));
    }
}
