use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::ui::{ChildPurpose, ConfirmKind, Event, StepKind, Ui, UiExt};
use crate::{process, scan, security, util};

fn git(args: &[&str], path: &Path) -> Result<String> {
    process::capture("git", args, Some(path))
}

fn git_visible(ui: &dyn Ui, args: &[&str], path: &Path) -> Result<()> {
    process::interactive(ui, ChildPurpose::Git, "git", args, Some(path))
}

pub fn ensure_local_repository(ui: &dyn Ui, path: &Path) -> Result<()> {
    process::ensure_installed("git")?;
    let current = process::output("git", &["rev-parse", "--show-toplevel"], Some(path))?;
    if current.status.success() {
        let root = String::from_utf8_lossy(&current.stdout).trim().to_owned();
        let canonical = dunce::canonicalize(Path::new(&root))?;
        if canonical != dunce::canonicalize(path)? {
            bail!(
                "Directory {} is nested inside repository {}. Operate from its root to avoid uploading other projects.",
                path.display(),
                canonical.display()
            );
        }
    } else {
        git_visible(ui, &["init", "-b", "main"], path)?;
    }
    Ok(())
}

pub fn require_repo(path: &Path) -> Result<()> {
    let root = git(&["rev-parse", "--show-toplevel"], path)
        .context("Not a Git repository. Run 'gitpilot publish' first or use git init.")?;
    if dunce::canonicalize(Path::new(&root))? != dunce::canonicalize(path)? {
        bail!("Path is nested inside another Git repository. Select the repository root.");
    }
    Ok(())
}

pub fn current_branch(path: &Path) -> Result<String> {
    let branch = git(&["branch", "--show-current"], path)?;
    if branch.is_empty() {
        bail!("Detached HEAD. Check out a branch before pushing.");
    }
    Ok(branch)
}

/// origin URL exactly as configured (`remote.origin.url`, without `insteadOf` rewriting),
/// used to identify the GitHub repository.
pub fn origin_config_url(path: &Path) -> Option<String> {
    git(&["config", "--get", "remote.origin.url"], path)
        .ok()
        .filter(|u| !u.is_empty())
}

pub fn origin(path: &Path) -> Result<Option<String>> {
    let out = process::output("git", &["remote", "get-url", "origin"], Some(path))?;
    if out.status.success() {
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_owned()))
    } else {
        Ok(None)
    }
}

/// `gitpilot status` repository part.
#[derive(Debug, Clone, Serialize)]
pub struct GitStatus {
    pub directory: std::path::PathBuf,
    /// "(detached HEAD)" when no branch is checked out.
    pub branch: String,
    /// "(not linked)" when there is no origin.
    pub origin: String,
    /// `git status --short` output; empty = clean.
    pub changes: String,
}

