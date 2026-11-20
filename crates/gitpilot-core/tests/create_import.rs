//! Phase 4 flows: `project new --template` and `project import`, driven through
//! `RecordingUi` with real git, local bare "GitHub" remotes and a fake `gh` on PATH.
//! Unix only (the fake gh is a shell script); Windows runs the unit tests.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};

use gitpilot_core::error::{self, Cancelled, MissingScope, SecretsBlocked};
use gitpilot_core::import::{
    self, ChecksState, CiMode, ImportBlocked, ImportOutcome, ImportRequest, Level,
};
use gitpilot_core::project::ProjectKind;
use gitpilot_core::scaffold::{self, NewProjectRequest, Template};
use gitpilot_core::ui::{ConfirmKind, Event, StepKind};
use gitpilot_core::{RecordingUi, Visibility, git, pipeline};

const SHA: &str = "3d3c42e5aac5ba805825da76410c181273ba90b1";

/// Fake `gh`: state + call log live in $FAKE_GH_DIR.
const FAKE_GH: &str = r#"#!/bin/sh
D="$FAKE_GH_DIR"
echo "$*" >> "$D/calls"
case "$1 $2" in
  "--version "*) echo "gh version 2.89.0"; exit 0 ;;
  "auth status")
    case "$*" in
      *--help*) echo "  --json fields   Output JSON"; exit 0 ;;
      *--json*) printf '{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"tester","tokenSource":"keyring","scopes":"%s","gitProtocol":"https"}]}}\n' "$(cat "$D/scopes")"; exit 0 ;;
      *) exit 0 ;;
    esac ;;
  "auth setup-git") exit 0 ;;
  "api user") echo "tester"; exit 0 ;;
  "api repos/"*) echo "3d3c42e5aac5ba805825da76410c181273ba90b1"; exit 0 ;;
  "repo view")
    case "$3" in
      --json) echo '{"nameWithOwner":"tester/app","isPrivate":true,"defaultBranchRef":{"name":"main"},"url":"https://github.com/tester/app"}'; exit 0 ;;
      *) exit 1 ;;
    esac ;;
  "repo create")
    # gh repo create OWNER/NAME --private --source DIR --remote origin
    src=""; prev=""
    for a in "$@"; do [ "$prev" = "--source" ] && src="$a"; prev="$a"; done
    git init -q --bare -b main "$D/created.git" && git -C "$src" remote add origin "$D/created.git"; exit $? ;;
  "pr create") echo "https://github.com/tester/app/pull/7"; exit 0 ;;
  "pr view") cat "$D/pr.json"; exit 0 ;;
  "pr merge") echo "merged" > "$D/merged"; exit 0 ;;
  "pr list") echo '[{"number":7}]'; exit 0 ;;
esac
echo "fake gh: unhandled $*" >&2
exit 2
"#;

struct Fake {
    dir: PathBuf,
}

static FAKE: OnceLock<Fake> = OnceLock::new();
static SERIAL: Mutex<()> = Mutex::new(());

/// One test at a time (shared fake gh state); returns the reset fake dir.
fn fake() -> (MutexGuard<'static, ()>, &'static Path) {
    let guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let fake = FAKE.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap().keep();
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("gh"), FAKE_GH).unwrap();
        fs::set_permissions(bin.join("gh"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        // SAFETY: set once, before any test thread of this binary spawns children,
        // and only from this initializer (guarded by SERIAL + OnceLock).
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("FAKE_GH_DIR", &dir);
            std::env::set_var("GIT_AUTHOR_NAME", "GitPilot Test");
            std::env::set_var("GIT_AUTHOR_EMAIL", "test@example.invalid");
            std::env::set_var("GIT_COMMITTER_NAME", "GitPilot Test");
            std::env::set_var("GIT_COMMITTER_EMAIL", "test@example.invalid");
        }
        Fake { dir }
    });
    reset(&fake.dir);
    (guard, &fake.dir)
}

fn reset(dir: &Path) {
    for f in ["calls", "merged", "pr.json"] {
        let _ = fs::remove_file(dir.join(f));
    }
    let _ = fs::remove_dir_all(dir.join("created.git"));
    set_scopes(dir, "gist, read:org, repo, workflow");
}

