//! v0.5.1 flows on real repositories with local bare "GitHub" remotes (unix):
//! update from develop (merge/rebase, conflicts, continue, abort, force-with-lease),
//! stop tracking, merged/deleted branch detection + delete local copy, line-ending-only
//! changes, PR "From" a non-current branch, publish into an empty GitHub repository,
//! duplicate registration / Remove from GitPilot, CI failure details via a fake `gh`.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};

use gitpilot_core::branches::{self, UpdateMode, UpdateState};
use gitpilot_core::import::{self, ApplyRoute, Level};
use gitpilot_core::{RecordingUi, ci_failures, git as gp_git, project, untrack};

const FAKE_GH: &str = r#"#!/bin/sh
D="$FAKE_DIR"
echo "gh $*" >> "$D/calls"
case "$*" in
  "--version") echo "gh version 2.104.0"; exit 0 ;;
  "auth status --active --hostname github.com") exit 0 ;;
  "auth status --help") echo "--json"; exit 0 ;;
  *"auth status"*"--json hosts"*) echo '{"hosts":{"github.com":[{"login":"tester","active":true,"scopes":"repo, read:org, workflow"}]}}'; exit 0 ;;
  "api user --jq .login") echo "tester"; exit 0 ;;
  "repo view --json nameWithOwner --jq .nameWithOwner") echo "tester/app"; exit 0 ;;
  "run view 77 --repo tester/app --json "*) cat "$D/run.json"; exit 0 ;;
  "run view 77 --repo tester/app --log-failed") cat "$D/run.log"; exit 0 ;;
  "pr list --repo tester/app --head "*"--state merged"*) cat "$D/merged.json" 2>/dev/null || echo "[]"; exit 0 ;;
esac
echo "fake gh: unhandled $*" >&2
exit 2
"#;

static INIT: OnceLock<PathBuf> = OnceLock::new();
static SERIAL: Mutex<()> = Mutex::new(());

fn fake() -> (MutexGuard<'static, ()>, &'static Path) {
    let guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = INIT.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("gh"), FAKE_GH).unwrap();
        fs::set_permissions(bin.join("gh"), fs::Permissions::from_mode(0o755)).unwrap();
        let home = dir.join("home");
        fs::create_dir_all(&home).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        // SAFETY: set once from this initializer while holding SERIAL.
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("FAKE_DIR", dir.join("state"));
            std::env::set_var("HOME", &home);
            std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
            std::env::set_var("XDG_DATA_HOME", home.join(".local/share"));
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("GIT_AUTHOR_NAME", "T");
            std::env::set_var("GIT_AUTHOR_EMAIL", "t@e.invalid");
            std::env::set_var("GIT_COMMITTER_NAME", "T");
            std::env::set_var("GIT_COMMITTER_EMAIL", "t@e.invalid");
        }
        dir.join("state")
    });
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).unwrap();
    (guard, dir.as_path())
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn git_env(dir: &Path, env: &[(&str, &str)], args: &[&str]) {
    let mut c = Command::new("git");
    c.args(args).current_dir(dir);
    for (k, v) in env {
        c.env(k, v);
    }
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Repo on main with develop, both pushed to a bare repo behind a github.com URL.
fn project_with_remote(remote_empty: bool) -> (tempfile::TempDir, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    git(d, &["config", "commit.gpgsign", "false"]);
    let bare = tempfile::tempdir().unwrap();
    git(bare.path(), &["init", "-q", "--bare", "-b", "main"]);
    git(
        d,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/tester/app.git",
        ],
    );
    git(
        d,
        &[
            "config",
            &format!("url.{}.insteadOf", bare.path().display()),
            "https://github.com/tester/app.git",
        ],
    );
    if !remote_empty {
        fs::write(d.join("app.txt"), "line 1\nline 2\nline 3\n").unwrap();
        fs::write(d.join(".gitignore"), "/target/\n").unwrap();
        git(d, &["add", "-A"]);
        git(d, &["commit", "-q", "-m", "initial"]);
        git(d, &["push", "-q", "-u", "origin", "main"]);
        git(d, &["remote", "set-head", "origin", "main"]);
        git(d, &["switch", "-q", "-c", "develop"]);
        git(d, &["push", "-q", "-u", "origin", "develop"]);
    }
    (tmp, bare)
}

