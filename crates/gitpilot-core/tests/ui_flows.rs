//! Engine flows driven through `RecordingUi`: no terminal, no GitHub, real git.

use std::fs;
use std::path::Path;
use std::process::Command;

use gitpilot_core::error::{self, Cancelled, SecretsBlocked};
use gitpilot_core::ui::{ChildPurpose, ConfirmKind, Event, SecretScope, StepKind};
use gitpilot_core::{RecordingUi, git, scan};

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A repository with one initial commit (and identity/signing set locally).
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    run_git(dir, &["init", "-q", "-b", "main"]);
    run_git(dir, &["config", "user.name", "GitPilot Test"]);
    run_git(dir, &["config", "user.email", "test@example.invalid"]);
    run_git(dir, &["config", "commit.gpgsign", "false"]);
    run_git(dir, &["config", "core.autocrlf", "false"]);
    fs::write(dir.join("README.md"), "# test\n").unwrap();
    fs::write(dir.join(".gitignore"), "/target/\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "initial"]);
    tmp
}

/// A bare repository used as `origin`, with the initial commit pushed.
fn with_bare_origin(dir: &Path) -> tempfile::TempDir {
    let bare = tempfile::tempdir().unwrap();
    run_git(bare.path(), &["init", "-q", "--bare", "-b", "main"]);
    let url = bare.path().to_string_lossy().into_owned();
    run_git(dir, &["remote", "add", "origin", &url]);
    run_git(dir, &["push", "-q", "-u", "origin", "main"]);
    bare
}

fn staged(dir: &Path) -> String {
    run_git(dir, &["diff", "--cached", "--name-only"])
}

// Assembled at runtime so no complete fake credential appears in this file.
fn fake_aws_key() -> String {
    format!("AKIA{}", "QWERTYUIOPASDFGH")
}

#[test]
fn secret_in_staged_file_blocks_before_any_prompt_and_unstages() {
    let tmp = repo();
    let dir = tmp.path();
    fs::write(
        dir.join("settings.py"),
        format!("KEY = '{}'\n", fake_aws_key()),
    )
    .unwrap();
    let ui = RecordingUi::answering(true);

    let err = git::push_changes(&ui, dir, "add settings", false).unwrap_err();

    let blocked = error::find::<SecretsBlocked>(&err).expect("typed SecretsBlocked");
    assert!(!blocked.in_history);
    assert_eq!(blocked.blocking, 1);
    assert_eq!(blocked.findings[0].rule, "aws-access-key-id");
    assert!(
        err.to_string()
            .starts_with("1 secret(s) found in staged files")
    );
    assert!(ui.confirmations().is_empty(), "gate runs before the prompt");
    assert!(ui.has(|e| matches!(
        e,
        Event::SecretFindings {
            scope: SecretScope::StagedFiles,
            blocking: 1,
            ..
        }
    )));
    assert!(ui.has(|e| matches!(e, Event::Unstaged)));
    assert_eq!(staged(dir), "", "GitPilot's staging was undone");
    assert!(dir.join("settings.py").exists(), "working tree untouched");
}

#[test]
fn medium_secret_findings_warn_but_do_not_block() {
    let tmp = repo();
    let dir = tmp.path();
    fs::write(
        dir.join("db.env.txt"),
        format!("URL=postgres://app:{}@db/app\n", "S3cr3tPw"),
    )
    .unwrap();
    run_git(dir, &["add", "-A"]);
    let ui = RecordingUi::default();
    scan::gate_staged(&ui, dir).unwrap();
    assert!(ui.has(|e| matches!(
        e,
        Event::SecretFindings { blocking: 0, findings, .. } if findings.len() == 1
    )));
}

#[test]
fn cancel_at_confirmation_unstages_and_returns_cancelled() {
    let tmp = repo();
    let dir = tmp.path();
    fs::write(dir.join("notes.txt"), "hello\n").unwrap();
    let ui = RecordingUi::answering(false);

    let err = git::push_changes(&ui, dir, "notes", false).unwrap_err();

    assert!(error::find::<Cancelled>(&err).is_some());
    assert_eq!(err.to_string(), "Cancelled: no changes published.");
    let asked = ui.confirmations();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].kind, ConfirmKind::CommitAndPush);
    assert_eq!(asked[0].prompt, "Commit these staged changes and push?");
    assert!(ui.has(|e| matches!(e, Event::StagedFiles { files } if files == &["notes.txt"])));
    assert!(ui.has(|e| matches!(e, Event::Unstaged)));
    assert_eq!(staged(dir), "");
    assert_eq!(run_git(dir, &["rev-list", "--count", "HEAD"]), "1");
}

#[test]
fn changes_the_user_staged_themselves_are_left_staged_on_cancel() {
    let tmp = repo();
    let dir = tmp.path();
    fs::write(dir.join("mine.txt"), "mine\n").unwrap();
    run_git(dir, &["add", "mine.txt"]);
    let ui = RecordingUi::answering(false);
    assert!(git::push_changes(&ui, dir, "x", false).is_err());
    assert!(!ui.has(|e| matches!(e, Event::Unstaged)));
    assert_eq!(staged(dir), "mine.txt");
}

