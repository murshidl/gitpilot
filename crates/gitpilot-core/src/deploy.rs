//! Deploy environments: "connect a server, then deploy".
//!
//! `gitpilot env add uat --server uat` connects a project to a server from the
//! machine-local registry ([`crate::servers`]):
//! 1. creates the GitHub environment (required-reviewer approval when asked; private
//!    repositories without environment support fall back to repository-level secrets),
//! 2. runner method: installs/registers the self-hosted runner for this repository on the
//!    server; ssh method: creates a dedicated deploy key, installs it (restricted) on the
//!    server and stores key, known_hosts and host/user/port in GitHub,
//! 3. records the environment in gitpilot.toml, writes `deploy/compose.yml` if missing and
//!    regenerates the managed workflow: build image -> GHCR -> one deploy job per
//!    environment (compose up --wait, health check, automatic rollback, history).
//!
//! `gitpilot deploy uat` dispatches the workflow for that environment after a
//! confirmation that `--yes` never skips.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::config::{self, EnvironmentConfig, PipelineConfig};
use crate::servers::{self, ConnectMethod, Server};
use crate::ui::{ChildPurpose, ConfirmKind, StepKind, Ui, UiExt};
use crate::{auth, github, pipeline, process, util};

/// Repository file copied to the server on every deploy.
pub const COMPOSE_FILE: &str = "deploy/compose.yml";

pub const COMPOSE_TEMPLATE: &str = r#"# GitPilot copies this file to <deploy_dir>/<project>/<environment>/compose.yml on the
# server for every deploy. GITPILOT_IMAGE is set by the deploy job to the image of the
# commit being deployed (ghcr.io/<owner>/<repo>:<commit>).
# Secrets: put them in <deploy_dir>/<project>/<environment>/.env on the server (never in
# git); the deploy creates an empty one the first time.
services:
  app:
    image: ${GITPILOT_IMAGE:?GITPILOT_IMAGE is set by the GitPilot deploy job}
    restart: unless-stopped
    env_file: .env
    ports:
      - "127.0.0.1:3000:3000" # adjust to your app; put a reverse proxy in front for public access
    # healthcheck:
    #   test: ["CMD", "curl", "--fail", "http://127.0.0.1:3000/health"]
    #   interval: 10s
    #   retries: 5
"#;

