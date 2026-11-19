use std::process::Command;

fn run(args: &[&str]) -> String {
    let exe = env!("CARGO_BIN_EXE_gitpilot");
    let output = Command::new(exe)
        .args(args)
        .output()
        .expect("start gitpilot");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn help_lists_main_commands() {
    let help = run(&["--help"]);
    assert!(help.contains("auth"));
    assert!(help.contains("pipeline"));
    assert!(help.contains("publish"));
}

#[test]
fn nested_help_lists_login() {
    let help = run(&["auth", "--help"]);
    assert!(help.contains("login"));
    assert!(help.contains("switch"));
}

fn run_failing(args: &[&str]) -> (String, String) {
    let exe = env!("CARGO_BIN_EXE_gitpilot");
    let output = Command::new(exe)
        .args(args)
        .output()
        .expect("start gitpilot");
    assert!(!output.status.success(), "expected failure: {args:?}");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git")
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn version_matches_workspace() {
    let out = run(&["--version"]);
    assert_eq!(
        out.trim(),
        format!("gitpilot {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn scan_gate_failure_prints_report_then_error() {
    let tmp = tempfile::tempdir().unwrap();
    // Built at runtime so this source file holds no complete fake credential.
    let key = format!("AKIA{}", "QWERTYUIOPASDFGH");
    std::fs::write(tmp.path().join("app.py"), format!("KEY = '{key}'\n")).unwrap();
    let path = tmp.path().to_string_lossy().into_owned();
    let (stdout, stderr) = run_failing(&[
        "scan",
        "--path",
        &path,
        "--only",
        "secrets",
        "--no-history",
        "--no-docker",
    ]);
    assert!(stdout.contains("GitPilot security scan:"));
    // builtin or (when installed natively) gitleaks reports it; dedupe keeps one.
    assert!(stdout.contains("app.py:1"), "{stdout}");
    assert!(stdout.contains("Gate (fail on HIGH and above): FAILED"));
    assert!(stderr.contains("Error: Security gate failed: findings at or above HIGH"));
}

#[test]
fn push_secret_gate_blocks_and_unstages_in_terminal() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "T"]);
    git(dir, &["config", "user.email", "t@example.invalid"]);
    let key = format!("AKIA{}", "QWERTYUIOPASDFGH");
    std::fs::write(dir.join("app.py"), format!("KEY = '{key}'\n")).unwrap();
    let path = dir.to_string_lossy().into_owned();
    let (stdout, stderr) = run_failing(&["push", "--path", &path, "-m", "x", "--yes"]);
    assert!(stdout.contains("Staged changes:"));
    assert!(stderr.contains("Secret scan of staged files:"));
    assert!(stderr.contains("BLOCK app.py:1"));
    assert!(stderr.contains("Unstaged the files GitPilot staged"));
    assert!(stderr.contains("Error: 1 secret(s) found in staged files"));
    let staged = Command::new("git")
        .args(["diff", "--cached", "--name-only"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(staged.stdout.is_empty());
}
