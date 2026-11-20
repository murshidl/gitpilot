//! Connect-a-server + deploy environments, with fake `ssh`, `ssh-keygen`,
//! `ssh-keyscan` and `gh` on PATH (unix), plus the generated deploy script run for real
//! against fake `docker` / `curl` (deploy, health check, rollback, history).
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, MutexGuard, OnceLock};

use gitpilot_core::config::{self, EnvironmentConfig, PipelineConfig};
use gitpilot_core::deploy::{self, AddEnvironment};
use gitpilot_core::error::{self, Cancelled};
use gitpilot_core::project::ProjectKind;
use gitpilot_core::servers::{self, ConnectMethod, Server};
use gitpilot_core::ui::{ConfirmKind, StepKind};
use gitpilot_core::{Event, RecordingUi, pipeline};

const TOKEN: &str = "AREGTOKEN0123456789ABCDEFGHIJ";
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

const FAKE_SSH: &str = r#"#!/bin/sh
D="$FAKE_DIR"
echo "ssh $*" >> "$D/calls"
n=$(ls "$D" | grep -c '^stdin-' || true)
cat > "$D/stdin-$n"
if grep -q 'echo "os=$(uname -s)"' "$D/stdin-$n"; then
  cat "$D/check.out"
  [ -f "$D/runner-installed" ] && echo "runner=tester-app"
  exit 0
fi
if grep -q 'config.sh --unattended' "$D/stdin-$n"; then touch "$D/runner-installed"; echo "GITPILOT_RUNNER=service"; exit 0; fi
if grep -q 'authorized_keys' "$D/stdin-$n"; then echo "deploy key installed"; exit 0; fi
exit 3
"#;

const FAKE_KEYGEN: &str = r#"#!/bin/sh
echo "ssh-keygen $*" >> "$FAKE_DIR/calls"
f=""; prev=""
for a in "$@"; do [ "$prev" = "-f" ] && f="$a"; prev="$a"; done
echo "$f" > "$FAKE_DIR/keyfile"
# Header assembled at runtime so no key block appears in this source file.
printf -- '-----BEGIN OPENSSH %s-----\nFAKEPRIVATEKEYBODY\n-----END OPENSSH %s-----\n' 'PRIVATE KEY' 'PRIVATE KEY' > "$f"
echo "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakePublicKey gitpilot-deploy" > "$f.pub"
"#;

const FAKE_KEYSCAN: &str = r##"#!/bin/sh
echo "ssh-keyscan $*" >> "$FAKE_DIR/calls"
echo "# comment"
echo "prod.example.com ssh-ed25519 AAAAHOSTKEY"
"##;

const FAKE_GH: &str = r#"#!/bin/sh
D="$FAKE_DIR"
echo "gh $*" >> "$D/calls"
case "$*" in
  "--version") echo "gh version 2.104.0"; exit 0 ;;
  "auth status --active --hostname github.com") exit 0 ;;
  "auth status --help") echo "--json"; exit 0 ;;
  *"auth status"*"--json hosts"*) echo '{"hosts":{"github.com":[{"login":"tester","active":true,"scopes":"repo, read:org, workflow"}]}}'; exit 0 ;;
  "api user --jq .login") echo "tester"; exit 0 ;;
  "api user --jq .id") echo "4242"; exit 0 ;;
  "repo view --json nameWithOwner --jq .nameWithOwner") echo "tester/app"; exit 0 ;;
  "repo view --json nameWithOwner,isPrivate,defaultBranchRef,url")
    printf '{"nameWithOwner":"tester/app","isPrivate":%s,"defaultBranchRef":{"name":"main"},"url":"https://github.com/tester/app"}\n' "$(cat "$D/private")"; exit 0 ;;
  "api repos/actions/runner/releases/latest")
    cat <<EOF
{"tag_name":"v2.330.0","assets":[{"name":"actions-runner-linux-x64-2.330.0.tar.gz","browser_download_url":"https://github.com/actions/runner/releases/download/v2.330.0/actions-runner-linux-x64-2.330.0.tar.gz","digest":"sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}]}
EOF
    exit 0 ;;
  "api -X POST repos/tester/app/actions/runners/registration-token") echo '{"token":"AREGTOKEN0123456789ABCDEFGHIJ","expires_at":"x"}'; exit 0 ;;
  "api -X PUT repos/tester/app/environments/"*)
    cat > "$D/env-body-$(echo "$*" | sed 's#.*/environments/\([a-z0-9-]*\).*#\1#')"
    if [ -f "$D/env-unsupported" ]; then echo "HTTP 404: Not Found" >&2; exit 1; fi
    exit 0 ;;
  "secret set "*) name="$3"; cat > "$D/secret-$name"; exit 0 ;;
  "variable set "*) exit 0 ;;
  "workflow run "*) exit 0 ;;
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
        for (name, body) in [
            ("ssh", FAKE_SSH),
            ("ssh-keygen", FAKE_KEYGEN),
            ("ssh-keyscan", FAKE_KEYSCAN),
            ("gh", FAKE_GH),
        ] {
            fs::write(bin.join(name), body).unwrap();
            fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
        }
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
    fs::write(dir.join("private"), "true").unwrap();
    fs::write(
        dir.join("check.out"),
        "os=Linux\narch=x86_64\ndistro=Ubuntu 24.04\ndocker=28.1.1\ncompose=2.35.1\ncurl=yes\nsudo=passwordless\ndeploy_dir=writable\n",
    )
    .unwrap();
    (guard, dir.as_path())
}