fn set_scopes(dir: &Path, scopes: &str) {
    fs::write(dir.join("scopes"), scopes).unwrap();
}

fn calls(dir: &Path) -> String {
    fs::read_to_string(dir.join("calls")).unwrap_or_default()
}

fn git_out(dir: &Path, args: &[&str]) -> String {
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

fn resolve(_: &str) -> anyhow::Result<String> {
    Ok(SHA.to_owned())
}

fn request(name: &str, template: Template) -> NewProjectRequest {
    NewProjectRequest {
        name: name.to_owned(),
        template,
        visibility: Visibility::Private,
        publish: false,
        yes: false,
        develop: false,
    }
}

// ------------------------------------------------------------------ project new

#[test]
fn every_bundled_template_creates_a_committed_managed_project() {
    let (_g, _dir) = fake();
    let parent = tempfile::tempdir().unwrap();
    for template in Template::ALL.into_iter().filter(|t| *t != Template::Nextjs) {
        let name = format!("demo-{template}");
        let ui = RecordingUi::default();
        let result = scaffold::create_in(&ui, &request(&name, template), parent.path(), &resolve)
            .unwrap_or_else(|e| panic!("{template}: {e:#}"));
        let path = &result.path;
        assert_eq!(result.kind, template.kind());
        assert_eq!(git_out(path, &["branch", "--show-current"]), "main");
        assert_eq!(git_out(path, &["rev-list", "--count", "HEAD"]), "1");
        assert!(
            git_out(path, &["status", "--porcelain"]).is_empty(),
            "{template}: clean tree"
        );
        for file in [
            "README.md",
            ".gitignore",
            ".gitattributes",
            "gitpilot.toml",
            ".github/workflows/gitpilot.yml",
        ] {
            assert!(
                result.files.iter().any(|f| f == file),
                "{template}: {file} committed"
            );
        }
        let yaml = fs::read_to_string(path.join(".github/workflows/gitpilot.yml")).unwrap();
        assert!(yaml.starts_with(pipeline::MANAGED_MARKER), "{template}");
        assert!(yaml.contains(&format!("actions/checkout@{SHA} # v7")));
        assert!(!yaml.contains("@v7\n"), "{template}: pinned");
        assert!(result.pins.iter().all(|p| p.sha.is_some()));
        assert!(ui.has(|e| matches!(
            e,
            Event::StepFinished {
                kind: StepKind::Scaffold,
                ok: true,
                ..
            }
        )));
        assert!(ui.has(|e| matches!(
            e,
            Event::StepFinished {
                kind: StepKind::SecretScanStaged,
                ok: true,
                ..
            }
        )));
        assert!(ui.confirmations().is_empty());
        assert!(!calls(_dir).contains("repo create"));
    }
    let rust = parent.path().join("demo-rust");
    assert!(
        fs::read_to_string(rust.join("Cargo.toml"))
            .unwrap()
            .contains("name = \"demo-rust\"")
    );
    assert!(rust.join("Cargo.lock").is_file());
    let py = parent.path().join("demo-python");
    assert!(py.join("src/demo_python/__init__.py").is_file());
    assert!(
        fs::read_to_string(py.join("tests/test_greeting.py"))
            .unwrap()
            .contains("from demo_python import")
    );
    let node = parent.path().join("demo-node-ts");
    assert!(
        fs::read_to_string(node.join("package-lock.json"))
            .unwrap()
            .contains("\"name\": \"demo-node-ts\"")
    );
}

#[test]
fn new_project_never_overwrites_and_validates_names() {
    let (_g, _dir) = fake();
    let parent = tempfile::tempdir().unwrap();
    fs::create_dir(parent.path().join("taken")).unwrap();
    fs::write(parent.path().join("taken/keep.txt"), "mine").unwrap();
    let ui = RecordingUi::default();
    let err = scaffold::create_in(
        &ui,
        &request("taken", Template::Rust),
        parent.path(),
        &resolve,
    )
    .unwrap_err();
    assert!(err.to_string().contains("never overwrites"), "{err}");
    assert_eq!(
        fs::read_to_string(parent.path().join("taken/keep.txt")).unwrap(),
        "mine"
    );
    for bad in ["../x", "-x", "a b", ""] {
        assert!(
            scaffold::create_in(&ui, &request(bad, Template::Rust), parent.path(), &resolve)
                .is_err()
        );
    }
}

#[test]
fn publish_without_workflow_scope_fails_before_creating_anything() {
    let (_g, dir) = fake();
    set_scopes(dir, "gist, read:org, repo");
    let parent = tempfile::tempdir().unwrap();
    let mut req = request("scoped", Template::Static);
    req.publish = true;
    let err = scaffold::create_in(&RecordingUi::answering(true), &req, parent.path(), &resolve)
        .unwrap_err();
    let missing = error::find::<MissingScope>(&err).expect("typed MissingScope");
    assert_eq!(missing.scope, "workflow");
    assert!(!parent.path().join("scoped").exists());
    assert!(!calls(dir).contains("repo create"));
}

#[test]
fn publish_creates_private_repository_and_pushes_main() {
    let (_g, dir) = fake();
    let parent = tempfile::tempdir().unwrap();
    let mut req = request("pub-demo", Template::Rust);
    req.publish = true;
    req.yes = true;
    let result = scaffold::create_in(
        &RecordingUi::answering(false),
        &req,
        parent.path(),
        &resolve,
    )
    .unwrap();
    let published = result.published.expect("published");
    assert_eq!(published.repository, "tester/pub-demo");
    assert!(calls(dir).contains("repo create tester/pub-demo --private"));
    let remote = dir.join("created.git");
    let files = git_out(&remote, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(files.contains(".github/workflows/gitpilot.yml"));
    assert!(files.contains("Cargo.lock"));
}

// ------------------------------------------------------------------ import fixtures

fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git_out(d, &["init", "-q", "-b", "main"]);
    git_out(d, &["config", "commit.gpgsign", "false"]);
    git_out(d, &["config", "core.autocrlf", "false"]);
    for (path, text) in files {
        let full = d.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    git_out(d, &["add", "-A", "-f"]);
    git_out(d, &["commit", "-q", "-m", "initial"]);
    tmp
}

/// origin = https://github.com/tester/app.git (rewritten to a local bare repo).
fn with_github_origin(d: &Path) -> tempfile::TempDir {
    let bare = tempfile::tempdir().unwrap();
    git_out(bare.path(), &["init", "-q", "--bare", "-b", "main"]);
    git_out(
        d,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/tester/app.git",
        ],
    );
    let key = format!("url.{}.insteadOf", bare.path().display());
    git_out(d, &["config", &key, "https://github.com/tester/app.git"]);
    git_out(d, &["push", "-q", "-u", "origin", "main"]);
    git_out(d, &["remote", "set-head", "origin", "main"]);
    bare
}

const NEXT_PKG: &str = r#"{"name":"web","scripts":{"dev":"next dev","build":"next build","lint":"eslint","test":"vitest run"},"dependencies":{"next":"16.4.6","react":"19.3.0"}}"#;

#[test]
fn health_report_for_fixture_repositories() {
    let (_g, _dir) = fake();
    let next = repo_with(&[
        ("package.json", NEXT_PKG),
        ("package-lock.json", "{}"),
        (".gitignore", "node_modules/\n"),
    ]);
    let r = import::analyze(next.path()).unwrap();
    assert_eq!(r.technology, Some(ProjectKind::Node));
    assert_eq!(r.framework.as_deref(), Some("Next.js"));
    assert_eq!(r.package_manager.as_deref(), Some("npm"));
    let names: Vec<&str> = r.scripts.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["lint", "test", "build"]);
    assert!(!r.blocking, "{:?}", r.failed());
    assert_eq!(
        r.route,
        import::ApplyRoute::Publish,
        "no origin -> publish route"
    );
    assert!(r.gitignore_suggestions.contains(&".env".to_owned()));

    let rust = repo_with(&[
        (
            "Cargo.toml",
            "[package]\nname = \"x\"\n[dependencies]\naxum = \"0.8\"\n",
        ),
        ("src/main.rs", "fn main() {}\n#[test]\nfn t() {}\n"),
    ]);
    let r = import::analyze(rust.path()).unwrap();
    assert_eq!(r.framework.as_deref(), Some("Axum"));
    assert!(
        r.checks
            .iter()
            .any(|c| c.id == "lockfile" && c.level == Level::Warn)
    );
    assert!(
        r.checks
            .iter()
            .any(|c| c.id == "tests" && c.level == Level::Ok)
    );

    let py = repo_with(&[
        (
            "pyproject.toml",
            "[project]\nname='p'\ndependencies=['fastapi']\n",
        ),
        ("app.py", "x = 1\n"),
    ]);
    let r = import::analyze(py.path()).unwrap();
    assert_eq!(r.framework.as_deref(), Some("FastAPI"));
    assert!(
        r.checks
            .iter()
            .any(|c| c.id == "tests" && c.level == Level::Warn)
    );

    let mono = repo_with(&[
        ("package.json", r#"{"name":"m","workspaces":["apps/*"]}"#),
        ("pnpm-workspace.yaml", "packages: ['apps/*']\n"),
        ("apps/a/package.json", "{}"),
        ("pnpm-lock.yaml", ""),
    ]);
    let r = import::analyze(mono.path()).unwrap();
    assert!(r.monorepo.iter().any(|m| m == "pnpm-workspace.yaml"));
    assert!(
        r.checks
            .iter()
            .any(|c| c.id == "monorepo" && c.level == Level::Warn)
    );
    assert!(!r.blocking);

    let ci = repo_with(&[
        ("index.html", "<h1>x</h1>"),
        (".github/workflows/ci.yml", "name: ci\non: push\n"),
    ]);
    let r = import::analyze(ci.path()).unwrap();
    assert_eq!(r.workflows.len(), 1);
    assert!(!r.workflows[0].managed);

    let env = repo_with(&[("index.html", "x"), (".env", "TOKEN=1\n")]);
    let r = import::analyze(env.path()).unwrap();
    assert!(r.blocking);
    assert!(
        r.checks
            .iter()
            .any(|c| c.id == "tracked_env" && c.level == Level::Fail)
    );

    let dirty = repo_with(&[("index.html", "x")]);
    fs::write(dirty.path().join("index.html"), "changed").unwrap();
    let r = import::analyze(dirty.path()).unwrap();
    assert!(
        r.checks
            .iter()
            .any(|c| c.id == "dirty" && c.level == Level::Fail)
    );

    let secret = repo_with(&[
        ("index.html", "x"),
        (
            "settings.py",
            &format!("KEY = '{}{}'\n", "AKIA", "QWERTYUIOPASDFGH"),
        ),
    ]);
    let r = import::analyze(secret.path()).unwrap();
    assert!(
        r.checks
            .iter()
            .any(|c| c.id == "secrets" && c.level == Level::Fail)
    );
    assert_eq!(r.secret_findings[0].file.as_deref(), Some("settings.py"));

    // Analysis is read-only: nothing new in the folder, nothing staged.
    let before = git_out(next.path(), &["status", "--porcelain", "--ignored"]);
    import::analyze(next.path()).unwrap();
    assert_eq!(
        git_out(next.path(), &["status", "--porcelain", "--ignored"]),
        before
    );
}

fn pr_json(head: &str, conclusion: &str) -> String {
    format!(
        r#"{{"number":7,"url":"https://github.com/tester/app/pull/7","state":"OPEN","title":"Add GitPilot CI/CD","headRefName":"{head}","baseRefName":"main","mergeable":"MERGEABLE","statusCheckRollup":[{{"__typename":"CheckRun","name":"ci","workflowName":"GitPilot CI/CD","status":"COMPLETED","conclusion":"{conclusion}","detailsUrl":"https://github.com/tester/app/actions/runs/1"}}]}}"#
    )
}

fn import_request(path: &Path, mode: CiMode) -> ImportRequest {
    ImportRequest {
        path: path.to_path_buf(),
        mode,
        visibility: None,
        yes: false,
    }
}

#[test]
fn side_by_side_import_opens_a_pr_with_only_gitpilot_files() {
    let (_g, dir) = fake();
    fs::write(dir.join("pr.json"), pr_json("gitpilot/setup", "")).unwrap();
    let repo = repo_with(&[
        ("package.json", NEXT_PKG),
        ("package-lock.json", "{}"),
        (".github/workflows/ci.yml", "name: ci\non: push\n"),
        (".gitignore", "node_modules/\n"),
    ]);
    let d = repo.path();
    let bare = with_github_origin(d);
    let main_before = git_out(bare.path(), &["rev-parse", "main"]);
    let ui = RecordingUi::answering(true);

    let outcome =
        import::apply_with(&ui, &import_request(d, CiMode::SideBySide), &resolve).unwrap();

    let ImportOutcome::PullRequest {
        pr,
        base,
        files,
        deletions,
        ..
    } = outcome
    else {
        panic!("expected PR route")
    };
    assert_eq!(pr.number, 7);
    assert_eq!(base, "main");
    assert_eq!(
        files,
        [
            "gitpilot.toml",
            ".github/workflows/gitpilot.yml",
            ".gitignore"
        ]
    );
    assert!(deletions.is_empty());
    // Default branch untouched on the remote; the branch holds exactly GitPilot's files.
    assert_eq!(git_out(bare.path(), &["rev-parse", "main"]), main_before);
    let changed = git_out(
        bare.path(),
        &["diff", "--name-status", "main", "gitpilot/setup"],
    );
    assert_eq!(
        changed,
        "A\t.github/workflows/gitpilot.yml\nM\t.gitignore\nA\tgitpilot.toml"
    );
    // Missing baseline rules travel in the PR; existing lines are kept.
    let ignore = git_out(bare.path(), &["show", "gitpilot/setup:.gitignore"]);
    assert!(
        ignore.starts_with("node_modules/\n\n# GitPilot baseline"),
        "{ignore}"
    );
    assert!(ignore.contains("\n.env\n") && ignore.contains("\n!.env.example\n"));
    assert_eq!(
        git_out(bare.path(), &["rev-parse", "gitpilot/setup~1"]),
        main_before
    );
    // The user is back on main with a clean tree; the files are not in their checkout.
    assert_eq!(git_out(d, &["branch", "--show-current"]), "main");
    assert!(git_out(d, &["status", "--porcelain"]).is_empty());
    assert!(!d.join("gitpilot.toml").exists());
    assert_eq!(
        fs::read_to_string(d.join(".gitignore")).unwrap(),
        "node_modules/\n"
    );
    let log = calls(dir);
    assert!(
        log.contains("pr create --repo tester/app --base main --head gitpilot/setup"),
        "{log}"
    );
    assert_eq!(ui.confirmations()[0].kind, ConfirmKind::CommitAndPush);
    assert!(ui.has(|e| matches!(e, Event::PullRequestOpened { number: 7, .. })));
    assert!(ui.has(|e| matches!(e, Event::StagedFiles { files } if files.len() == 3)));
    let yaml = git_out(
        bare.path(),
        &["show", "gitpilot/setup:.github/workflows/gitpilot.yml"],
    );
    assert!(yaml.starts_with(pipeline::MANAGED_MARKER));
    let toml = git_out(bare.path(), &["show", "gitpilot/setup:gitpilot.toml"]);
    assert!(
        toml.contains(&pipeline::content_hash(&format!("{yaml}\n"))),
        "hash of the committed workflow"
    );

    // A second import refuses: the branch exists.
    let err =
        import::apply_with(&ui, &import_request(d, CiMode::SideBySide), &resolve).unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
}

#[test]
fn take_over_removes_only_workflow_files_and_keep_writes_no_workflow() {
    let (_g, dir) = fake();
    fs::write(dir.join("pr.json"), pr_json("gitpilot/setup", "")).unwrap();
    let repo = repo_with(&[
        ("index.html", "<h1>x</h1>"),
        (".github/workflows/ci.yml", "name: ci\n"),
        (".github/workflows/deploy.yaml", "name: d\n"),
        (".github/dependabot.yml", "version: 2\n"),
    ]);
    let bare = with_github_origin(repo.path());
    import::apply_with(
        &RecordingUi::answering(true),
        &import_request(repo.path(), CiMode::TakeOver),
        &resolve,
    )
    .unwrap();
    let changed = git_out(
        bare.path(),
        &["diff", "--name-status", "main", "gitpilot/setup"],
    );
    assert_eq!(
        changed,
        "D\t.github/workflows/ci.yml\nD\t.github/workflows/deploy.yaml\nA\t.github/workflows/gitpilot.yml\nA\t.gitignore\nA\tgitpilot.toml"
    );

    reset(dir);
    fs::write(dir.join("pr.json"), pr_json("gitpilot/setup", "")).unwrap();
    let repo = repo_with(&[
        ("index.html", "<h1>x</h1>"),
        (".github/workflows/ci.yml", "name: ci\n"),
    ]);
    let bare = with_github_origin(repo.path());
    set_scopes(dir, "repo, read:org"); // keep mode writes no workflow: no scope needed
    import::apply_with(
        &RecordingUi::answering(true),
        &import_request(repo.path(), CiMode::Keep),
        &resolve,
    )
    .unwrap();
    assert_eq!(
        git_out(
            bare.path(),
            &["diff", "--name-status", "main", "gitpilot/setup"]
        ),
        "A\t.gitignore\nA\tgitpilot.toml"
    );
}

#[test]
fn dirty_tree_env_secrets_and_missing_scope_are_refused_without_changes() {
    let (_g, dir) = fake();
    // Dirty tree: clear message, no branch.
    let repo = repo_with(&[("index.html", "x")]);
    let bare = with_github_origin(repo.path());
    fs::write(repo.path().join("index.html"), "work in progress").unwrap();
    let err = import::apply_with(
        &RecordingUi::answering(true),
        &import_request(repo.path(), CiMode::SideBySide),
        &resolve,
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("uncommitted change(s). Commit or stash them first"),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("index.html")).unwrap(),
        "work in progress"
    );
    assert!(git_out(repo.path(), &["branch", "--list", "gitpilot/setup"]).is_empty());

    // Tracked .env: typed ImportBlocked.
    let env = repo_with(&[("index.html", "x"), (".env.production", "A=1\n")]);
    with_github_origin(env.path());
    let err = import::apply_with(
        &RecordingUi::answering(true),
        &import_request(env.path(), CiMode::SideBySide),
        &resolve,
    )
    .unwrap_err();
    let blocked = error::find::<ImportBlocked>(&err).expect("typed ImportBlocked");
    assert!(blocked.failed.iter().any(|c| c.id == "tracked_env"));

    // Missing workflow scope: MissingScope before any branch/commit/push.
    set_scopes(dir, "gist, read:org, repo");
    let clean = repo_with(&[("index.html", "x")]);
    let clean_bare = with_github_origin(clean.path());
    let err = import::apply_with(
        &RecordingUi::answering(true),
        &import_request(clean.path(), CiMode::SideBySide),
        &resolve,
    )
    .unwrap_err();
    assert!(error::find::<MissingScope>(&err).is_some(), "{err}");
    assert!(git_out(clean.path(), &["branch", "--list", "gitpilot/setup"]).is_empty());
    assert!(git_out(clean_bare.path(), &["branch", "--list", "gitpilot/setup"]).is_empty());
    assert!(!calls(dir).contains("pr create"));
    drop(bare);
}