/// develop changes line 2 one way, feature/x the other way.
fn conflicting_feature(d: &Path, push_feature: bool) {
    git(d, &["switch", "-q", "-c", "feature/x", "develop"]);
    fs::write(d.join("app.txt"), "line 1\nfeature change\nline 3\n").unwrap();
    git(d, &["commit", "-q", "-am", "feature"]);
    if push_feature {
        git(d, &["push", "-q", "-u", "origin", "feature/x"]);
    }
    git(d, &["switch", "-q", "develop"]);
    fs::write(d.join("app.txt"), "line 1\ndevelop change\nline 3\n").unwrap();
    git(d, &["commit", "-q", "-am", "develop"]);
    git(d, &["push", "-q", "origin", "develop"]);
    git(d, &["switch", "-q", "feature/x"]);
}

#[test]
fn merge_conflict_then_continue_and_abort_restores() {
    let (_g, _state) = fake();
    let (tmp, _bare) = project_with_remote(false);
    let d = tmp.path();
    conflicting_feature(d, true);
    let before = git(d, &["rev-parse", "HEAD"]);
    let ui = RecordingUi::answering(true);

    // Abort restores the branch exactly.
    let out = branches::update_from(&ui, d, "develop", UpdateMode::Merge).unwrap();
    assert_eq!(out.state, UpdateState::Conflicts);
    assert_eq!(out.conflicted, vec!["app.txt"]);
    let op = branches::in_progress(d).unwrap();
    assert_eq!(op.kind, UpdateMode::Merge);
    assert!(branches::update_from(&ui, d, "develop", UpdateMode::Merge).is_err());
    branches::abort_update(&ui, d).unwrap();
    assert!(branches::in_progress(d).is_none());
    assert_eq!(git(d, &["rev-parse", "HEAD"]), before);
    assert!(git(d, &["status", "--porcelain"]).is_empty());

    // Conflict -> Continue refused while markers remain -> resolve -> Continue.
    let out = branches::update_from(&ui, d, "develop", UpdateMode::Merge).unwrap();
    assert_eq!(out.state, UpdateState::Conflicts);
    let err = branches::continue_update(&ui, d).unwrap_err();
    assert!(format!("{err:#}").contains("conflict markers"), "{err:#}");
    fs::write(d.join("app.txt"), "line 1\nboth changes\nline 3\n").unwrap();
    let out = branches::continue_update(&ui, d).unwrap();
    assert_eq!(out.state, UpdateState::Updated);
    assert!(!out.needs_force_push);
    assert!(branches::in_progress(d).is_none());
    // A merge commit with two parents, pushable without force.
    assert_eq!(
        git(d, &["rev-list", "--parents", "-n", "1", "HEAD"])
            .split(' ')
            .count(),
        3
    );
    gp_git::push_named_branch(&ui, d, "feature/x", "develop").unwrap();
    assert_eq!(
        git(d, &["rev-parse", "HEAD"]),
        git(d, &["rev-parse", "refs/remotes/origin/feature/x"])
    );
    // Up to date afterwards.
    let again = branches::update_from(&ui, d, "develop", UpdateMode::Merge).unwrap();
    assert_eq!(again.state, UpdateState::UpToDate);
}

