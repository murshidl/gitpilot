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
use crate::{auth, config, git, github, process, scan, util};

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
    /// Was pushed (has an upstream) but GitHub's copy is gone: usually merged and
    /// deleted there (squash merge). Offer "Delete local copy" instead of "not pushed".
    pub gone: bool,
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
    let gone = gone_branches(&path);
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
                gone: local && !remote && gone.contains(&name),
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

/// Local branches whose upstream `origin/<x>` no longer exists (`[gone]`).
fn gone_branches(path: &Path) -> Vec<String> {
    git_out(
        path,
        &[
            "for-each-ref",
            "--format=%(refname:short)\t%(upstream:short)\t%(upstream:track)",
            "refs/heads",
        ],
    )
    .unwrap_or_default()
    .lines()
    .filter_map(|l| {
        let mut p = l.split('\t');
        let (name, upstream, track) = (p.next()?, p.next()?, p.next().unwrap_or(""));
        (upstream.starts_with("origin/") && track.contains("gone")).then(|| name.to_owned())
    })
    .collect()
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

/// Open a pull request from `head` (default: the current branch) into `base`, pushing
/// `head` first when it has commits that are not on GitHub yet.
pub fn open_pr(
    ui: &dyn Ui,
    path: &Path,
    base: &str,
    title: Option<&str>,
    head: Option<&str>,
) -> Result<PrInfo> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    valid_branch_name(base)?;
    let current = git::current_branch(&path).ok();
    let head = match head.map(str::trim).filter(|h| !h.is_empty()) {
        Some(h) => {
            valid_branch_name(h)?;
            h.to_owned()
        }
        None => current
            .clone()
            .context("Detached HEAD: choose the branch to merge (From).")?,
    };
    if head == base {
        bail!("From and Into are both {base}: choose the branch you want to merge into {base}.");
    }
    let repo = repo(&path)?;
    if current.as_deref() == Some(head.as_str()) {
        if !git::dirty_files(&path)?.is_empty() {
            bail!(
                "Uncommitted changes: Push them first (they would not be part of the pull request)."
            );
        }
        push_branch(ui, &path)?;
    } else if local_exists(&path, &head) {
        let pushed_already = remote_exists(&path, &head)
            && git_ok(
                &path,
                &[
                    "merge-base",
                    "--is-ancestor",
                    &format!("refs/heads/{head}"),
                    &format!("refs/remotes/origin/{head}"),
                ],
            );
        if !pushed_already {
            git::push_named_branch(ui, &path, &head, base)?;
        }
    } else if !remote_exists(&path, &head) {
        bail!("No branch {head} here or on GitHub (Fetch first?)");
    }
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

// ------------------------------------------------------------------ update from a base branch

/// How a base branch is brought into the current branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
pub enum UpdateMode {
    /// Merge commit (default; never rewrites history).
    Merge,
    /// Replay this branch's commits on top of the base (opt-in; feature branches only).
    Rebase,
}

/// A merge or rebase that stopped (conflicts) and waits for Continue / Abort.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct InProgress {
    pub kind: UpdateMode,
    /// Files with unresolved conflicts (`git diff --diff-filter=U`).
    pub conflicted: Vec<String>,
    /// Branch being updated (rebase: the branch name from the rebase state).
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    UpToDate,
    Updated,
    /// Stopped with conflicts: resolve them, then Continue (or Abort).
    Conflicts,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateOutcome {
    pub state: UpdateState,
    pub mode: UpdateMode,
    pub branch: String,
    pub base: String,
    /// Commits of the base branch that were not in this branch.
    pub incoming: u32,
    pub conflicted: Vec<String>,
    /// Rebased a branch that is already on GitHub: it can only be pushed with
    /// force-with-lease (offered separately, feature branches you own only).
    pub needs_force_push: bool,
}

/// Can the current branch be rebased?
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RebaseCheck {
    pub allowed: bool,
    /// The branch is on GitHub (a rebase then needs a force-with-lease push).
    pub pushed: bool,
    pub reason: Option<String>,
}

fn git_path(path: &Path, name: &str) -> std::path::PathBuf {
    let p = git_out(path, &["rev-parse", "--git-path", name]).unwrap_or_default();
    let p = std::path::PathBuf::from(p);
    if p.is_absolute() { p } else { path.join(p) }
}

/// Unresolved conflict files.
pub fn conflicted_files(path: &Path) -> Vec<String> {
    process::output(
        "git",
        &["diff", "--name-only", "--diff-filter=U", "-z"],
        Some(path),
    )
    .map(|o| {
        o.stdout
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect()
    })
    .unwrap_or_default()
}

/// A merge or rebase waiting to be continued or aborted, if any.
pub fn in_progress(path: &Path) -> Option<InProgress> {
    let rebase_dir = ["rebase-merge", "rebase-apply"]
        .into_iter()
        .map(|d| git_path(path, d))
        .find(|d| d.is_dir());
    let kind = if let Some(dir) = &rebase_dir {
        let branch = std::fs::read_to_string(dir.join("head-name"))
            .ok()
            .map(|h| h.trim().trim_start_matches("refs/heads/").to_owned());
        return Some(InProgress {
            kind: UpdateMode::Rebase,
            conflicted: conflicted_files(path),
            branch,
        });
    } else if git_path(path, "MERGE_HEAD").is_file() {
        UpdateMode::Merge
    } else {
        return None;
    };
    Some(InProgress {
        kind,
        conflicted: conflicted_files(path),
        branch: git::current_branch(path).ok(),
    })
}

/// The commit author email git would use here (config or GIT_AUTHOR_EMAIL).
fn user_email(path: &Path) -> String {
    let ident = git_out(path, &["var", "GIT_AUTHOR_IDENT"]).unwrap_or_default();
    ident
        .split_once('<')
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(email, _)| email.trim().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Rebase only feature branches: never main/develop/the default branch; a branch that
/// is already on GitHub only when every commit on it (beyond the base) is yours.
pub fn rebase_check(path: &Path, branch: &str, base: &str) -> RebaseCheck {
    let default = default_branch(path);
    if is_protected(branch, &default) {
        return RebaseCheck {
            allowed: false,
            pushed: remote_exists(path, branch),
            reason: Some(format!(
                "{branch} is shared: GitPilot only merges into it (rebase would rewrite its history)."
            )),
        };
    }
    if !remote_exists(path, branch) {
        return RebaseCheck {
            allowed: true,
            pushed: false,
            reason: None,
        };
    }
    let me = user_email(path);
    let base_ref = if remote_exists(path, base) {
        format!("refs/remotes/origin/{base}")
    } else {
        format!("refs/heads/{base}")
    };
    let authors = git_out(
        path,
        &[
            "log",
            "--format=%ae",
            &format!("{base_ref}..refs/remotes/origin/{branch}"),
        ],
    )
    .unwrap_or_default();
    let others: Vec<String> = authors
        .lines()
        .map(|a| a.trim().to_ascii_lowercase())
        .filter(|a| !a.is_empty() && *a != me)
        .collect();
    if me.is_empty() || !others.is_empty() {
        return RebaseCheck {
            allowed: false,
            pushed: true,
            reason: Some(format!(
                "{branch} is on GitHub with commits by someone else{}: merge instead (no force-push).",
                others
                    .first()
                    .map(|o| format!(" ({o})"))
                    .unwrap_or_default()
            )),
        };
    }
    RebaseCheck {
        allowed: true,
        pushed: true,
        reason: None,
    }
}

fn base_ref(path: &Path, base: &str) -> Result<String> {
    if remote_exists(path, base) {
        Ok(format!("refs/remotes/origin/{base}"))
    } else if local_exists(path, base) {
        Ok(format!("refs/heads/{base}"))
    } else {
        bail!("Base branch {base} not found here or on GitHub (Fetch first?)")
    }
}

fn count(path: &Path, range: &str) -> u32 {
    git_out(path, &["rev-list", "--count", range])
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

fn needs_force_push(path: &Path, branch: &str) -> bool {
    remote_exists(path, branch)
        && !git_ok(
            path,
            &[
                "merge-base",
                "--is-ancestor",
                &format!("refs/remotes/origin/{branch}"),
                "HEAD",
            ],
        )
}

/// Bring `base` (GitHub's copy when there is one) into the current branch. Merge by
/// default; rebase only when [`rebase_check`] allows it. Conflicts stop the operation
/// with [`UpdateState::Conflicts`]: resolve, then [`continue_update`] or
/// [`abort_update`]. Nothing is pushed here.
pub fn update_from(
    ui: &dyn Ui,
    path: &Path,
    base: &str,
    mode: UpdateMode,
) -> Result<UpdateOutcome> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    valid_branch_name(base)?;
    if let Some(op) = in_progress(&path) {
        bail!(
            "A {} is still in progress{}: Continue or Abort it first.",
            if op.kind == UpdateMode::Merge {
                "merge"
            } else {
                "rebase"
            },
            if op.conflicted.is_empty() {
                String::new()
            } else {
                format!(" ({} conflicted file(s))", op.conflicted.len())
            }
        );
    }
    let branch = git::current_branch(&path)?;
    if branch == base {
        bail!("You are on {base}: switch to the branch you want to update from {base}.");
    }
    if !git::dirty_files(&path)?.is_empty() {
        bail!("Uncommitted changes: Push (or stash) them first, then update.");
    }
    if git::origin(&path)?.is_some() {
        fetch(ui, &path)?;
    }
    let base_ref = base_ref(&path, base)?;
    let incoming = count(&path, &format!("HEAD..{base_ref}"));
    let mut outcome = UpdateOutcome {
        state: UpdateState::UpToDate,
        mode,
        branch: branch.clone(),
        base: base.to_owned(),
        incoming,
        conflicted: vec![],
        needs_force_push: false,
    };
    if incoming == 0 {
        ui.info(format!("{branch} already contains everything from {base}."));
        return Ok(outcome);
    }
    let shown = base_ref
        .trim_start_matches("refs/remotes/")
        .trim_start_matches("refs/heads/")
        .to_owned();
    let (label, args): (String, Vec<&str>) = match mode {
        UpdateMode::Merge => (
            format!("git merge {shown}"),
            vec!["merge", "--no-edit", &base_ref],
        ),
        UpdateMode::Rebase => {
            let check = rebase_check(&path, &branch, base);
            if !check.allowed {
                bail!(
                    check
                        .reason
                        .unwrap_or_else(|| "Rebase not allowed here".into())
                );
            }
            (
                format!("git rebase {shown}"),
                vec!["-c", "core.editor=:", "rebase", &base_ref],
            )
        }
    };
    ui.step_started(StepKind::Update, &label);
    let result = git_visible(ui, &path, &args);
    ui.step_finished(StepKind::Update, &label, result.is_ok());
    if let Err(error) = result {
        return match in_progress(&path) {
            Some(op) if !op.conflicted.is_empty() => {
                outcome.state = UpdateState::Conflicts;
                outcome.conflicted = op.conflicted;
                Ok(outcome)
            }
            _ => Err(error),
        };
    }
    outcome.state = UpdateState::Updated;
    outcome.needs_force_push = mode == UpdateMode::Rebase && needs_force_push(&path, &branch);
    Ok(outcome)
}

/// Lines that are still conflict markers.
pub fn has_conflict_markers(text: &str) -> bool {
    text.lines().any(|l| {
        l.starts_with("<<<<<<< ")
            || l.starts_with(">>>>>>> ")
            || l == "======="
            || l == "<<<<<<<"
            || l == ">>>>>>>"
    })
}

/// After resolving the conflicts (files saved without conflict markers): stage them,
/// run the staged secret gate, then `git commit --no-edit` (merge) or
/// `git rebase --continue` (which may stop again at the next conflicting commit).
pub fn continue_update(ui: &dyn Ui, path: &Path) -> Result<UpdateOutcome> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let op = in_progress(&path).context("No merge or rebase in progress.")?;
    let branch = op.branch.clone().unwrap_or_default();
    let mut remaining = Vec::new();
    for f in &op.conflicted {
        let text = std::fs::read(path.join(f)).unwrap_or_default();
        if has_conflict_markers(&String::from_utf8_lossy(&text)) {
            remaining.push(f.clone());
        }
    }
    if !remaining.is_empty() {
        bail!(
            "Still conflict markers (<<<<<<< ======= >>>>>>>) in: {}. Resolve them in VS Code, save, then Continue.",
            remaining.join(", ")
        );
    }
    if !op.conflicted.is_empty() {
        let mut args = vec!["add", "--"];
        args.extend(op.conflicted.iter().map(String::as_str));
        process::capture("git", &args, Some(&path))?;
    }
    scan::gate_staged(ui, &path)?;
    let (label, args): (&str, Vec<&str>) = match op.kind {
        UpdateMode::Merge => (
            "git commit --no-edit (merge)",
            vec!["-c", "core.editor=:", "commit", "--no-edit"],
        ),
        UpdateMode::Rebase => (
            "git rebase --continue",
            vec!["-c", "core.editor=:", "rebase", "--continue"],
        ),
    };
    ui.step_started(StepKind::Update, label);
    let result = git_visible(ui, &path, &args);
    ui.step_finished(StepKind::Update, label, result.is_ok());
    let mut outcome = UpdateOutcome {
        state: UpdateState::Updated,
        mode: op.kind,
        branch: branch.clone(),
        base: String::new(),
        incoming: 0,
        conflicted: vec![],
        needs_force_push: false,
    };
    if let Err(error) = result {
        return match in_progress(&path) {
            Some(next) if !next.conflicted.is_empty() => {
                outcome.state = UpdateState::Conflicts;
                outcome.conflicted = next.conflicted;
                Ok(outcome)
            }
            _ => Err(error),
        };
    }
    if let Some(next) = in_progress(&path) {
        // Rebase continued and stopped at the next commit.
        outcome.state = UpdateState::Conflicts;
        outcome.conflicted = next.conflicted;
        return Ok(outcome);
    }
    let branch = git::current_branch(&path).unwrap_or(branch);
    outcome.needs_force_push = op.kind == UpdateMode::Rebase && needs_force_push(&path, &branch);
    outcome.branch = branch;
    Ok(outcome)
}

/// `git merge --abort` / `git rebase --abort`: the branch is back where it was.
pub fn abort_update(ui: &dyn Ui, path: &Path) -> Result<UpdateMode> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let op = in_progress(&path).context("No merge or rebase in progress.")?;
    let (label, args): (&str, [&str; 2]) = match op.kind {
        UpdateMode::Merge => ("git merge --abort", ["merge", "--abort"]),
        UpdateMode::Rebase => ("git rebase --abort", ["rebase", "--abort"]),
    };
    ui.step_started(StepKind::Update, label);
    let result = git_visible(ui, &path, &args);
    ui.step_finished(StepKind::Update, label, result.is_ok());
    result?;
    Ok(op.kind)
}