fn calls(dir: &Path) -> String {
    fs::read_to_string(dir.join("calls")).unwrap_or_default()
}

fn stdin_with(dir: &Path, needle: &str) -> String {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("stdin-"))
        .collect();
    entries.sort_by_key(|e| e.file_name());
    entries
        .iter()
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .find(|t| t.contains(needle))
        .unwrap_or_else(|| panic!("no ssh stdin containing {needle}"))
}

fn server(method: ConnectMethod, host: &str) -> Server {
    Server {
        host: host.into(),
        user: "deploy".into(),
        port: 22,
        method,
        deploy_dir: "/opt/gitpilot".into(),
    }
}

/// A managed docker project in a git repo.
fn project() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    fs::write(d.join("Dockerfile"), "FROM python:3.13-slim\nUSER nobody\n").unwrap();
    Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(d)
        .status()
        .unwrap();
    pipeline::init_with(&RecordingUi::default(), d, false, false, &|_| {
        Ok("3d3c42e5aac5ba805825da76410c181273ba90b1".into())
    })
    .unwrap();
    tmp
}

#[test]
fn test_connection_is_key_only_and_reports_readiness() {
    let (_g, dir) = fake();
    let ui = RecordingUi::default();
    let check = servers::check(&ui, "uat", &server(ConnectMethod::Runner, "uat.internal")).unwrap();
    assert!(check.ready(), "{:?}", check.problems);
    assert_eq!(check.docker, "28.1.1");
    let log = calls(dir);
    assert!(log.contains("ssh -o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new -p 22 -- deploy@uat.internal sh -s"), "{log}");
    assert!(stdin_with(dir, "uname -s").contains("deploy_dir=writable"));
    assert!(ui.has(|e| matches!(
        e,
        Event::StepFinished {
            kind: StepKind::Server,
            ok: true,
            ..
        }
    )));

    fs::write(
        dir.join("check.out"),
        "os=Linux\narch=x86_64\ndocker=no-access\ncompose=missing\ncurl=yes\n",
    )
    .unwrap();
    let ui = RecordingUi::default();
    let bad = servers::check(&ui, "uat", &server(ConnectMethod::Runner, "uat.internal")).unwrap();
    assert!(!bad.ready());
    assert!(
        ui.warnings()
            .iter()
            .any(|w| w.contains("usermod -aG docker"))
    );
}