#[test]
fn rebase_rules_and_force_with_lease() {
    let (_g, _state) = fake();
    let (tmp, _bare) = project_with_remote(false);
    let d = tmp.path();
    // Shared branches are never rebased.
    git(d, &["switch", "-q", "develop"]);
    let check = branches::rebase_check(d, "develop", "main");
    assert!(!check.allowed && check.reason.unwrap().contains("shared"));

    conflicting_feature(d, true);
    let check = branches::rebase_check(d, "feature/x", "develop");
    assert!(check.allowed && check.pushed, "{check:?}");
    let ui = RecordingUi::answering(true);
    let out = branches::update_from(&ui, d, "develop", UpdateMode::Rebase).unwrap();
    assert_eq!(out.state, UpdateState::Conflicts);
    assert_eq!(branches::in_progress(d).unwrap().kind, UpdateMode::Rebase);
    fs::write(d.join("app.txt"), "line 1\nrebased\nline 3\n").unwrap();
    let out = branches::continue_update(&ui, d).unwrap();
    assert_eq!(out.state, UpdateState::Updated);
    assert!(out.needs_force_push, "{out:?}");
    assert_eq!(git(d, &["branch", "--show-current"]), "feature/x");
    // Linear history on top of develop.
    assert_eq!(
        git(d, &["rev-parse", "HEAD~1"]),
        git(d, &["rev-parse", "refs/remotes/origin/develop"])
    );
    // A normal push is refused (diverged); force-with-lease after the confirmation.
    assert!(branches::push_branch(&ui, d).is_err());
    let no = RecordingUi::answering(false);
    assert!(branches::force_push_rebased(&no, d).is_err());
    branches::force_push_rebased(&ui, d).unwrap();
    assert_eq!(
        git(d, &["rev-parse", "HEAD"]),
        git(d, &["ls-remote", "origin", "refs/heads/feature/x"])
            .split_whitespace()
            .next()
            .unwrap()
    );
    let kinds: Vec<_> = ui.confirmations().iter().map(|c| c.kind).collect();
    assert!(kinds.contains(&gitpilot_core::ConfirmKind::ForcePush));

    // Someone else's commit on the pushed branch: no rebase.
    git(d, &["switch", "-q", "-c", "feature/shared", "develop"]);
    fs::write(d.join("b.txt"), "x").unwrap();
    git(d, &["add", "b.txt"]);
    git_env(
        d,
        &[
            ("GIT_AUTHOR_EMAIL", "other@e.invalid"),
            ("GIT_AUTHOR_NAME", "O"),
        ],
        &["commit", "-q", "-m", "other"],
    );
    git(d, &["push", "-q", "-u", "origin", "feature/shared"]);
    let check = branches::rebase_check(d, "feature/shared", "develop");
    assert!(!check.allowed && check.reason.unwrap().contains("other@e.invalid"));
}