#[test]
fn push_to_local_bare_remote_commits_and_pushes() {
    let tmp = repo();
    let dir = tmp.path();
    let bare = with_bare_origin(dir);
    fs::write(dir.join("README.md"), "# test\n\nchanged\n").unwrap();
    let ui = RecordingUi::answering(true);

    let outcome = git::push_changes(&ui, dir, "README change", false).unwrap();

    assert!(outcome.committed);
    assert_eq!(outcome.branch, "main");
    assert_eq!(ui.confirmations().len(), 1);
    let pushed = run_git(bare.path(), &["log", "-1", "--format=%s", "main"]);
    assert_eq!(pushed, "README change");
    for kind in [
        StepKind::Stage,
        StepKind::SecretScanStaged,
        StepKind::Commit,
        StepKind::Fetch,
        StepKind::Push,
    ] {
        assert!(
            ui.has(|e| matches!(e, Event::StepFinished { kind: k, ok: true, .. } if *k == kind)),
            "{kind:?} finished ok"
        );
    }
    // git ran through the Ui hook, not behind its back.
    assert!(
        ui.children()
            .iter()
            .any(|c| c.purpose == ChildPurpose::Git && c.args[0] == "push")
    );

    // Nothing new: no prompt, an info note, still pushes (no-op).
    let ui = RecordingUi::answering(false);
    let again = git::push_changes(&ui, dir, "nothing", false).unwrap();
    assert!(!again.committed);
    assert!(ui.confirmations().is_empty());
    assert!(ui.has(|e| matches!(e, Event::StagedFiles { files } if files.is_empty())));
    assert!(ui.has(|e| matches!(
        e,
        Event::Info { message } if message.starts_with("No new changes. Checking remote")
    )));
}

#[test]
fn yes_skips_the_commit_confirmation() {
    let tmp = repo();
    let dir = tmp.path();
    let _bare = with_bare_origin(dir);
    fs::write(dir.join("a.txt"), "a\n").unwrap();
    let ui = RecordingUi::answering(false);
    git::push_changes(&ui, dir, "a", true).unwrap();
    assert!(ui.confirmations().is_empty());
}

#[test]
fn diverged_remote_is_never_force_pushed() {
    let tmp = repo();
    let dir = tmp.path();
    let bare = with_bare_origin(dir);
    // Someone else pushes to the remote.
    let other = tempfile::tempdir().unwrap();
    let url = bare.path().to_string_lossy().into_owned();
    run_git(other.path(), &["clone", "-q", &url, "."]);
    run_git(other.path(), &["config", "user.name", "Other"]);
    run_git(other.path(), &["config", "user.email", "o@example.invalid"]);
    run_git(other.path(), &["config", "commit.gpgsign", "false"]);
    fs::write(other.path().join("other.txt"), "x\n").unwrap();
    run_git(other.path(), &["add", "-A"]);
    run_git(other.path(), &["commit", "-q", "-m", "other"]);
    run_git(other.path(), &["push", "-q"]);

    fs::write(dir.join("mine.txt"), "y\n").unwrap();
    let ui = RecordingUi::answering(true);
    let err = git::push_changes(&ui, dir, "mine", false).unwrap_err();
    assert!(err.to_string().contains("never force-push"));
    assert_eq!(
        run_git(bare.path(), &["log", "-1", "--format=%s", "main"]),
        "other"
    );
}

fn gitleaks_installed() -> bool {
    Command::new("gitleaks")
        .arg("version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[test]
fn history_gate_blocks_secret_in_unpushed_commit() {
    let tmp = repo();
    let dir = tmp.path();
    let bare = with_bare_origin(dir);
    // Secret committed and then "removed": still in the unpushed history.
    fs::write(dir.join("cfg.txt"), format!("k={}\n", fake_aws_key())).unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "add cfg"]);
    fs::remove_file(dir.join("cfg.txt")).unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "remove cfg"]);
    let ui = RecordingUi::answering(true);

    let result = git::push_changes(&ui, dir, "nothing new", false);

    if !gitleaks_installed() {
        // Without native gitleaks the history gate is skipped with a note (v0.2.1 behaviour).
        assert!(result.is_ok());
        assert!(ui.has(|e| matches!(
            e,
            Event::Info { message } if message.starts_with("Note: install gitleaks")
        )));
        eprintln!("gitleaks not installed: history gate block not exercised");
        return;
    }
    let err = result.unwrap_err();
    let blocked = error::find::<SecretsBlocked>(&err).expect("typed SecretsBlocked");
    assert!(blocked.in_history);
    assert!(err.to_string().contains("commits about to be pushed"));
    assert!(ui.has(|e| matches!(
        e,
        Event::SecretFindings {
            scope: SecretScope::UnpushedCommits,
            ..
        }
    )));
    assert_eq!(
        run_git(bare.path(), &["log", "-1", "--format=%s", "main"]),
        "initial",
        "nothing was pushed"
    );
}

#[test]
fn sync_fetches_origin_only_once() {
    let tmp = repo();
    let dir = tmp.path();
    let _bare = with_bare_origin(dir);
    let ui = RecordingUi::default();
    let outcome = git::sync(&ui, dir).unwrap();
    assert_eq!(outcome.branch, "main");
    let fetches = ui
        .events()
        .iter()
        .filter(|e| {
            matches!(
                e,
                Event::StepStarted {
                    kind: StepKind::Fetch,
                    ..
                }
            )
        })
        .count();
    assert_eq!(fetches, 1, "v0.4.0 fetched twice");
    assert!(ui.has(|e| matches!(
        e,
        Event::StepFinished {
            kind: StepKind::Push,
            ok: true,
            ..
        }
    )));
}