#[test]
fn runner_install_is_verified_and_the_token_never_hits_argv() {
    let (_g, dir) = fake();
    let ui = RecordingUi::default();
    let result = servers::install_runner(
        &ui,
        "uat",
        &server(ConnectMethod::Runner, "uat.internal"),
        "tester/app",
        true,
    )
    .unwrap();
    assert_eq!(result.label, "gitpilot-uat");
    assert!(result.service);
    let script = stdin_with(dir, "config.sh");
    assert!(script.contains(&format!("TOKEN='{TOKEN}'")));
    assert!(script.contains(&format!("{DIGEST}  runner.tar.gz' | sha256sum -c -")));
    assert!(!calls(dir).contains(TOKEN), "token must not be in any argv");
    assert!(
        !format!("{:?}", ui.children()).contains(TOKEN),
        "nor in recorded commands"
    );
    assert!(
        !format!("{:?}", ui.events()).contains(TOKEN),
        "nor in events"
    );
    // Public repositories never get a self-hosted runner.
    let err = servers::install_runner(
        &ui,
        "uat",
        &server(ConnectMethod::Runner, "uat.internal"),
        "tester/app",
        false,
    )
    .unwrap_err();
    assert!(err.to_string().contains("public"), "{err}");
}

#[test]
fn env_add_runner_method_updates_project_and_github_environment() {
    let (_g, dir) = fake();
    let p = project();
    let ui = RecordingUi::default();
    let result = deploy::add_environment(
        &ui,
        p.path(),
        &AddEnvironment {
            name: "uat".into(),
            server_name: "uat".into(),
            server: server(ConnectMethod::Runner, "uat.internal"),
            auto_deploy: true,
            approval: false,
            health_url: Some("http://127.0.0.1:8000/health".into()),
            branch: None,
        },
    )
    .unwrap();
    assert!(result.compose_created);
    assert!(result.runner.is_some());
    assert_eq!(fs::read_to_string(dir.join("env-body-uat")).unwrap(), "{}");
    let settings = config::read_pipeline(p.path()).unwrap();
    assert_eq!(settings.environments.len(), 1);
    assert_eq!(settings.environments[0].runner_label, "gitpilot-uat");
    assert!(settings.deploy.enabled);
    let yaml = fs::read_to_string(pipeline::workflow_path(p.path())).unwrap();
    assert!(yaml.starts_with(pipeline::MANAGED_MARKER));
    assert!(yaml.contains("runs-on: [self-hosted, linux, gitpilot-uat]"));
    assert!(yaml.contains("HEALTH_URL='http://127.0.0.1:8000/health'"));
    assert_eq!(settings.workflow_hash, pipeline::content_hash(&yaml));
    assert!(p.path().join("deploy/compose.yml").is_file());
    assert!(
        !fs::read_to_string(p.path().join("gitpilot.toml"))
            .unwrap()
            .contains("uat.internal"),
        "no hosts in git"
    );
}