#[test]
fn stop_tracking_commits_through_the_gate_and_cancel_restores() {
    let (_g, _state) = fake();
    let (tmp, _bare) = project_with_remote(false);
    let d = tmp.path();
    fs::create_dir_all(d.join("node_modules/pkg")).unwrap();
    fs::write(d.join("node_modules/pkg/index.js"), "module.exports=1").unwrap();
    fs::write(d.join("test-secret.txt"), "not really a secret").unwrap();
    git(d, &["add", "-f", "node_modules", "test-secret.txt"]);
    git(d, &["commit", "-q", "-m", "oops"]);
    git(d, &["push", "-q", "origin", "develop"]);

    let s = untrack::suggestions(d).unwrap();
    assert_eq!(s[0].path, "node_modules");
    let items = vec!["node_modules/".to_owned(), "test-secret.txt".to_owned()];
    let plan = untrack::plan(d, &items).unwrap();
    assert_eq!(plan.file_count, 2);
    assert_eq!(plan.rules, vec!["node_modules/", "/test-secret.txt"]);
    assert!(plan.on_github);
    assert!(plan.gitignore_diff.contains("+node_modules/"));

    // "No" in the confirmation: index and .gitignore restored.
    let before_ignore = fs::read_to_string(d.join(".gitignore")).unwrap();
    let no = RecordingUi::answering(false);
    assert!(untrack::stop_tracking(&no, d, &items, "Stop tracking", false).is_err());
    assert_eq!(
        fs::read_to_string(d.join(".gitignore")).unwrap(),
        before_ignore
    );
    assert!(git(d, &["status", "--porcelain"]).is_empty());
    assert!(git(d, &["ls-files"]).contains("test-secret.txt"));

    let yes = RecordingUi::answering(true);
    let out = untrack::stop_tracking(&yes, d, &items, "Stop tracking", false).unwrap();
    assert!(out.committed && out.on_github);
    let tracked = git(d, &["ls-files"]);
    assert!(!tracked.contains("node_modules") && !tracked.contains("test-secret.txt"));
    assert!(d.join("node_modules/pkg/index.js").exists() && d.join("test-secret.txt").exists());
    assert!(
        git(d, &["status", "--porcelain"]).is_empty(),
        "rules ignore them"
    );
    assert!(yes.warnings().iter().any(|w| w.contains("history")));
    assert_eq!(
        yes.confirmations()[0].kind,
        gitpilot_core::ConfirmKind::StopTracking
    );
    // Untracked/unknown paths are refused.
    assert!(untrack::plan(d, &["nothing-here".into()]).is_err());
    assert!(untrack::plan(d, &["../x".into()]).is_err());
}

#[test]
fn squash_merged_branch_is_gone_and_local_copy_can_be_deleted() {
    let (_g, state) = fake();
    let (tmp, _bare) = project_with_remote(false);
    let d = tmp.path();
    git(d, &["switch", "-q", "-c", "feature/done", "develop"]);
    fs::write(d.join("f.txt"), "x").unwrap();
    git(d, &["add", "f.txt"]);
    git(d, &["commit", "-q", "-m", "done"]);
    git(d, &["push", "-q", "-u", "origin", "feature/done"]);
    let tip = git(d, &["rev-parse", "HEAD"]);
    // GitHub: squash-merged into develop and the branch deleted.
    git(d, &["switch", "-q", "develop"]);
    git(d, &["merge", "-q", "--squash", "feature/done"]);
    git(d, &["commit", "-q", "-m", "squash"]);
    git(d, &["push", "-q", "origin", "develop", ":feature/done"]);
    git(d, &["fetch", "-q", "--prune", "origin"]);
    let list = branches::list(d).unwrap();
    let b = list
        .branches
        .iter()
        .find(|b| b.name == "feature/done")
        .unwrap();
    assert!(b.gone && b.local && !b.remote, "{b:?}");

    // Without a merged PR for this exact tip: refused.
    let ui = RecordingUi::answering(true);
    let err = branches::delete_local(&ui, d, "feature/done").unwrap_err();
    assert!(format!("{err:#}").contains("not on GitHub"), "{err:#}");
    // With GitHub's merged PR (head = this tip): deleted after the confirmation.
    fs::write(
        state.join("merged.json"),
        format!("[{{\"headRefOid\":\"{tip}\"}}]"),
    )
    .unwrap();
    branches::delete_local(&ui, d, "feature/done").unwrap();
    assert!(!git(d, &["branch", "--list"]).contains("feature/done"));
    assert!(branches::delete_local(&ui, d, "develop").is_err());
}

