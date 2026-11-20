//! Branches, pull requests and releases against a local bare "GitHub" remote with a
//! fake `gh` on PATH (unix). Also: security-only pipeline for folders with nothing to build.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};

use gitpilot_core::branches;
use gitpilot_core::error::{self, Cancelled};
use gitpilot_core::import::{self, CiMode, Level};
use gitpilot_core::project::ProjectKind;
use gitpilot_core::ui::ConfirmKind;
use gitpilot_core::{RecordingUi, config, pipeline};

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
  "api -X PUT repos/tester/app/branches/main/protection --input -") cat > "$D/protection"; exit 0 ;;
  "pr create "*) echo "https://github.com/tester/app/pull/$(cat "$D/next-pr")"; exit 0 ;;
  "pr view "*) n=$(echo "$*" | cut -d' ' -f3); cat "$D/pr-$n.json"; exit 0 ;;
  "pr list "*) echo "[]"; exit 0 ;;
  "pr merge "*) exit 0 ;;
  "api repos/"*) echo "3d3c42e5aac5ba805825da76410c181273ba90b1"; exit 0 ;;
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
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        // SAFETY: set once from this initializer while holding SERIAL.
        unsafe {
            std::env::set_var("PATH", path);
            std::env::set_var("FAKE_DIR", dir.join("state"));
            std::env::set_var("GIT_AUTHOR_NAME", "T");
            std::env::set_var("GIT_AUTHOR_EMAIL", "t@e.invalid");
            std::env::set_var("GIT_COMMITTER_NAME", "T");
            std::env::set_var("GIT_COMMITTER_EMAIL", "t@e.invalid");
        }
        dir.join("state")
    });
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("next-pr"), "21").unwrap();
    (guard, dir.as_path())
}

fn calls(dir: &Path) -> String {
    fs::read_to_string(dir.join("calls")).unwrap_or_default()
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

/// Managed static project on main, pushed to a bare repo behind a github.com origin URL.
fn project() -> (tempfile::TempDir, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    git(d, &["config", "commit.gpgsign", "false"]);
    fs::write(d.join("index.html"), "<h1>x</h1>").unwrap();
    pipeline::init_with(&RecordingUi::default(), d, false, false, &|_| {
        Ok("3d3c42e5aac5ba805825da76410c181273ba90b1".into())
    })
    .unwrap();
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "initial"]);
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
    git(d, &["push", "-q", "-u", "origin", "main"]);
    git(d, &["remote", "set-head", "origin", "main"]);
    (tmp, bare)
}

fn pr_json(n: u64, head: &str, base: &str, conclusion: &str) -> String {
    let status = if conclusion.is_empty() {
        "IN_PROGRESS"
    } else {
        "COMPLETED"
    };
    format!(
        r#"{{"number":{n},"url":"https://github.com/tester/app/pull/{n}","state":"OPEN","title":"t","headRefName":"{head}","baseRefName":"{base}","mergeable":"MERGEABLE","statusCheckRollup":[{{"__typename":"CheckRun","name":"ci","status":"{status}","conclusion":"{conclusion}","detailsUrl":"u"}}]}}"#
    )
}