#[test]
fn env_add_ssh_method_stores_key_in_github_and_deletes_it_locally() {
    let (_g, dir) = fake();
    let p = project();
    let ui = RecordingUi::default();
    let result = deploy::add_environment(
        &ui,
        p.path(),
        &AddEnvironment {
            name: "prod".into(),
            server_name: "prod".into(),
            server: server(ConnectMethod::Ssh, "prod.example.com"),
            auto_deploy: false,
            approval: true,
            health_url: None,
            branch: None,
        },
    )
    .unwrap();
    let body = fs::read_to_string(dir.join("env-body-prod")).unwrap();
    assert!(
        body.contains(r#""reviewers":[{"type":"User","id":4242}]"#),
        "{body}"
    );
    assert!(
        fs::read_to_string(dir.join("secret-GITPILOT_SSH_KEY"))
            .unwrap()
            .contains("FAKEPRIVATEKEYBODY")
    );
    assert!(
        fs::read_to_string(dir.join("secret-GITPILOT_KNOWN_HOSTS"))
            .unwrap()
            .contains("AAAAHOSTKEY")
    );
    let log = calls(dir);
    assert!(
        !log.contains("FAKEPRIVATEKEYBODY"),
        "private key only on stdin"
    );
    assert!(log.contains("secret set GITPILOT_SSH_KEY --repo tester/app --env prod"));
    assert!(log.contains(
        "variable set GITPILOT_SSH_HOST --repo tester/app --body prod.example.com --env prod"
    ));
    let keyfile = fs::read_to_string(dir.join("keyfile")).unwrap();
    assert!(
        !Path::new(keyfile.trim()).exists(),
        "temporary private key removed"
    );
    assert!(
        stdin_with(dir, "authorized_keys")
            .contains("no-pty ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFakePublicKey")
    );
    assert_eq!(result.github_values.len(), 5);
    let yaml = fs::read_to_string(pipeline::workflow_path(p.path())).unwrap();
    assert!(yaml.contains("    environment: prod\n"));
    assert!(yaml.contains(
        "runs-on: ubuntu-latest\n    permissions:\n      contents: read\n      packages: read"
    ));
}

#[test]
fn private_repo_without_environments_falls_back_to_suffixed_secrets() {
    let (_g, dir) = fake();
    fs::write(dir.join("env-unsupported"), "").unwrap();
    let p = project();
    let ui = RecordingUi::default();
    let result = deploy::add_environment(
        &ui,
        p.path(),
        &AddEnvironment {
            name: "prod".into(),
            server_name: "prod".into(),
            server: server(ConnectMethod::Ssh, "prod.example.com"),
            auto_deploy: true,
            approval: true,
            health_url: None,
            branch: None,
        },
    )
    .unwrap();
    assert!(!result.environment.github_environment);
    assert!(
        !result.environment.auto_deploy,
        "no approval rule -> manual only"
    );
    assert!(dir.join("secret-GITPILOT_SSH_KEY_PROD").is_file());
    assert!(
        calls(dir).contains("secret set GITPILOT_SSH_KEY_PROD --repo tester/app\n")
            || calls(dir).contains("secret set GITPILOT_SSH_KEY_PROD --repo tester/app")
    );
    assert!(
        ui.warnings()
            .iter()
            .any(|w| w.contains("cannot use GitHub environments"))
    );
    let yaml = fs::read_to_string(pipeline::workflow_path(p.path())).unwrap();
    assert!(!yaml.contains("environment: prod"));
    assert!(yaml.contains("secrets.GITPILOT_SSH_KEY_PROD"));
}

#[test]
fn deploy_always_asks_and_dispatches_the_environment() {
    let (_g, dir) = fake();
    let p = project();
    let mut settings = config::read_pipeline(p.path()).unwrap();
    settings.environments.push(EnvironmentConfig {
        name: "prod".into(),
        server: "prod".into(),
        method: ConnectMethod::Ssh,
        approval: true,
        ..EnvironmentConfig::default()
    });
    config::write_pipeline(p.path(), &settings).unwrap();
    let no = RecordingUi::answering(false);
    let err = deploy::deploy(&no, p.path(), "prod").unwrap_err();
    assert!(error::find::<Cancelled>(&err).is_some());
    assert_eq!(no.confirmations()[0].kind, ConfirmKind::DeployEnvironment);
    assert!(no.confirmations()[0].prompt.contains("PRODUCTION"));
    assert!(!calls(dir).contains("workflow run"));
    let out = deploy::deploy(&RecordingUi::answering(true), p.path(), "prod").unwrap();
    assert!(out.approval);
    assert!(
        calls(dir)
            .contains("workflow run gitpilot.yml --repo tester/app --ref main -f target=prod")
    );
    assert!(deploy::deploy(&RecordingUi::answering(true), p.path(), "nope").is_err());
}

// ------------------------------------------------------------------ the deploy script itself

const FAKE_DOCKER: &str = r#"#!/bin/sh
echo "docker $* image=$GITPILOT_IMAGE" >> "$DEPLOY_LOG"
case "$1" in
  login) cat > /dev/null; exit 0 ;;
  logout) exit 0 ;;
  compose) case "$GITPILOT_IMAGE" in *bad*) exit 1 ;; esac; echo "$GITPILOT_IMAGE" > "$DEPLOY_STATE/running"; exit 0 ;;
esac
exit 0
"#;

const FAKE_CURL: &str = r#"#!/bin/sh
case "$(cat "$DEPLOY_STATE/running" 2>/dev/null)" in *unhealthy*) exit 22 ;; esac
exit 0
"#;