pub fn status(path: &Path) -> Result<GitStatus> {
    require_repo(path)?;
    let branch = current_branch(path).unwrap_or_else(|_| "(detached HEAD)".to_owned());
    let remote = origin(path)?.unwrap_or_else(|| "(not linked)".to_owned());
    // Not `git()`: trimming would eat the first line's leading status column
    // (" M file" -> "M file", shown as file "ile" by front ends).
    let out = process::output("git", &["status", "--short"], Some(path))?;
    if !out.status.success() {
        bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let state = String::from_utf8_lossy(&out.stdout).trim_end().to_owned();
    Ok(GitStatus {
        directory: path.to_path_buf(),
        branch,
        origin: remote,
        changes: state,
    })
}

fn has_commit(path: &Path) -> Result<bool> {
    process::succeeded("git", &["rev-parse", "--verify", "HEAD"], Some(path))
}

pub(crate) fn has_staged_changes(path: &Path) -> Result<bool> {
    Ok(!process::succeeded(
        "git",
        &["diff", "--cached", "--quiet"],
        Some(path),
    )?)
}

fn has_uncommitted_changes(path: &Path) -> Result<bool> {
    Ok(!git(&["status", "--porcelain"], path)?.is_empty())
}

pub(crate) fn commit_if_needed(ui: &dyn Ui, path: &Path, message: &str) -> Result<()> {
    if has_staged_changes(path)? {
        ui.step_started(StepKind::Commit, message);
        let result = git_visible(ui, &["commit", "-m", message], path)
            .context("Git commit failed. Configure git user.name and user.email if missing.");
        ui.step_finished(StepKind::Commit, message, result.is_ok());
        result?;
    } else if !has_commit(path)? {
        bail!("No files to commit. Add at least one project file before publishing.");
    }
    Ok(())
}

/// Result of the final push step.
#[derive(Debug, Clone, Serialize)]
pub struct Pushed {
    pub branch: String,
    /// False when gitleaks is not installed natively (history gate skipped).
    pub history_scanned: bool,
}

fn fetch(ui: &dyn Ui, path: &Path) -> Result<()> {
    ui.step_started(StepKind::Fetch, "git fetch origin");
    let result = git_visible(ui, &["fetch", "origin"], path);
    ui.step_finished(StepKind::Fetch, "git fetch origin", result.is_ok());
    result
}

/// `fetched`: the caller already ran `git fetch origin` in this operation (sync), so it is
/// not repeated.
fn push_checked(ui: &dyn Ui, path: &Path, fetched: bool) -> Result<Pushed> {
    require_repo(path)?;
    if origin(path)?.is_none() {
        bail!("Missing origin. Use 'gitpilot publish' or 'gitpilot repo link'.");
    }
    let branch = current_branch(path)?;
    if !fetched {
        fetch(ui, path)?;
    }
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let remote_exists = process::succeeded(
        "git",
        &["show-ref", "--verify", "--quiet", &remote_ref],
        Some(path),
    )?;
    if remote_exists {
        let ancestor = process::succeeded(
            "git",
            &["merge-base", "--is-ancestor", &remote_ref, "HEAD"],
            Some(path),
        )?;
        if !ancestor {
            bail!(
                "Remote '{branch}' contains commits you have not integrated. Use 'gitpilot sync'; never force-push."
            );
        }
    }
    // Secret-scan exactly the commits that are about to leave this machine. A branch new
    // to GitHub is compared with the default branch there (its history is already on
    // GitHub), so only its own commits are scanned; a brand-new repository scans all.
    let range = if remote_exists {
        Some(format!("{remote_ref}..HEAD"))
    } else {
        origin_default_branch(path)
            .or_else(|| Some("main".to_owned()))
            .map(|b| format!("refs/remotes/origin/{b}"))
            .filter(|r| {
                process::succeeded("git", &["show-ref", "--verify", "--quiet", r], Some(path))
                    .unwrap_or(false)
            })
            .map(|r| format!("{r}..HEAD"))
    };
    let history_scanned = scan::gate_history(ui, path, range.as_deref())?;
    let label = format!("git push -u origin {branch}");
    ui.step_started(StepKind::Push, &label);
    let result = git_visible(ui, &["push", "-u", "origin", &branch], path);
    ui.step_finished(StepKind::Push, &label, result.is_ok());
    result?;
    Ok(Pushed {
        branch,
        history_scanned,
    })
}

/// Remove everything from the index (working-tree files are untouched).
fn unstage_all(ui: &dyn Ui, path: &Path) {
    let ok = if has_commit(path).unwrap_or(false) {
        process::succeeded("git", &["reset", "-q"], Some(path))
    } else {
        process::succeeded(
            "git",
            &["rm", "-r", "-q", "--cached", "--ignore-unmatch", "."],
            Some(path),
        )
    };
    if ok.unwrap_or(false) {
        ui.event(Event::Unstaged);
    }
}

/// Stage + review + secret gate + confirm + commit. If anything fails or the user
/// cancels, files GitPilot staged are unstaged again (unless the user had already
/// staged changes themselves before running GitPilot, which are left alone).
fn stage_gate_commit(
    ui: &dyn Ui,
    path: &Path,
    kind: ConfirmKind,
    question: &str,
    message: &str,
    yes: bool,
) -> Result<bool> {
    let had_staged = has_staged_changes(path)?;
    let result = (|| -> Result<bool> {
        ui.step_started(StepKind::Stage, "git add -A");
        let staged = security::stage_and_review(ui, path);
        ui.step_finished(StepKind::Stage, "git add -A", staged.is_ok());
        staged?;
        scan::gate_staged(ui, path)?;
        if has_staged_changes(path)? {
            util::ask(ui, kind, question, yes)?;
            commit_if_needed(ui, path, message)?;
            Ok(true)
        } else {
            commit_if_needed(ui, path, message)?;
            Ok(false)
        }
    })();
    if result.is_err() && !had_staged {
        unstage_all(ui, path);
    }
    result
}

/// Result of `gitpilot push`.
#[derive(Debug, Clone, Serialize)]
pub struct PushOutcome {
    /// A new commit was created from the working tree.
    pub committed: bool,
    pub branch: String,
    pub history_scanned: bool,
}

/// Only used when the user explicitly requests a push; it always reviews staged filenames.
pub fn push_changes(ui: &dyn Ui, path: &Path, message: &str, yes: bool) -> Result<PushOutcome> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    require_repo(&path)?;
    ensure_workflow_scope_if_needed(&path)?;
    security::ensure_ignore(&path)?;
    let committed = stage_gate_commit(
        ui,
        &path,
        ConfirmKind::CommitAndPush,
        "Commit these staged changes and push?",
        message,
        yes,
    )?;
    if !committed {
        ui.info("No new changes. Checking remote for existing committed changes.");
    }
    let pushed = push_checked(ui, &path, false)?;
    Ok(PushOutcome {
        committed,
        branch: pushed.branch,
        history_scanned: pushed.history_scanned,
    })
}