/// Push a rebased feature branch with `--force-with-lease` (expects GitHub's copy to be
/// exactly what was last fetched). Never main/develop/default, never a branch with
/// other people's commits; always asks; history secret gate first.
pub fn force_push_rebased(ui: &dyn Ui, path: &Path) -> Result<git::Pushed> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    let branch = git::current_branch(&path)?;
    let default = default_branch(&path);
    let base = if remote_exists(&path, DEVELOP) && branch != DEVELOP {
        DEVELOP.to_owned()
    } else {
        default.clone()
    };
    let check = rebase_check(&path, &branch, &base);
    if !check.allowed {
        bail!(
            check
                .reason
                .unwrap_or_else(|| "Force-push not allowed".into())
        );
    }
    if !needs_force_push(&path, &branch) {
        bail!("{branch} does not need a force-push: use Push branch.");
    }
    let expected = git_out(
        &path,
        &["rev-parse", &format!("refs/remotes/origin/{branch}")],
    )?;
    util::ask(
        ui,
        ConfirmKind::ForcePush,
        &format!(
            "Force-push {branch} (--force-with-lease)? GitHub's copy of {branch} is replaced by your rebased commits. Only your own commits are on it; main and develop are never force-pushed."
        ),
        false,
    )?;
    let range = format!("refs/remotes/origin/{base}..HEAD");
    let history_scanned = crate::scan::gate_history(ui, &path, Some(&range))?;
    let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
    let label = format!("git push --force-with-lease origin {branch}");
    ui.step_started(StepKind::Push, &label);
    let r = git_visible(ui, &path, &["push", &lease, "origin", &branch]);
    ui.step_finished(StepKind::Push, &label, r.is_ok());
    r?;
    Ok(git::Pushed {
        branch,
        history_scanned,
    })
}