#[test]
fn setup_develop_creates_pushes_and_protects_main() {
    let (_g, dir) = fake();
    let (p, bare) = project();
    let main_before = git(bare.path(), &["rev-parse", "main"]);
    let out = branches::setup_develop(&RecordingUi::answering(true), p.path()).unwrap();
    assert!(out.created && out.protected, "{:?}", out.notes);
    assert_eq!(git(p.path(), &["branch", "--show-current"]), "develop");
    // develop on GitHub = main + one GitPilot commit (CI on develop); main untouched.
    assert_eq!(git(bare.path(), &["rev-parse", "main"]), main_before);
    assert_eq!(git(bare.path(), &["rev-parse", "develop~1"]), main_before);
    let changed = git(bare.path(), &["diff", "--name-only", "main", "develop"]);
    assert_eq!(changed, ".github/workflows/gitpilot.yml\ngitpilot.toml");
    let yaml = git(
        bare.path(),
        &["show", "develop:.github/workflows/gitpilot.yml"],
    );
    assert!(yaml.contains("      - 'main'\n      - 'develop'"), "{yaml}");
    assert_eq!(
        config::read_pipeline(p.path()).unwrap().integration_branch,
        "develop"
    );
    let protection = fs::read_to_string(dir.join("protection")).unwrap();
    assert!(protection.contains(r#""required_approving_review_count":0"#));
    assert!(protection.contains(r#""allow_force_pushes":false"#));
    assert!(git(p.path(), &["status", "--porcelain"]).is_empty());
    let list = branches::list(p.path()).unwrap();
    assert!(list.has_develop);
    assert_eq!(list.branches[0].name, "main");
    assert_eq!(list.branches[1].name, "develop");
    assert!(list.branches[1].current && list.branches[1].protected && list.branches[1].remote);
}

#[test]
fn feature_branch_pr_and_merge_policy() {
    let (_g, dir) = fake();
    let (p, bare) = project();
    branches::setup_develop(&RecordingUi::answering(true), p.path()).unwrap();
    let ui = RecordingUi::answering(true);
    let b = branches::create(&ui, p.path(), "feature/login", Some("develop"), true).unwrap();
    assert!(b.current && b.local && b.remote);
    assert!(!git(bare.path(), &["rev-parse", "feature/login"]).is_empty());
    assert!(
        branches::create(&ui, p.path(), "feature/login", None, false).is_err(),
        "exists"
    );
    assert!(branches::create(&ui, p.path(), "bad name", None, false).is_err());

    // Dirty tree -> no PR.
    fs::write(p.path().join("index.html"), "<h1>changed</h1>").unwrap();
    assert!(branches::open_pr(&ui, p.path(), "develop", None, None).is_err());
    git(p.path(), &["commit", "-q", "-am", "login page"]);

    fs::write(
        dir.join("pr-21.json"),
        pr_json(21, "feature/login", "develop", ""),
    )
    .unwrap();
    let pr = branches::open_pr(&ui, p.path(), "develop", None, None).unwrap();
    assert_eq!(pr.number, 21);
    assert!(calls(dir).contains("pr create --repo tester/app --base develop --head feature/login --title feature/login → develop"));
    // Pushed before the PR: the commit is on GitHub.
    assert_eq!(
        git(bare.path(), &["rev-parse", "feature/login"]),
        git(p.path(), &["rev-parse", "HEAD"])
    );

    // Pending checks -> refused before any prompt.
    let ui = RecordingUi::answering(true);
    assert!(
        branches::merge_pr(&ui, p.path(), 21)
            .unwrap_err()
            .to_string()
            .contains("still running")
    );
    assert!(ui.confirmations().is_empty());
    // Green: "no" cancels; "yes" squash-merges and deletes the feature branch.
    fs::write(
        dir.join("pr-21.json"),
        pr_json(21, "feature/login", "develop", "SUCCESS"),
    )
    .unwrap();
    let no = RecordingUi::answering(false);
    assert!(
        error::find::<Cancelled>(&branches::merge_pr(&no, p.path(), 21).unwrap_err()).is_some()
    );
    assert_eq!(no.confirmations()[0].kind, ConfirmKind::MergePr);
    let out = branches::merge_pr(&RecordingUi::answering(true), p.path(), 21).unwrap();
    assert_eq!(out.method, "squash");
    assert!(out.branch_deleted);
    assert!(calls(dir).contains("pr merge 21 --repo tester/app --squash --delete-branch"));

    // Release PR develop -> main: merge commit, develop never deleted.
    branches::switch(&RecordingUi::default(), p.path(), "develop").unwrap();
    fs::write(dir.join("next-pr"), "22").unwrap();
    fs::write(
        dir.join("pr-22.json"),
        pr_json(22, "develop", "main", "SUCCESS"),
    )
    .unwrap();
    let release = branches::open_pr(&RecordingUi::default(), p.path(), "main", None, None).unwrap();
    assert!(calls(dir).contains("--title Release: develop → main"));
    assert_eq!(release.number, 22);
    let out = branches::merge_pr(&RecordingUi::answering(true), p.path(), release.number).unwrap();
    assert_eq!(out.method, "merge");
    assert!(!out.branch_deleted);
    let log = calls(dir);
    assert!(log.contains("pr merge 22 --repo tester/app --merge"));
    assert!(!log.contains("pr merge 22 --repo tester/app --merge --delete-branch"));
}

#[test]
fn switching_to_a_github_only_branch_tracks_it() {
    let (_g, _dir) = fake();
    let (p, bare) = project();
    // Someone else pushed "hotfix/1" to GitHub.
    let other = tempfile::tempdir().unwrap();
    git(
        other.path(),
        &["clone", "-q", &bare.path().display().to_string(), "c"],
    );
    let c = other.path().join("c");
    git(&c, &["switch", "-q", "-c", "hotfix/1"]);
    git(&c, &["commit", "-q", "--allow-empty", "-m", "hotfix"]);
    git(&c, &["push", "-q", "origin", "hotfix/1"]);
    branches::fetch(&RecordingUi::default(), p.path()).unwrap();
    let list = branches::list(p.path()).unwrap();
    let hotfix = list.branches.iter().find(|b| b.name == "hotfix/1").unwrap();
    assert!(hotfix.remote && !hotfix.local);
    branches::switch(&RecordingUi::default(), p.path(), "hotfix/1").unwrap();
    assert_eq!(
        git(
            p.path(),
            &["rev-parse", "--abbrev-ref", "hotfix/1@{upstream}"]
        ),
        "origin/hotfix/1"
    );
}

#[test]
fn folder_with_nothing_to_build_gets_a_security_only_pipeline() {
    let (_g, _dir) = fake();
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main"]);
    fs::write(d.join("README.txt"), "design package\n").unwrap();
    fs::write(d.join("drawing.pdf"), [0u8, 1, 2, 3]).unwrap();
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "design"]);
    let report = import::analyze(d).unwrap();
    assert!(!report.blocking, "{:?}", report.failed());
    let tech = report.checks.iter().find(|c| c.id == "technology").unwrap();
    assert_eq!(tech.level, Level::Warn);
    assert!(tech.title.contains("security-only"));
    let proposal = import::propose_with(&RecordingUi::default(), d, CiMode::SideBySide, &|_| {
        Ok("3d3c42e5aac5ba805825da76410c181273ba90b1".into())
    })
    .unwrap();
    assert!(proposal.config_toml.contains("kind = \"other\""));
    let yaml = proposal.workflow_yaml.unwrap();
    assert!(yaml.contains("Nothing to build"));
    assert!(yaml.contains("  security:\n    name: Security scan"));
    assert!(yaml.contains("gitleaks"));
    let _ = ProjectKind::Other;
}

#[test]
fn folder_not_in_git_env_files_judged_by_gitignore_and_fixed_by_rules() {
    let (_g, _dir) = fake();
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    fs::write(d.join("package.json"), r#"{"name":"gla","scripts":{"build":"next build","lint":"eslint"},"dependencies":{"next":"16.0.0"}}"#).unwrap();
    fs::write(d.join("package-lock.json"), "{}").unwrap();
    fs::write(d.join(".gitignore"), "/node_modules\r\n/.next/\r\n").unwrap();
    fs::write(d.join(".env"), "DATABASE_URL=postgres://u:p4ss@db/x\n").unwrap();
    fs::write(d.join(".env.local"), "X=1\n").unwrap();
    fs::write(d.join(".en"), "").unwrap();
    fs::write(
        d.join(".env.example"),
        "DATABASE_URL=postgres://admin:Kx82mmq1@localhost/x\n",
    )
    .unwrap();
    fs::create_dir_all(d.join("node_modules/next")).unwrap();
    fs::write(d.join("node_modules/next/.env"), "X=1\n").unwrap();
    fs::create_dir_all(d.join("build")).unwrap();
    fs::write(d.join("build/script.js"), "console.log(1)\n").unwrap();

    let report = import::analyze(d).unwrap();
    let env = report
        .checks
        .iter()
        .find(|c| c.id == "tracked_env")
        .unwrap();
    assert_eq!(env.level, Level::Fail);
    // node_modules is ignored, so only the project's own files count.
    assert_eq!(env.title, "2 not ignored .env file(s): .env, .env.local");
    assert!(
        env.detail
            .as_deref()
            .unwrap()
            .contains("Add GitPilot's .gitignore rules")
    );
    assert!(report.blocking);
    let look = report
        .checks
        .iter()
        .find(|c| c.id == "env_lookalike")
        .unwrap();
    assert_eq!(look.level, Level::Warn);
    assert_eq!(look.title, "Possible misnamed .env file(s): .en");

    let added = import::add_gitignore_rules(d).unwrap();
    assert!(added.iter().any(|r| r == ".env") && added.iter().any(|r| r == "!.env.example"));
    assert!(
        !added.iter().any(|r| r == "build/"),
        "build/ exists: not ignored blindly"
    );
    let text = fs::read_to_string(d.join(".gitignore")).unwrap();
    assert!(text.starts_with("/node_modules\r\n/.next/\r\n\r\n# GitPilot baseline"));
    assert!(
        !text.replace("\r\n", "").contains('\n'),
        "CRLF kept: {text:?}"
    );
    assert!(
        import::add_gitignore_rules(d).unwrap().is_empty(),
        "idempotent"
    );

    let report = import::analyze(d).unwrap();
    assert!(report.checks.iter().all(|c| c.id != "tracked_env"));
    assert!(!report.blocking, "{:?}", report.failed());
    // .env.example stays and is still scanned (MEDIUM warning, not blocking).
    assert!(
        report
            .secret_findings
            .iter()
            .all(|f| f.file.as_deref() != Some(".env"))
    );
    assert!(
        report
            .secret_findings
            .iter()
            .any(|f| f.file.as_deref() == Some(".env.example"))
    );
    assert!(
        !d.join(".git").exists(),
        "analysis never touches the folder"
    );
}

#[test]
fn prisma_postgres_app_gets_a_throwaway_ci_database_and_random_build_secrets() {
    let (_g, _dir) = fake();
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    fs::write(d.join("package.json"), r#"{"name":"shop","scripts":{"build":"next build","lint":"eslint"},"dependencies":{"next":"16.0.0","@prisma/client":"6.19.3"}}"#).unwrap();
    fs::write(d.join("package-lock.json"), "{}").unwrap();
    fs::create_dir_all(d.join("prisma/migrations/1_init")).unwrap();
    fs::write(d.join("prisma/schema.prisma"), "generator client {\n  provider = \"prisma-client-js\"\n}\n\ndatasource db {\n  provider  = \"postgresql\"\n  url       = env(\"DATABASE_URL\")\n  directUrl = env(\"DIRECT_URL\")\n}\n\nmodel A {\n  url String\n}\n").unwrap();
    fs::write(d.join(".env.example"), "DATABASE_URL=\"postgresql://USER:PASSWORD@HOST/db\"\nAUTH_SECRET=\"\"\n# NOT_SECRET_COMMENT=1\nRESEND_API_KEY=\"\"\n").unwrap();
    let pin = |_: &str| Ok("3d3c42e5aac5ba805825da76410c181273ba90b1".to_owned());
    pipeline::init_with(&RecordingUi::default(), d, false, false, &pin).unwrap();
    let ci = config::read_pipeline(d).unwrap().ci.unwrap();
    assert_eq!(ci.database, "postgres");
    assert_eq!(ci.database_env, ["DATABASE_URL", "DIRECT_URL"]);
    assert_eq!(
        ci.before_build,
        ["npx prisma generate", "npx prisma migrate deploy"]
    );
    assert_eq!(ci.random_env, ["AUTH_SECRET"]);
    let toml = fs::read_to_string(d.join("gitpilot.toml")).unwrap();
    assert!(toml.contains("[ci]\ndatabase = \"postgres\""), "{toml}");
    let yaml = fs::read_to_string(d.join(".github/workflows/gitpilot.yml")).unwrap();
    fs::write("/tmp/al/prisma.yml", &yaml).ok();
    let ci_job = yaml.split("\n  security:").next().unwrap();
    assert!(ci_job.contains("    services:\n      postgres:\n        image: postgres:17-alpine\n"));
    assert!(ci_job.contains("POSTGRES_HOST_AUTH_METHOD: trust"));
    assert!(ci_job.contains("      DATABASE_URL: 'postgresql://ci@localhost:5432/app'\n      DIRECT_URL: 'postgresql://ci@localhost:5432/app'\n"));
    let install = ci_job.find("Install dependencies").unwrap();
    let secrets = ci_job
        .find("echo \"AUTH_SECRET=$(openssl rand -hex 32)\" >> \"$GITHUB_ENV\"")
        .unwrap();
    let generate = ci_job.find("run: 'npx prisma generate'").unwrap();
    let migrate = ci_job.find("run: 'npx prisma migrate deploy'").unwrap();
    let build = ci_job.find("run: npm run build").unwrap();
    assert!(install < secrets && secrets < generate && generate < migrate && migrate < build);
    // No credentials in the generated workflow for GitPilot's own scan to trip over.
    assert!(gitpilot_core::secrets::scan_text("gitpilot.yml", &yaml).is_empty());

    // Old gitpilot.toml without [ci]: resync detects once and records it.
    // Drop every [ci] / [ci.*] table.
    let mut keep = true;
    let old: String = toml
        .lines()
        .filter(|l| {
            if l.starts_with('[') {
                keep = !(l.starts_with("[ci]") || l.starts_with("[ci."));
            }
            keep
        })
        .map(|l| format!("{l}\n"))
        .collect();
    fs::write(d.join("gitpilot.toml"), old).unwrap();
    assert!(config::read_pipeline(d).unwrap().ci.is_none());
    let ui = RecordingUi::default();
    pipeline::resync(&ui, d).unwrap();
    assert_eq!(
        config::read_pipeline(d).unwrap().ci.unwrap().database,
        "postgres"
    );

    // Hand-edited values are validated before anything is written.
    let mut bad = config::read_pipeline(d).unwrap();
    bad.ci
        .as_mut()
        .unwrap()
        .env
        .insert("X".into(), "${{ secrets.GITHUB_TOKEN }}".into());
    config::write_pipeline(d, &bad).unwrap();
    assert!(pipeline::resync(&RecordingUi::default(), d).is_err());
    bad.ci.as_mut().unwrap().env.clear();
    bad.ci.as_mut().unwrap().database = "mongo".into();
    config::write_pipeline(d, &bad).unwrap();
    assert!(pipeline::resync(&RecordingUi::default(), d).is_err());
}

#[test]
fn projects_without_a_database_get_an_empty_ci_section_and_unchanged_jobs() {
    let (_g, _dir) = fake();
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    fs::write(d.join("index.html"), "<h1>x</h1>").unwrap();
    let pin = |_: &str| Ok("3d3c42e5aac5ba805825da76410c181273ba90b1".to_owned());
    pipeline::init_with(&RecordingUi::default(), d, false, false, &pin).unwrap();
    let yaml = fs::read_to_string(d.join(".github/workflows/gitpilot.yml")).unwrap();
    assert!(!yaml.contains("services:") && !yaml.contains("    env:\n"));
    assert!(config::read_pipeline(d).unwrap().ci.unwrap().is_empty());
}

#[test]
fn pr_from_a_branch_that_is_not_checked_out() {
    let (_g, dir) = fake();
    let (p, bare) = project();
    branches::setup_develop(&RecordingUi::answering(true), p.path()).unwrap();
    let ui = RecordingUi::answering(true);
    branches::create(&ui, p.path(), "feature/side", Some("develop"), false).unwrap();
    fs::write(p.path().join("side.txt"), "side").unwrap();
    git(p.path(), &["add", "side.txt"]);
    git(p.path(), &["commit", "-q", "-m", "side"]);
    let tip = git(p.path(), &["rev-parse", "HEAD"]);
    branches::switch(&ui, p.path(), "develop").unwrap();
    // Uncommitted work on develop does not block a PR from another branch.
    fs::write(p.path().join("scratch.txt"), "wip").unwrap();
    fs::write(
        dir.join("pr-21.json"),
        pr_json(21, "feature/side", "develop", ""),
    )
    .unwrap();
    let pr = branches::open_pr(&ui, p.path(), "develop", None, Some("feature/side")).unwrap();
    assert_eq!(pr.head, "feature/side");
    assert!(calls(dir).contains("--head feature/side"));
    assert_eq!(git(bare.path(), &["rev-parse", "feature/side"]), tip);
    assert_eq!(git(p.path(), &["branch", "--show-current"]), "develop");
    assert!(branches::open_pr(&ui, p.path(), "develop", None, Some("develop")).is_err());
    assert!(branches::open_pr(&ui, p.path(), "develop", None, Some("feature/none")).is_err());
}