pub fn publish_push(ui: &dyn Ui, path: &Path, yes: bool) -> Result<()> {
    security::ensure_ignore(path)?;
    stage_gate_commit(
        ui,
        path,
        ConfirmKind::Publish,
        "Commit staged files, create the GitHub repository, and push?",
        "Initial commit with GitPilot",
        yes,
    )?;
    Ok(())
}

/// First commit of a freshly generated project: the same staged-file review and secret
/// gate as every push (no confirmation; the user asked to create the project).
pub fn initial_commit(ui: &dyn Ui, path: &Path, message: &str) -> Result<()> {
    security::ensure_ignore(path)?;
    stage_gate_commit(
        ui,
        path,
        ConfirmKind::CommitAndPush,
        "Commit the generated files?",
        message,
        true,
    )?;
    Ok(())
}

pub fn push_new_repository(ui: &dyn Ui, path: &Path) -> Result<Pushed> {
    push_checked(ui, path, false)
}

/// Result of `gitpilot sync`.
#[derive(Debug, Clone, Serialize)]
pub struct SyncOutcome {
    pub branch: String,
    /// The local branch was fast-forwarded to the remote first.
    pub fast_forwarded: bool,
    pub history_scanned: bool,
}

pub fn sync(ui: &dyn Ui, path: &Path) -> Result<SyncOutcome> {
    let path = util::project_path(Some(path.to_path_buf()))?;
    require_repo(&path)?;
    if has_uncommitted_changes(&path)? {
        bail!("Working tree has uncommitted changes. Commit/stash them before syncing.");
    }
    if origin(&path)?.is_none() {
        bail!("Missing origin remote. Link or publish this repository first.");
    }
    let branch = current_branch(&path)?;
    ensure_workflow_scope_if_needed(&path)?;
    fetch(ui, &path)?;
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let mut fast_forwarded = false;
    if process::succeeded(
        "git",
        &["show-ref", "--verify", "--quiet", &remote_ref],
        Some(&path),
    )? {
        let remote_ancestor = process::succeeded(
            "git",
            &["merge-base", "--is-ancestor", &remote_ref, "HEAD"],
            Some(&path),
        )?;
        let local_ancestor = process::succeeded(
            "git",
            &["merge-base", "--is-ancestor", "HEAD", &remote_ref],
            Some(&path),
        )?;
        if !remote_ancestor && !local_ancestor {
            bail!(
                "Branches have diverged. Resolve the merge/rebase manually; GitPilot will not overwrite history."
            );
        }
        if local_ancestor && !remote_ancestor {
            git_visible(ui, &["merge", "--ff-only", &remote_ref], &path)?;
            fast_forwarded = true;
        }
    }
    // Fetched once above (v0.4.0 fetched twice).
    let pushed = push_checked(ui, &path, true)?;
    Ok(SyncOutcome {
        branch,
        fast_forwarded,
        history_scanned: pushed.history_scanned,
    })
}