// ------------------------------------------------------------------ delete a local copy

/// Is the local branch's work on GitHub? Its tip is in a remote branch, or it is the head
/// of a merged pull request (squash merges leave no common commit).
fn work_is_on_github(path: &Path, name: &str) -> Result<bool> {
    let tip = git_out(path, &["rev-parse", &format!("refs/heads/{name}")])?;
    let contained = git_out(
        path,
        &[
            "branch",
            "-r",
            "--contains",
            &tip,
            "--format=%(refname:short)",
        ],
    )
    .unwrap_or_default();
    if contained.lines().any(|l| l.starts_with("origin/")) {
        return Ok(true);
    }
    let Ok(repo) = repo(path) else {
        return Ok(false);
    };
    let json = process::capture(
        "gh",
        &[
            "pr",
            "list",
            "--repo",
            &repo,
            "--head",
            name,
            "--state",
            "merged",
            "--limit",
            "10",
            "--json",
            "headRefOid",
        ],
        None,
    )?;
    let value: serde_json::Value = serde_json::from_str(&json).unwrap_or_default();
    Ok(value
        .as_array()
        .into_iter()
        .flatten()
        .any(|p| p["headRefOid"].as_str() == Some(tip.as_str())))
}

/// Delete a local branch whose work is on GitHub (merged there / deleted remotely).
/// Never the current, main, develop or default branch; always asks.
pub fn delete_local(ui: &dyn Ui, path: &Path, name: &str) -> Result<()> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    git::require_repo(&path)?;
    valid_branch_name(name)?;
    let default = default_branch(&path);
    if is_protected(name, &default) {
        bail!("{name} is never deleted by GitPilot.");
    }
    if git::current_branch(&path).ok().as_deref() == Some(name) {
        bail!("You are on {name}: switch to another branch first.");
    }
    if !local_exists(&path, name) {
        bail!("No local branch {name}");
    }
    if !work_is_on_github(&path, name)? {
        bail!(
            "{name} has commits that are not on GitHub (no merged pull request with this exact tip). Push it or open a pull request instead; GitPilot does not delete unmerged work."
        );
    }
    util::ask(
        ui,
        ConfirmKind::DeleteBranch,
        &format!(
            "Delete the local copy of {name}? Its work is on GitHub (merged); nothing else changes."
        ),
        false,
    )?;
    let label = format!("git branch -D {name}");
    ui.step_started(StepKind::Branch, &label);
    let r = git_visible(ui, &path, &["branch", "-D", name]);
    ui.step_finished(StepKind::Branch, &label, r.is_ok());
    r
}