/// Extract the `run: |` body of job `job` from the generated workflow (de-indented).
fn run_block(yaml: &str, job: &str) -> String {
    let start = yaml.find(&format!("  {job}:\n")).expect("job");
    let rest = &yaml[start..];
    let run = rest.find("        run: |\n").expect("run") + "        run: |\n".len();
    rest[run..]
        .lines()
        .take_while(|l| l.is_empty() || l.starts_with("          "))
        .map(|l| l.strip_prefix("          ").unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

#[test]
fn generated_deploy_script_deploys_checks_health_and_rolls_back() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("p");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("Dockerfile"), "FROM scratch\n").unwrap();
    deploy::ensure_compose(&project).unwrap();
    let server_dir = tmp.path().join("srv");
    let mut settings = PipelineConfig {
        name: "shop".into(),
        kind: ProjectKind::Docker,
        ..PipelineConfig::default()
    };
    settings.deploy.enabled = true;
    settings.environments.push(EnvironmentConfig {
        name: "uat".into(),
        server: "uat".into(),
        method: ConnectMethod::Runner,
        runner_label: "gitpilot-uat".into(),
        auto_deploy: true,
        deploy_dir: server_dir.to_string_lossy().into_owned(),
        ..EnvironmentConfig::default()
    });
    let yaml = pipeline::generate_yaml(&project, &settings).unwrap();
    let script = run_block(&yaml, "deploy_uat");
    assert!(script.contains("} | bash -s"));

    let bin = tmp.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    for (name, body) in [("docker", FAKE_DOCKER), ("curl", FAKE_CURL)] {
        fs::write(bin.join(name), body).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let state = tmp.path().join("state");
    fs::create_dir_all(&state).unwrap();
    let run = |image: &str| {
        Command::new("bash")
            .arg("-c")
            .arg(&script)
            .current_dir(&project)
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("GH_TOKEN", "ghs_shortlivedtoken")
            .env("GITHUB_ACTOR", "tester")
            .env("GITPILOT_IMAGE", image)
            .env("DEPLOY_LOG", state.join("docker.log"))
            .env("DEPLOY_STATE", &state)
            .output()
            .unwrap()
    };
    let app = server_dir.join("shop/uat");

    let first = run("ghcr.io/tester/shop:aaa");
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        fs::read_to_string(app.join("current-image"))
            .unwrap()
            .trim(),
        "ghcr.io/tester/shop:aaa"
    );
    assert!(
        fs::read_to_string(app.join("compose.yml"))
            .unwrap()
            .contains("GITPILOT_IMAGE")
    );
    assert!(app.join(".env").is_file());

    let second = run("ghcr.io/tester/shop:bbb");
    assert!(second.status.success());
    assert_eq!(
        fs::read_to_string(app.join("previous-image"))
            .unwrap()
            .trim(),
        "ghcr.io/tester/shop:aaa"
    );

    // Unhealthy release -> job fails, previous image is running again.
    let broken = run("ghcr.io/tester/shop:unhealthy");
    assert!(!broken.status.success());
    assert!(
        String::from_utf8_lossy(&broken.stderr).contains("rolling back to ghcr.io/tester/shop:bbb")
    );
    assert_eq!(
        fs::read_to_string(state.join("running")).unwrap().trim(),
        "ghcr.io/tester/shop:bbb"
    );
    assert_eq!(
        fs::read_to_string(app.join("current-image"))
            .unwrap()
            .trim(),
        "ghcr.io/tester/shop:bbb"
    );
    let history = fs::read_to_string(app.join("history.log")).unwrap();
    let kinds: Vec<&str> = history
        .lines()
        .map(|l| l.split(' ').nth(1).unwrap())
        .collect();
    assert_eq!(kinds, ["deployed", "deployed", "failed", "rolled-back"]);

    // Compose failure (image cannot start) also rolls back; non-GHCR images refused.
    assert!(!run("ghcr.io/tester/shop:bad").status.success());
    assert_eq!(
        fs::read_to_string(state.join("running")).unwrap().trim(),
        "ghcr.io/tester/shop:bbb"
    );
    assert!(!run("docker.io/evil/image:1").status.success());
    let docker_log = fs::read_to_string(state.join("docker.log")).unwrap();
    assert!(
        !docker_log.contains("ghs_shortlivedtoken"),
        "token only via --password-stdin"
    );
    assert!(
        docker_log.contains(
            "compose -p shop-uat --env-file .env -f compose.yml up -d --pull always --wait"
        )
    );
}