pub fn check_ready_for_publish(ui: &dyn Ui, path: &Path) -> Result<()> {
    ensure_local_repository(ui, path)?;
    if let Some(remote) = origin(path)? {
        bail!(
            "This repository already has origin '{remote}'. Use 'gitpilot push' or 'gitpilot sync' instead."
        );
    }
    let _ = current_branch(path)?;
    Ok(())
}

// ------------------------------------------------------------------ workflow scope

fn split_z(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect()
}

/// Paths a push from this repository could send that are not on GitHub yet: working-tree
/// changes (incl. untracked files) and commits not on the remote-tracking branch (all of
/// HEAD when the branch was never pushed). Read-only; uses the last fetch.
pub fn pending_paths(path: &Path) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    let status = process::output(
        "git",
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-uall",
            "-z",
        ],
        Some(path),
    )?;
    if status.status.success() {
        // Entries are "XY path"; a rename is followed by its source path as a separate entry.
        for entry in split_z(&status.stdout) {
            if entry.len() > 3 && entry.as_bytes()[2] == b' ' {
                paths.push(entry[3..].to_owned());
            } else {
                paths.push(entry);
            }
        }
    }
    if has_commit(path)? {
        let branch = current_branch(path).ok();
        let remote_ref = branch.map(|b| format!("refs/remotes/origin/{b}"));
        let remote_exists = match &remote_ref {
            Some(r) => {
                process::succeeded("git", &["show-ref", "--verify", "--quiet", r], Some(path))?
            }
            None => false,
        };
        let out = if let (true, Some(r)) = (remote_exists, &remote_ref) {
            process::output("git", &["diff", "--name-only", "-z", r, "HEAD"], Some(path))?
        } else {
            process::output(
                "git",
                &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
                Some(path),
            )?
        };
        if out.status.success() {
            paths.extend(split_z(&out.stdout));
        }
    }
    Ok(paths)
}

/// Fail early with [`crate::error::MissingScope`] when the push would carry
/// `.github/workflows/*` changes and the active token lacks the `workflow` scope.
pub fn ensure_workflow_scope_if_needed(path: &Path) -> Result<()> {
    if pending_paths(path)?
        .iter()
        .any(|p| crate::auth::is_workflow_path(p))
    {
        crate::auth::ensure_scope(crate::auth::WORKFLOW_SCOPE)?;
    }
    Ok(())
}

// ------------------------------------------------------------------ helpers for import