/// Runs on the server (bash): compose up of the new image, health check, rollback to the
/// previous image on failure, deploy history. Values arrive as shell variables set by
/// the job (IMAGE, GH_TOKEN, GH_ACTOR, COMPOSE_B64) and the generated preamble.
pub const DEPLOY_SCRIPT: &str = r#"set -euo pipefail
case "$IMAGE" in ghcr.io/*) ;; *) echo "Refusing unexpected image: $IMAGE" >&2; exit 1 ;; esac
APP_DIR="$DIR/$PROJECT/$ENV_NAME"
mkdir -p "$APP_DIR"
cd "$APP_DIR"
printf '%s' "$COMPOSE_B64" | base64 -d > compose.yml
[ -f .env ] || : > .env
trap 'docker logout ghcr.io >/dev/null 2>&1 || true' EXIT
printf '%s' "$GH_TOKEN" | docker login ghcr.io -u "$GH_ACTOR" --password-stdin >/dev/null
unset GH_TOKEN
previous="$(cat current-image 2>/dev/null || true)"
record() { printf '%s %s %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$1" "$2" >> history.log; }
up() { GITPILOT_IMAGE="$1" docker compose -p "$PROJECT-$ENV_NAME" --env-file .env -f compose.yml up -d --pull always --wait --wait-timeout 180; }
healthy() { curl --fail --silent --show-error --location --retry 10 --retry-delay 3 --retry-all-errors --max-time 10 "$HEALTH_URL" >/dev/null; }
if up "$IMAGE" && healthy; then
  if [ -n "$previous" ] && [ "$previous" != "$IMAGE" ]; then printf '%s\n' "$previous" > previous-image; fi
  printf '%s\n' "$IMAGE" > current-image
  record deployed "$IMAGE"
  echo "Deployed $IMAGE to $ENV_NAME ($APP_DIR)"
else
  record failed "$IMAGE"
  if [ -n "$previous" ]; then
    echo "Deploy failed: rolling back to $previous" >&2
    if up "$previous" && healthy; then record rolled-back "$previous"; else record rollback-failed "$previous"; fi
  else
    echo "Deploy failed and there is no previous image to roll back to." >&2
  fi
  exit 1
fi
"#;

/// Lowercase compose project prefix from the project name.
pub fn compose_project(name: &str) -> String {
    let n: String = name
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let n = n.trim_matches('-').to_owned();
    if n.is_empty() { "app".to_owned() } else { n }
}

fn indent(text: &str, spaces: usize) -> String {
    let pad = " ".repeat(spaces);
    text.lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("{pad}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `run:` body of one deploy job.
fn deploy_run(settings: &PipelineConfig, env: &EnvironmentConfig) -> String {
    let preamble = format!(
        "PROJECT='{}'\nENV_NAME='{}'\nDIR='{}'\nHEALTH_URL='{}'\n",
        compose_project(&settings.name),
        env.name,
        env.deploy_dir,
        env.health_url
    );
    let mut run = String::from("set -euo pipefail\n");
    let sink = match env.method {
        ConnectMethod::Runner => "bash -s".to_owned(),
        ConnectMethod::Ssh => {
            run.push_str("install -d -m 700 ~/.ssh\n");
            run.push_str("printf '%s\\n' \"$SSH_KEY\" > ~/.ssh/gitpilot_deploy\n");
            run.push_str("chmod 600 ~/.ssh/gitpilot_deploy\n");
            run.push_str("printf '%s\\n' \"$KNOWN_HOSTS\" > ~/.ssh/gitpilot_known_hosts\n");
            run.push_str("trap 'rm -f ~/.ssh/gitpilot_deploy' EXIT\n");
            "ssh -i ~/.ssh/gitpilot_deploy -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=yes -o UserKnownHostsFile=~/.ssh/gitpilot_known_hosts -p \"$SSH_PORT\" \"$SSH_USER@$SSH_HOST\" bash -s".to_owned()
        }
    };
    run.push_str("{\n");
    run.push_str("  printf 'GH_TOKEN=%q\\nGH_ACTOR=%q\\nIMAGE=%q\\nCOMPOSE_B64=%q\\n' \"$GH_TOKEN\" \"$GITHUB_ACTOR\" \"$GITPILOT_IMAGE\" \"$(base64 -w0 deploy/compose.yml)\"\n");
    run.push_str("  cat <<'GITPILOT_DEPLOY'\n");
    run.push_str(&preamble);
    run.push_str(DEPLOY_SCRIPT);
    run.push_str("GITPILOT_DEPLOY\n");
    run.push_str(&format!("}} | {sink}\n"));
    run
}

/// Append build_image + one deploy job per environment.
pub(crate) fn environment_jobs(
    yaml: &mut String,
    project: &Path,
    settings: &PipelineConfig,
    checkout: &str,
    with_security: bool,
) -> Result<()> {
    if !project.join("Dockerfile").exists() {
        bail!("Deploy environments require a Dockerfile in the project root");
    }
    if !project.join(COMPOSE_FILE).exists() {
        bail!("Deploy environments require {COMPOSE_FILE} (gitpilot env add creates it)");
    }
    let branch = &settings.default_branch;
    let security = &settings.security;
    let needs = if with_security {
        "[ci, security]"
    } else {
        "ci"
    };
    yaml.push_str(&format!("\n  build_image:\n    needs: {needs}\n"));
    yaml.push_str(&format!(
        "    if: {} && (github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.target != 'none'))\n",
        pipeline::on_branch(branch)
    ));
    yaml.push_str("    runs-on: ubuntu-latest\n    permissions:\n      contents: read\n      packages: write\n    outputs:\n      image: ${{ steps.publish.outputs.image }}\n    steps:\n");
    yaml.push_str(&format!(
        "      - uses: {checkout}\n        with:\n          persist-credentials: false\n"
    ));
    yaml.push_str("      - name: Build, scan and publish GHCR image\n        id: publish\n        env:\n          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}\n        run: |\n          set -euo pipefail\n          IMAGE=\"ghcr.io/${GITHUB_REPOSITORY,,}:${GITHUB_SHA}\"\n          docker build --pull --label \"org.opencontainers.image.source=${GITHUB_SERVER_URL}/${GITHUB_REPOSITORY}\" --tag \"$IMAGE\" .\n");
    if security.enabled && security.container {
        yaml.push_str(&format!(
            "          # Block images with known {sev} vulnerabilities before they reach the registry\n          docker run --rm -v /var/run/docker.sock:/var/run/docker.sock '{img}' image --scanners vuln --severity {sev} --exit-code 1 --no-progress \"$IMAGE\"\n",
            sev = security.fail_on.trivy_at_or_above(),
            img = security.images.trivy
        ));
    }
    yaml.push_str("          printf '%s' \"$GH_TOKEN\" | docker login ghcr.io -u \"$GITHUB_ACTOR\" --password-stdin\n          docker push \"$IMAGE\"\n          docker logout ghcr.io\n          echo \"image=$IMAGE\" >> \"$GITHUB_OUTPUT\"\n");

    for env in &settings.environments {
        let trigger = if env.auto_deploy {
            format!(
                "github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.target == '{}')",
                env.name
            )
        } else {
            format!(
                "github.event_name == 'workflow_dispatch' && inputs.target == '{}'",
                env.name
            )
        };
        yaml.push_str(&format!("\n  {}:\n", env.job_id()));
        yaml.push_str(&format!(
            "    name: Deploy {} ({}, {})\n",
            env.name, env.server, env.method
        ));
        yaml.push_str("    needs: build_image\n");
        yaml.push_str(&format!(
            "    if: {} && ({trigger})\n",
            pipeline::on_branch(env.branch_or(branch))
        ));
        if env.github_environment {
            yaml.push_str(&format!("    environment: {}\n", env.name));
        }
        yaml.push_str(&format!(
            "    concurrency:\n      group: gitpilot-deploy-{}\n      cancel-in-progress: false\n",
            env.name
        ));
        match env.method {
            ConnectMethod::Runner => yaml.push_str(&format!(
                "    runs-on: [self-hosted, linux, {}]\n",
                env.runner_label
            )),
            ConnectMethod::Ssh => yaml.push_str("    runs-on: ubuntu-latest\n"),
        }
        yaml.push_str("    permissions:\n      contents: read\n      packages: read\n    steps:\n");
        yaml.push_str(&format!(
            "      - uses: {checkout}\n        with:\n          persist-credentials: false\n"
        ));
        yaml.push_str(&format!(
            "      - name: Deploy to {} (health check, rollback on failure)\n        env:\n          GH_TOKEN: ${{{{ secrets.GITHUB_TOKEN }}}}\n          GITPILOT_IMAGE: ${{{{ needs.build_image.outputs.image }}}}\n",
            env.name
        ));
        if env.method == ConnectMethod::Ssh {
            let sfx = env.suffix();
            yaml.push_str(&format!(
                "          SSH_KEY: ${{{{ secrets.GITPILOT_SSH_KEY{sfx} }}}}\n          KNOWN_HOSTS: ${{{{ secrets.GITPILOT_KNOWN_HOSTS{sfx} }}}}\n          SSH_HOST: ${{{{ vars.GITPILOT_SSH_HOST{sfx} }}}}\n          SSH_USER: ${{{{ vars.GITPILOT_SSH_USER{sfx} }}}}\n          SSH_PORT: ${{{{ vars.GITPILOT_SSH_PORT{sfx} }}}}\n"
            ));
        }
        yaml.push_str("        run: |\n");
        yaml.push_str(&indent(&deploy_run(settings, env), 10));
        yaml.push('\n');
    }
    Ok(())
}

// ------------------------------------------------------------------ GitHub side

/// Create/update the GitHub environment. Returns false when the repository cannot use
/// environments (private repository on a plan without them).
fn ensure_github_environment(repo: &str, env: &str, approval: bool) -> Result<bool> {
    let body = if approval {
        let id = process::capture("gh", &["api", "user", "--jq", ".id"], None)?;
        if !id.bytes().all(|c| c.is_ascii_digit()) {
            bail!("Unexpected GitHub user id {id}");
        }
        format!(r#"{{"reviewers":[{{"type":"User","id":{id}}}],"prevent_self_review":false}}"#)
    } else {
        "{}".to_owned()
    };
    let args: Vec<String> = [
        "api",
        "-X",
        "PUT",
        &format!("repos/{repo}/environments/{env}"),
        "--input",
        "-",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let out = process::output_with_stdin("gh", &args, body.as_bytes())?;
    if out.status.success() {
        return Ok(true);
    }
    let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
    if approval
        && (err.contains("422")
            || err.contains("404")
            || err.contains("not available")
            || err.contains("upgrade"))
    {
        // Retry without the protection rule (plan without required reviewers).
        let plain = process::output_with_stdin("gh", &args, b"{}")?;
        if plain.status.success() {
            return Ok(true);
        }
    }
    if err.contains("404") || err.contains("403") || err.contains("422") || err.contains("upgrade")
    {
        return Ok(false);
    }
    bail!(
        "Could not create GitHub environment {env}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

fn gh_secret(repo: &str, env: Option<&str>, name: &str, value: &str) -> Result<()> {
    let mut args = vec![
        "secret".to_owned(),
        "set".into(),
        name.into(),
        "--repo".into(),
        repo.into(),
    ];
    if let Some(env) = env {
        args.extend(["--env".into(), env.into()]);
    }
    // The value goes on stdin, never into argv.
    let out = process::output_with_stdin("gh", &args, value.as_bytes())?;
    if !out.status.success() {
        bail!(
            "gh secret set {name} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn gh_variable(repo: &str, env: Option<&str>, name: &str, value: &str) -> Result<()> {
    let mut args = vec!["variable", "set", name, "--repo", repo, "--body", value];
    if let Some(env) = env {
        args.extend(["--env", env]);
    }
    process::capture("gh", &args, None)
        .with_context(|| format!("gh variable set {name} failed"))?;
    Ok(())
}

// ------------------------------------------------------------------ env add / remove

/// What `env add` should create.
#[derive(Debug, Clone)]
pub struct AddEnvironment {
    pub name: String,
    pub server_name: String,
    pub server: Server,
    pub auto_deploy: bool,
    pub approval: bool,
    pub health_url: Option<String>,
    /// Branch to deploy (default: the integration branch for non-production names when
    /// the project has one, else the default branch).
    pub branch: Option<String>,
}

/// Result of `env add`.
#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentResult {
    pub environment: EnvironmentConfig,
    pub repository: String,
    pub workflow: std::path::PathBuf,
    /// Runner (re)installed by this call.
    pub runner: Option<servers::RunnerInstall>,
    /// GitHub secrets/variables written (names only).
    pub github_values: Vec<String>,
    pub compose_created: bool,
    pub warnings: Vec<String>,
}

fn read_managed(project: &Path) -> Result<PipelineConfig> {
    let settings = config::read_pipeline(project).context(
        "Set up the GitPilot pipeline first (New project, Add existing or gitpilot pipeline init)",
    )?;
    if !settings.managed {
        bail!(
            "The workflow is not managed by GitPilot (ejected); deploy environments need a managed workflow."
        );
    }
    Ok(settings)
}

fn regenerate(
    ui: &dyn Ui,
    project: &Path,
    settings: &mut PipelineConfig,
) -> Result<std::path::PathBuf> {
    let workflow = pipeline::workflow_path(project);
    pipeline::rewrite_managed(ui, project, settings)?;
    Ok(workflow)
}

/// Connect `project` to a server as environment `name` (see module docs).
pub fn add_environment(
    ui: &dyn Ui,
    project: &Path,
    request: &AddEnvironment,
) -> Result<EnvironmentResult> {
    let project = util::project_path(Some(project.to_path_buf()))?;
    servers::valid_label_name("environment", &request.name)?;
    servers::valid_label_name("server", &request.server_name)?;
    request.server.validate()?;
    let mut settings = read_managed(&project)?;
    if !project.join("Dockerfile").exists() {
        bail!(
            "Deploys run the project as a container: add a Dockerfile to the project root first (the docker template has an example)."
        );
    }
    auth::require()?;
    let repo = github::repo_from_cwd(&project)?;
    let info = github::repo_info(&project)?;
    let mut warnings = Vec::new();

    let mut env = EnvironmentConfig {
        name: request.name.clone(),
        server: request.server_name.clone(),
        method: request.server.method,
        runner_label: servers::runner_label(&request.server_name),
        auto_deploy: request.auto_deploy,
        approval: request.approval,
        deploy_dir: request.server.deploy_dir.clone(),
        ..EnvironmentConfig::default()
    };
    if let Some(url) = &request.health_url {
        env.health_url = url.clone();
    }
    env.branch = match &request.branch {
        Some(b) if !b.trim().is_empty() => b.trim().to_owned(),
        _ if !is_production_like(&env.name) && !settings.integration_branch.is_empty() => {
            settings.integration_branch.clone()
        }
        _ => String::new(),
    };
    if env.method == ConnectMethod::Ssh {
        env.runner_label.clear();
    }
    env.validate()?;

    // GitHub environment (approval for production-like environments).
    let label = format!("GitHub environment {}", env.name);
    ui.step_started(StepKind::Environment, &label);
    let created = ensure_github_environment(&repo, &env.name, env.approval);
    ui.step_finished(StepKind::Environment, &label, created.is_ok());
    env.github_environment = created?;
    if !env.github_environment {
        warnings.push(format!(
            "{repo} cannot use GitHub environments (private repository on a plan without them): secrets are stored repository-wide with suffix {} and there is no approval rule; {} deploys only run when you press Deploy.",
            env.suffix(),
            env.name
        ));
        if env.approval {
            env.auto_deploy = false;
        }
    } else if env.approval {
        ui.info(format!(
            "{}: every deploy waits for your approval on GitHub (Actions run -> Review deployments).",
            env.name
        ));
    }

    // Connect the server.
    let mut runner = None;
    let mut github_values = Vec::new();
    match env.method {
        ConnectMethod::Runner => {
            runner = Some(servers::install_runner(
                ui,
                &request.server_name,
                &request.server,
                &repo,
                info.private,
            )?);
        }
        ConnectMethod::Ssh => {
            let check = servers::check(ui, &request.server_name, &request.server)?;
            if !check.ready() {
                bail!(
                    "Server {} is not ready: {}",
                    request.server_name,
                    check.problems.join(" ")
                );
            }
            let key =
                servers::generate_deploy_key(&format!("gitpilot-deploy {repo} {}", env.name))?;
            let known_hosts = servers::install_deploy_key(ui, &request.server, &key.public)?;
            let label = format!("GitHub secrets for {}", env.name);
            ui.step_started(StepKind::Environment, &label);
            let scope = env.github_environment.then_some(env.name.as_str());
            let sfx = env.suffix();
            let result = (|| -> Result<()> {
                for (name, value) in [
                    (format!("GITPILOT_SSH_KEY{sfx}"), key.private.as_str()),
                    (format!("GITPILOT_KNOWN_HOSTS{sfx}"), known_hosts.as_str()),
                ] {
                    gh_secret(&repo, scope, &name, value)?;
                    github_values.push(format!("secret {name}"));
                }
                let port = request.server.port.to_string();
                for (name, value) in [
                    (
                        format!("GITPILOT_SSH_HOST{sfx}"),
                        request.server.host.as_str(),
                    ),
                    (
                        format!("GITPILOT_SSH_USER{sfx}"),
                        request.server.user.as_str(),
                    ),
                    (format!("GITPILOT_SSH_PORT{sfx}"), port.as_str()),
                ] {
                    gh_variable(&repo, scope, &name, value)?;
                    github_values.push(format!("variable {name}"));
                }
                Ok(())
            })();
            ui.step_finished(StepKind::Environment, &label, result.is_ok());
            result?;
            drop(key);
        }
    }

    // Project files.
    let compose = project.join(COMPOSE_FILE);
    let compose_created = !compose.exists();
    if compose_created {
        util::safe_write(&compose, COMPOSE_TEMPLATE, false)?;
        warnings.push(format!(
            "Created {COMPOSE_FILE}: check the port mapping and health URL ({}) for your app before the first deploy.",
            env.health_url
        ));
    }
    settings.deploy.enabled = true;
    settings.environments.retain(|e| e.name != env.name);
    settings.environments.push(env.clone());
    let workflow = regenerate(ui, &project, &mut settings)?;
    for w in &warnings {
        ui.warn(w.clone());
    }
    ui.info("Review the changes, then Push: the workflow with the new deploy job goes to GitHub with your next push.");
    Ok(EnvironmentResult {
        environment: env,
        repository: repo,
        workflow,
        runner,
        github_values,
        compose_created,
        warnings,
    })
}

/// Remove an environment from gitpilot.toml and the workflow (GitHub environment,
/// secrets and the server are left as they are; delete them on GitHub if wanted).
pub fn remove_environment(ui: &dyn Ui, project: &Path, name: &str) -> Result<std::path::PathBuf> {
    let project = util::project_path(Some(project.to_path_buf()))?;
    let mut settings = read_managed(&project)?;
    let before = settings.environments.len();
    settings.environments.retain(|e| e.name != name);
    if settings.environments.len() == before {
        bail!("No environment named '{name}' in gitpilot.toml");
    }
    regenerate(ui, &project, &mut settings)
}

pub fn list_environments(project: &Path) -> Result<Vec<EnvironmentConfig>> {
    let project = util::project_path(Some(project.to_path_buf()))?;
    Ok(config::read_pipeline(&project)?.environments)
}

/// Result of [`deploy`].
#[derive(Debug, Clone, Serialize)]
pub struct DeployDispatch {
    pub repository: String,
    pub environment: String,
    pub git_ref: String,
    pub approval: bool,
}

/// Whether an environment name looks like production (red confirmation in front ends).
pub fn is_production_like(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("prod") || n.contains("live")
}

/// Dispatch the workflow for environment `name` (always asks).
pub fn deploy(ui: &dyn Ui, project: &Path, name: &str) -> Result<DeployDispatch> {
    auth::require()?;
    let project = util::project_path(Some(project.to_path_buf()))?;
    let settings = config::read_pipeline(&project)?;
    let env = settings
        .environments
        .iter()
        .find(|e| e.name == name)
        .with_context(|| format!("No environment '{name}' (gitpilot env list)"))?
        .clone();
    let repo = github::repo_from_cwd(&project)?;
    let git_ref = env.branch_or(&settings.default_branch).to_owned();
    let question = if is_production_like(name) {
        format!(
            "Deploy {git_ref} of {repo} to {name} (PRODUCTION, server {})? This changes a live server.",
            env.server
        )
    } else {
        format!(
            "Deploy {git_ref} of {repo} to {name} (server {})?",
            env.server
        )
    };
    util::ask(ui, ConfirmKind::DeployEnvironment, &question, false)?;
    let input = format!("target={name}");
    process::interactive(
        ui,
        ChildPurpose::GitHub,
        "gh",
        &[
            "workflow",
            "run",
            "gitpilot.yml",
            "--repo",
            &repo,
            "--ref",
            &git_ref,
            "-f",
            &input,
        ],
        None,
    )?;
    if env.approval && env.github_environment {
        ui.info(format!(
            "{name} needs your approval: Actions run -> Review deployments."
        ));
    }
    Ok(DeployDispatch {
        repository: repo,
        environment: name.to_owned(),
        git_ref,
        approval: env.approval && env.github_environment,
    })
}

/// Make sure the compose file exists (used by tests and the app preview).
pub fn ensure_compose(project: &Path) -> Result<bool> {
    let compose = project.join(COMPOSE_FILE);
    if compose.exists() {
        return Ok(false);
    }
    if let Some(parent) = compose.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&compose, COMPOSE_TEMPLATE)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn env(name: &str, method: ConnectMethod) -> EnvironmentConfig {
        EnvironmentConfig {
            name: name.into(),
            server: format!("{name}-srv"),
            method,
            runner_label: if method == ConnectMethod::Runner {
                format!("gitpilot-{name}-srv")
            } else {
                String::new()
            },
            auto_deploy: name == "uat",
            approval: name == "prod",
            ..EnvironmentConfig::default()
        }
    }

    #[test]
    fn names_and_ids() {
        assert_eq!(compose_project("My.App"), "my-app");
        assert_eq!(
            env("client-x", ConnectMethod::Ssh).job_id(),
            "deploy_client_x"
        );
        let mut e = env("client-x", ConnectMethod::Ssh);
        e.github_environment = false;
        assert_eq!(e.suffix(), "_CLIENT_X");
        assert!(
            is_production_like("prod")
                && is_production_like("production")
                && !is_production_like("uat")
        );
        let mut bad = env("uat", ConnectMethod::Runner);
        bad.health_url = "http://x/$(id)".into();
        assert!(bad.validate().is_err());
        let mut none = env("uat", ConnectMethod::Runner);
        none.name = "none".into();
        assert!(none.validate().is_err());
    }

    #[test]
    fn script_rolls_back_and_never_echoes_the_token() {
        assert!(DEPLOY_SCRIPT.contains("unset GH_TOKEN"));
        assert!(DEPLOY_SCRIPT.contains("--password-stdin"));
        assert!(DEPLOY_SCRIPT.contains("rolled-back"));
        assert!(!DEPLOY_SCRIPT.contains("echo \"$GH_TOKEN"));
        assert!(!DEPLOY_SCRIPT.contains("set -x"));
    }

    fn project_with_envs() -> (tempfile::TempDir, PipelineConfig) {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        ensure_compose(tmp.path()).unwrap();
        let mut settings = PipelineConfig {
            name: "Shop.App".into(),
            kind: crate::project::ProjectKind::Docker,
            ..PipelineConfig::default()
        };
        settings.deploy.enabled = true;
        settings.environments = vec![
            env("uat", ConnectMethod::Runner),
            env("prod", ConnectMethod::Ssh),
        ];
        let mut no_env = env("client-x", ConnectMethod::Ssh);
        no_env.github_environment = false;
        settings.environments.push(no_env);
        (tmp, settings)
    }

    #[test]
    fn workflow_has_one_deploy_job_per_environment() {
        let (tmp, settings) = project_with_envs();
        let yaml = pipeline::generate_yaml(tmp.path(), &settings).unwrap();
        if let Ok(dir) = std::env::var("GITPILOT_DUMP_DIR") {
            fs::write(Path::new(&dir).join("env-workflow.yml"), &yaml).unwrap();
        }
        assert!(yaml.contains("options: [none, uat, prod, client-x]"));
        assert!(yaml.contains("inputs.target != 'none'"));
        // uat: runner, auto on push
        assert!(yaml.contains("  deploy_uat:\n    name: Deploy uat (uat-srv, runner)"));
        assert!(yaml.contains("runs-on: [self-hosted, linux, gitpilot-uat-srv]"));
        assert!(yaml.contains("github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.target == 'uat')"));
        // prod: ssh, manual only, GitHub environment
        assert!(
            yaml.contains("(github.event_name == 'workflow_dispatch' && inputs.target == 'prod')")
        );
        assert!(!yaml.contains("github.event_name == 'push' || (github.event_name == 'workflow_dispatch' && inputs.target == 'prod')"));
        assert!(yaml.contains("    environment: prod\n"));
        assert!(yaml.contains("SSH_KEY: ${{ secrets.GITPILOT_SSH_KEY }}"));
        // client-x: no GitHub environment -> suffixed repo-level values
        assert!(yaml.contains("SSH_KEY: ${{ secrets.GITPILOT_SSH_KEY_CLIENT_X }}"));
        assert!(!yaml.contains("environment: client-x"));
        assert!(yaml.contains("PROJECT='shop-app'"));
        assert!(yaml.contains("StrictHostKeyChecking=yes"));
        assert!(!yaml.contains("deploy_staging"), "legacy jobs replaced");
        // Script embedded verbatim, heredoc terminator at column 0 after YAML de-indent.
        assert!(yaml.contains("          GITPILOT_DEPLOY\n"));
    }

    #[test]
    fn environments_require_dockerfile_and_compose() {
        let (tmp, settings) = project_with_envs();
        fs::remove_file(tmp.path().join(COMPOSE_FILE)).unwrap();
        assert!(pipeline::generate_yaml(tmp.path(), &settings).is_err());
    }
}