#[test]
fn line_ending_only_changes_are_detected() {
    let (_g, _state) = fake();
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    fs::write(d.join("crlf.txt"), "a\r\nb\r\n").unwrap();
    fs::write(d.join("real.txt"), "x\n").unwrap();
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "init"]);
    fs::write(d.join(".gitattributes"), "* text eol=lf\n").unwrap();
    fs::remove_file(d.join(".git/index")).unwrap();
    git(d, &["reset", "-q"]);
    fs::write(d.join("real.txt"), "y\n").unwrap();
    let eol = gp_git::eol_only_changes(d).unwrap();
    assert_eq!(eol, vec!["crlf.txt"]);
    // The first status line keeps its leading status column (v0.5.0 trimmed it).
    let status = gp_git::status(d).unwrap();
    assert!(status.changes.starts_with(" M "), "{:?}", status.changes);
    let report = import::analyze(d).unwrap();
    assert!(
        report
            .checks
            .iter()
            .any(|c| c.id == "line_endings" && c.level == Level::Warn)
    );
    // real.txt + untracked .gitattributes are real changes.
    let dirty = report.checks.iter().find(|c| c.id == "dirty").unwrap();
    assert!(dirty.title.contains("2 uncommitted"), "{}", dirty.title);
    assert_eq!(
        import::add_gitattributes(d).unwrap(),
        None,
        "a * text rule exists"
    );
}

#[test]
fn pr_from_a_non_current_branch_pushes_it_without_force() {
    let (_g, _state) = fake();
    let (tmp, _bare) = project_with_remote(false);
    let d = tmp.path();
    git(d, &["switch", "-q", "-c", "feature/other", "develop"]);
    fs::write(d.join("o.txt"), "o").unwrap();
    git(d, &["add", "o.txt"]);
    git(d, &["commit", "-q", "-m", "other"]);
    git(d, &["switch", "-q", "develop"]);
    let ui = RecordingUi::default();
    let pushed = gp_git::push_named_branch(&ui, d, "feature/other", "develop").unwrap();
    assert_eq!(pushed.branch, "feature/other");
    assert_eq!(git(d, &["branch", "--show-current"]), "develop");
    assert_eq!(
        git(d, &["rev-parse", "feature/other"]),
        git(d, &["rev-parse", "refs/remotes/origin/feature/other"])
    );
    // GitHub's copy moved on (someone pushed): refused, never forced.
    git(d, &["switch", "-q", "feature/other"]);
    git(d, &["commit", "-q", "--allow-empty", "-m", "remote"]);
    git(d, &["push", "-q", "origin", "feature/other"]);
    git(d, &["reset", "-q", "--hard", "HEAD~1"]);
    git(d, &["commit", "-q", "--allow-empty", "-m", "local"]);
    git(d, &["switch", "-q", "develop"]);
    let err = gp_git::push_named_branch(&ui, d, "feature/other", "develop").unwrap_err();
    assert!(format!("{err:#}").contains("never force-pushes"), "{err:#}");
}

#[test]
fn empty_github_repository_routes_to_publish_into() {
    let (_g, _state) = fake();
    let (tmp, bare) = project_with_remote(true);
    let d = tmp.path();
    fs::write(d.join("index.html"), "<h1>hi</h1>").unwrap();
    assert_eq!(gp_git::remote_has_branches(d), Some(false));
    let report = import::analyze(d).unwrap();
    assert_eq!(report.route, ApplyRoute::PublishInto);
    let empty = report.checks.iter().find(|c| c.id == "empty_repo").unwrap();
    assert_eq!(empty.level, Level::Fail);
    assert!(!report.blocking, "publish-into resolves the ✗");
    let ui = RecordingUi::answering(true);
    let pushed = gp_git::publish_into_empty(&ui, d, "tester/app", false).unwrap();
    assert_eq!(pushed.branch, "main");
    assert!(!git(bare.path(), &["rev-parse", "refs/heads/main"]).is_empty());
    assert_eq!(gp_git::remote_has_branches(d), Some(true));
    // Not empty any more: refused.
    assert!(gp_git::publish_into_empty(&ui, d, "tester/app", false).is_err());
}