/// Working-tree changes as `git status --short` lines (read-only: no index refresh).
pub fn dirty_files(path: &Path) -> Result<Vec<String>> {
    // Not `git()`: it trims the output, which would eat the first line's leading
    // status column (" M file" -> "M file").
    let out = process::output(
        "git",
        &["--no-optional-locks", "status", "--porcelain=v1"],
        Some(path),
    )?;
    if !out.status.success() {
        bail!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let out = String::from_utf8_lossy(&out.stdout);
    Ok(out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect())
}

/// `(ahead, behind)` of HEAD relative to `refs/remotes/origin/<branch>` (last fetch).
pub fn ahead_behind(path: &Path, branch: &str) -> Option<(u32, u32)> {
    let range = format!("HEAD...refs/remotes/origin/{branch}");
    let text = git(&["rev-list", "--left-right", "--count", &range], path).ok()?;
    let mut parts = text.split_whitespace().map(|n| n.parse::<u32>().ok());
    Some((parts.next()??, parts.next()??))
}

/// Default branch recorded for origin (`refs/remotes/origin/HEAD`), if known locally.
pub fn origin_default_branch(path: &Path) -> Option<String> {
    let text = git(
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        path,
    )
    .ok()?;
    text.strip_prefix("origin/").map(str::to_owned)
}

pub fn has_commits(path: &Path) -> bool {
    has_commit(path).unwrap_or(false)
}

/// Tracked files (`git ls-files`).
pub fn tracked_files(path: &Path) -> Result<Vec<String>> {
    let out = process::output("git", &["ls-files", "-z"], Some(path))?;
    if !out.status.success() {
        bail!("Could not list tracked files");
    }
    Ok(split_z(&out.stdout))
}

/// `git fetch origin` as a visible step.
pub fn fetch_origin(ui: &dyn Ui, path: &Path) -> Result<()> {
    fetch(ui, path)
}

/// Commit exactly `add` + `remove` (repository-relative paths) through the staged secret
/// gate and a confirmation. Nothing else is staged. On failure or "no" the index is reset
/// to HEAD again (the caller guarantees the tree was clean before).
#[allow(clippy::too_many_arguments)]
pub fn commit_paths(
    ui: &dyn Ui,
    path: &Path,
    add: &[String],
    remove: &[String],
    kind: ConfirmKind,
    question: &str,
    message: &str,
    yes: bool,
) -> Result<()> {
    let result = (|| -> Result<()> {
        ui.step_started(StepKind::Stage, "git add (GitPilot files only)");
        let staged = (|| -> Result<Vec<String>> {
            if !add.is_empty() {
                let mut args = vec!["add", "--"];
                args.extend(add.iter().map(String::as_str));
                process::interactive(ui, ChildPurpose::Git, "git", &args, Some(path))?;
            }
            if !remove.is_empty() {
                let mut args = vec!["rm", "-q", "--"];
                args.extend(remove.iter().map(String::as_str));
                process::interactive(ui, ChildPurpose::Git, "git", &args, Some(path))?;
            }
            let staged = git(&["diff", "--cached", "--name-only"], path)?;
            Ok(staged.lines().map(str::to_owned).collect())
        })();
        ui.step_finished(
            StepKind::Stage,
            "git add (GitPilot files only)",
            staged.is_ok(),
        );
        let files = staged?;
        ui.event(Event::StagedFiles {
            files: files.clone(),
        });
        let expected: Vec<&String> = add.iter().chain(remove).collect();
        if let Some(extra) = files
            .iter()
            .find(|f| !expected.iter().any(|e| e.replace('\\', "/") == **f))
        {
            bail!("Unexpected staged file {extra}; GitPilot only commits its own files here.");
        }
        if files.is_empty() {
            bail!("Nothing to commit: the GitPilot files are already up to date.");
        }
        scan::gate_staged(ui, path)?;
        util::ask(ui, kind, question, yes)?;
        commit_if_needed(ui, path, message)
    })();
    if result.is_err() {
        let _ = process::succeeded("git", &["reset", "-q"], Some(path));
        ui.event(Event::Unstaged);
    }
    result
}

/// Push `branch` (never the default branch `base`) to origin with the history secret gate
/// over the commits that are not on `origin/<base>` yet. Never force-pushes.
pub fn push_branch(ui: &dyn Ui, path: &Path, branch: &str, base: &str) -> Result<Pushed> {
    if branch == base {
        bail!(
            "Refusing to push the default branch '{base}' directly; GitPilot uses a pull request."
        );
    }
    if current_branch(path)? != branch {
        bail!("Expected to be on branch {branch}");
    }
    let remote_branch = format!("refs/remotes/origin/{branch}");
    if process::succeeded(
        "git",
        &["show-ref", "--verify", "--quiet", &remote_branch],
        Some(path),
    )? {
        bail!("Branch {branch} already exists on origin. Merge or delete that pull request first.");
    }
    let range = format!("refs/remotes/origin/{base}..HEAD");
    let history_scanned = scan::gate_history(ui, path, Some(&range))?;
    let label = format!("git push -u origin {branch}");
    ui.step_started(StepKind::Push, &label);
    let result = git_visible(ui, &["push", "-u", "origin", branch], path);
    ui.step_finished(StepKind::Push, &label, result.is_ok());
    result?;
    Ok(Pushed {
        branch: branch.to_owned(),
        history_scanned,
    })
}

// ------------------------------------------------------------------ v0.5.1 helpers

/// Files whose working-tree change is only CRLF/LF line endings (e.g. after a clone on
/// Windows with `core.autocrlf`): modified per `git diff`, but identical when CR at end
/// of line is ignored. Read-only.
pub fn eol_only_changes(path: &Path) -> Result<Vec<String>> {
    let names = process::output(
        "git",
        &["--no-optional-locks", "diff", "--name-only", "-z"],
        Some(path),
    )?;
    if !names.status.success() {
        return Ok(vec![]);
    }
    let modified = split_z(&names.stdout);
    if modified.is_empty() {
        return Ok(vec![]);
    }
    // --numstat honours --ignore-cr-at-eol (a file with EOL-only changes is not listed);
    // --name-only does not.
    let real = process::output(
        "git",
        &[
            "--no-optional-locks",
            "diff",
            "--ignore-cr-at-eol",
            "--numstat",
            "-z",
        ],
        Some(path),
    )?;
    let real: Vec<String> = split_z(&real.stdout)
        .into_iter()
        .filter_map(|entry| entry.splitn(3, '\t').nth(2).map(str::to_owned))
        .collect();
    Ok(modified.into_iter().filter(|f| !real.contains(f)).collect())
}

/// Does origin (a GitHub repository) have any branch? `None` = unknown (offline, no
/// origin). Only asks the network when there are no remote-tracking branches at all.
pub fn remote_has_branches(path: &Path) -> Option<bool> {
    origin(path).ok().flatten()?;
    let local = process::capture(
        "git",
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "refs/remotes/origin",
        ],
        Some(path),
    )
    .ok()?;
    if !local.is_empty() {
        return Some(true);
    }
    let out = process::command("git")
        .args(["ls-remote", "--heads", "origin"])
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| !String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// First push into an existing but empty GitHub repository (origin is set): stage +
/// review + secret gate + confirm + commit, then push the current branch through the
/// history gate. Never force-pushes (there is nothing to overwrite).
pub fn publish_into_empty(ui: &dyn Ui, path: &Path, repository: &str, yes: bool) -> Result<Pushed> {
    require_repo(path)?;
    if remote_has_branches(path) != Some(false) {
        bail!("{repository} is not empty (or could not be checked); use the pull request route.");
    }
    security::ensure_ignore(path)?;
    stage_gate_commit(
        ui,
        path,
        ConfirmKind::Publish,
        &format!("Commit these staged files and push them as the first branch of {repository}?"),
        "Initial commit with GitPilot",
        yes,
    )?;
    ensure_workflow_scope_if_needed(path)?;
    push_checked(ui, path, false)
}

/// Push a local branch that is not checked out (PR "From" another branch): history
/// secret gate over the commits not on origin yet, no force. A branch already on GitHub
/// is only pushed when GitHub's copy is an ancestor (fast-forward).
pub fn push_named_branch(ui: &dyn Ui, path: &Path, branch: &str, base: &str) -> Result<Pushed> {
    require_repo(path)?;
    let local = format!("refs/heads/{branch}");
    if !process::succeeded(
        "git",
        &["show-ref", "--verify", "--quiet", &local],
        Some(path),
    )? {
        bail!("No local branch {branch}");
    }
    fetch(ui, path)?;
    let remote = format!("refs/remotes/origin/{branch}");
    let range = if process::succeeded(
        "git",
        &["show-ref", "--verify", "--quiet", &remote],
        Some(path),
    )? {
        if !process::succeeded(
            "git",
            &["merge-base", "--is-ancestor", &remote, &local],
            Some(path),
        )? {
            bail!(
                "GitHub's {branch} has commits this PC does not have. Switch to {branch} and Sync first; GitPilot never force-pushes."
            );
        }
        format!("{remote}..{local}")
    } else {
        let base_ref = format!("refs/remotes/origin/{base}");
        if process::succeeded(
            "git",
            &["show-ref", "--verify", "--quiet", &base_ref],
            Some(path),
        )? {
            format!("{base_ref}..{local}")
        } else {
            local.clone()
        }
    };
    let history_scanned = scan::gate_history(ui, path, Some(&range))?;
    let label = format!("git push -u origin {branch}");
    ui.step_started(StepKind::Push, &label);
    let refspec = format!("{local}:refs/heads/{branch}");
    let result = git_visible(ui, &["push", "-u", "origin", &refspec], path);
    ui.step_finished(StepKind::Push, &label, result.is_ok());
    result?;
    Ok(Pushed {
        branch: branch.to_owned(),
        history_scanned,
    })
}