#[test]
fn cancelled_commit_rolls_back_the_setup_branch() {
    let (_g, dir) = fake();
    let repo = repo_with(&[("index.html", "x")]);
    let bare = with_github_origin(repo.path());
    let err = import::apply_with(
        &RecordingUi::answering(false),
        &import_request(repo.path(), CiMode::SideBySide),
        &resolve,
    )
    .unwrap_err();
    assert!(error::find::<Cancelled>(&err).is_some());
    assert_eq!(git_out(repo.path(), &["branch", "--show-current"]), "main");
    assert!(git_out(repo.path(), &["status", "--porcelain"]).is_empty());
    assert!(
        !repo.path().join(".gitignore").exists(),
        "created .gitignore removed"
    );
    assert!(git_out(repo.path(), &["branch", "--list", "gitpilot/setup"]).is_empty());
    assert!(git_out(bare.path(), &["branch", "--list", "gitpilot/setup"]).is_empty());
    assert!(!calls(dir).contains("pr create"));
}

#[test]
fn merge_requires_green_checks_and_a_confirmation() {
    let (_g, dir) = fake();
    let repo = repo_with(&[("index.html", "x")]);
    with_github_origin(repo.path());
    // Pending -> refused before any prompt.
    fs::write(
        dir.join("pr.json"),
        pr_json("gitpilot/setup", "").replace("COMPLETED", "IN_PROGRESS"),
    )
    .unwrap();
    let ui = RecordingUi::answering(true);
    let err = import::merge(&ui, repo.path(), 7).unwrap_err();
    assert!(err.to_string().contains("still running"), "{err}");
    assert!(ui.confirmations().is_empty());
    // Not GitPilot's branch -> refused.
    fs::write(dir.join("pr.json"), pr_json("feature/x", "SUCCESS")).unwrap();
    assert!(import::merge(&ui, repo.path(), 7).is_err());
    // Green: "no" cancels, "yes" merges with squash + delete-branch.
    fs::write(dir.join("pr.json"), pr_json("gitpilot/setup", "SUCCESS")).unwrap();
    let pr = import::pr_status(repo.path(), 7).unwrap();
    assert_eq!(pr.checks_state, ChecksState::Success);
    let no = RecordingUi::answering(false);
    assert!(error::find::<Cancelled>(&import::merge(&no, repo.path(), 7).unwrap_err()).is_some());
    assert_eq!(no.confirmations()[0].kind, ConfirmKind::MergePr);
    assert!(!dir.join("merged").exists());
    import::merge(&RecordingUi::answering(true), repo.path(), 7).unwrap();
    assert!(calls(dir).contains("pr merge 7 --repo tester/app --squash --delete-branch"));
}