#[test]
fn committed_build_output_is_flagged() {
    let (_g, _state) = fake();
    let (tmp, _bare) = project_with_remote(false);
    let d = tmp.path();
    for f in ["dist/app.js", ".next/cache/x", "target/debug/app"] {
        let p = d.join(f);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, "x").unwrap();
    }
    git(d, &["add", "-f", "dist", ".next", "target"]);
    git(d, &["commit", "-q", "-m", "build output"]);
    let report = import::analyze(d).unwrap();
    let check = report
        .checks
        .iter()
        .find(|c| c.id == "build_output_tracked")
        .unwrap();
    assert_eq!(check.level, Level::Warn);
    let paths: Vec<&str> = report
        .tracked_build_output
        .iter()
        .map(|s| s.path.as_str())
        .collect();
    assert_eq!(paths, vec![".next", "dist", "target"]);
}

#[test]
fn registration_is_deduplicated_and_remove_never_touches_files() {
    let (_g, _state) = fake();
    let root = project::initialize_workspace().unwrap();
    let inside = root.join("Private/demo");
    fs::create_dir_all(&inside).unwrap();
    fs::write(inside.join("index.html"), "x").unwrap();
    // "Choose folder" on a workspace folder: listed once, as Private/demo.
    project::register(&inside).unwrap();
    project::register(&inside).unwrap();
    let all = project::all().unwrap();
    let hits: Vec<&String> = all
        .iter()
        .filter(|(_, p)| fs::canonicalize(p).ok() == fs::canonicalize(&inside).ok())
        .map(|(l, _)| l)
        .collect();
    assert_eq!(hits, vec!["private/demo"]);
    // External folder registered twice: one entry.
    let ext = tempfile::tempdir().unwrap();
    let ext_dir = ext.path().join("tool");
    fs::create_dir_all(&ext_dir).unwrap();
    let (a, _) = project::register(&ext_dir).unwrap();
    let (b, _) = project::register(&ext_dir).unwrap();
    assert_eq!(a, b);
    assert_eq!(
        project::all()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("registered/"))
            .count(),
        1
    );
    // Remove from GitPilot: workspace folder hidden, files untouched; re-adding lists it.
    assert_eq!(project::remove_from_list(&inside).unwrap(), "private/demo");
    assert!(!project::all().unwrap().contains_key("private/demo"));
    assert!(inside.join("index.html").exists());
    project::register(&inside).unwrap();
    assert!(project::all().unwrap().contains_key("private/demo"));
    project::remove_from_list(&ext_dir).unwrap();
    assert!(ext_dir.exists());
    assert_eq!(
        project::all()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("registered/"))
            .count(),
        0
    );
}

#[test]
fn ci_failure_details_from_gh() {
    let (_g, state) = fake();
    let (tmp, _bare) = project_with_remote(false);
    let d = tmp.path();
    fs::create_dir_all(d.join("src")).unwrap();
    fs::write(d.join("src/lib.rs"), "fn x() {}").unwrap();
    fs::write(
        state.join("run.json"),
        r#"{"databaseId":77,"url":"https://github.com/tester/app/actions/runs/77","conclusion":"failure","workflowName":"GitPilot CI","headBranch":"feature/x","jobs":[{"name":"build","conclusion":"failure","url":"u","steps":[{"name":"Test","conclusion":"failure","number":5}]}]}"#,
    )
    .unwrap();
    fs::write(
        state.join("run.log"),
        "build\tTest\t2026-11-20T10:00:00.0000000Z thread 'tests::t' panicked at /home/runner/work/app/app/src/lib.rs:1:4:\nbuild\tTest\t2026-11-20T10:00:00.0000000Z ##[error]Process completed with exit code 101.\n",
    )
    .unwrap();
    let f = ci_failures::failure_details(d, Some(77)).unwrap();
    assert_eq!(f.jobs[0].steps[0].name, "Test");
    assert_eq!(f.locations[0].file, "src/lib.rs");
    assert_eq!(f.locations[0].line, 1);
    assert!(f.locations[0].exists);
    assert_eq!(
        f.lines.last().unwrap().text,
        "Error: Process completed with exit code 101."
    );
}