#[test]
fn publish_route_for_a_folder_without_git() {
    let (_g, dir) = fake();
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("site");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("index.html"), "<h1>x</h1>").unwrap();
    let report = import::analyze(&folder).unwrap();
    assert_eq!(report.route, import::ApplyRoute::Publish);
    assert!(!report.blocking, "{:?}", report.failed());
    let outcome = import::apply_with(
        &RecordingUi::answering(true),
        &import_request(&folder, CiMode::SideBySide),
        &resolve,
    )
    .unwrap();
    let ImportOutcome::Publish { result, .. } = outcome else {
        panic!("publish route")
    };
    assert_eq!(result.repository, "tester/site");
    assert!(calls(dir).contains("--private"));
    let files = git_out(
        &dir.join("created.git"),
        &["ls-tree", "-r", "--name-only", "main"],
    );
    assert!(files.contains("gitpilot.toml") && files.contains(".github/workflows/gitpilot.yml"));
}

#[test]
fn push_of_workflow_changes_without_scope_fails_before_commit() {
    let (_g, dir) = fake();
    set_scopes(dir, "gist, read:org, repo");
    let repo = repo_with(&[("index.html", "x")]);
    let _bare = with_github_origin(repo.path());
    let head = git_out(repo.path(), &["rev-parse", "HEAD"]);
    fs::create_dir_all(repo.path().join(".github/workflows")).unwrap();
    fs::write(repo.path().join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
    let ui = RecordingUi::answering(true);
    let err = git::push_changes(&ui, repo.path(), "add ci", false).unwrap_err();
    let missing = error::find::<MissingScope>(&err).expect("typed MissingScope");
    assert_eq!(missing.account, "tester");
    assert!(
        err.to_string()
            .contains("gh auth refresh -h github.com -s workflow")
    );
    assert_eq!(
        git_out(repo.path(), &["rev-parse", "HEAD"]),
        head,
        "no commit"
    );
    assert!(
        git_out(repo.path(), &["diff", "--cached", "--name-only"]).is_empty(),
        "nothing staged"
    );
    assert!(ui.confirmations().is_empty());
    // Other changes still push without asking gh for scopes.
    fs::remove_file(repo.path().join(".github/workflows/ci.yml")).unwrap();
    fs::write(repo.path().join("index.html"), "y").unwrap();
    let before = calls(dir).matches("--json hosts").count();
    git::push_changes(&ui, repo.path(), "edit", false).unwrap();
    assert_eq!(calls(dir).matches("--json hosts").count(), before);
    let _ = SecretsBlocked::new(vec![], false);
}
