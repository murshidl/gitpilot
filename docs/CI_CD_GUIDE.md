# GitPilot CI/CD: setup, triggers, deployment runbook

## A. CI: automatic test/build for any supported project

1. Log into GitHub: `gitpilot auth login` (on each machine).
2. Identify the project: `gitpilot project detect --path PATH`.
3. Generate: `gitpilot pipeline init --path PATH`.
4. Review `.github/workflows/gitpilot.yml` and `gitpilot.toml`. `init` pins every GitHub Action to the commit SHA its tag points at (`uses: actions/checkout@<sha> # v7`, recorded under `[actions]`); refresh later with `gitpilot pipeline pin`.
5. Optionally run locally: `gitpilot pipeline run --path PATH` (explicitly executes project build scripts, then the security scan).
   Security only: `gitpilot scan --path PATH` (see docs/SECURITY.md).
6. Publish the project or `gitpilot push --path PATH` if it already has a remote.
7. GitHub Actions runs on pushes to the `default_branch`, on pull requests, weekly (security re-scan), and when dispatched manually. The `ci` and `security` jobs run in parallel; deploy jobs need both, and only run from the `default_branch`.
8. See `gitpilot pipeline status --path PATH` or `gitpilot pipeline watch --path PATH`.

### Git workflow with an existing GitHub repository

If you created an empty GitHub repository manually, do **not** create another one:

```sh
cd /path/to/existing-project
git init -b main
git add .
git commit -m "Initial files"
gitpilot repo link OWNER/REPO --path /path/to/existing-project
gitpilot sync --path /path/to/existing-project
```

`gitpilot sync` fast-forwards from the remote and then pushes your committed changes (secret-gated).

If the GitHub repository already has a README, `gitpilot sync` may reject **unrelated Git histories**; this is intentional. Resolve the merge manually with Git and then push again; do not force push.

### Apps that need a database or a secret to build (`[ci]`, v0.5.0)

Some apps read their database or require a secret while `next build` runs (Prisma + cached pages, env
validation with zod). GitPilot detects Prisma on PostgreSQL and `*SECRET*` keys in `.env.example`, and
records it in `gitpilot.toml` (older files: on the next `gitpilot pipeline resync`):

```toml
[ci]
database = "postgres"                     # throwaway Postgres service, deleted with the job
database_env = ["DATABASE_URL", "DIRECT_URL"]
before_build = ["npx prisma generate", "npx prisma migrate deploy"]
random_env = ["AUTH_SECRET"]              # fresh random value every run, never stored

[ci.env]                                  # plain, NON-secret build values (visible in the workflow)
[ci.secrets]                              # VARIABLE = "GITHUB_SECRET_NAME"
```

Edit it, then `gitpilot pipeline resync` and push. The CI database is empty (migrations only) and has no
password (trust auth inside the job), so no credentials appear in the workflow.

### Technology conventions

Rust: `cargo fmt`, `cargo clippy`, `cargo test`, release build. Committed `Cargo.lock` is used with `--locked`; without it, normal dependency resolution is permitted.

Node.js: recognizes npm (package-lock), pnpm (pnpm-lock) and Yarn (yarn.lock), then invokes existing `typecheck`, `lint`, `test`, `build` scripts from `package.json`. No script = no corresponding check. Node version defaults to 24, or `.nvmrc` if present; adapt for engines requirements. Non-npm projects may need Corepack setup adjustments.

Python: install from `requirements.txt` or `pyproject.toml`, compile syntax, run pytest when a tests directory or `pytest.ini` is present. Review dependencies, toolchain versions and entry points.

Go: `go test ./...`, `go build ./...` with setup-go and the project `go.mod`.

.NET: restore, test and Release build; defaults to .NET SDK 10 unless edited.

Static HTML: checks `index.html` exists. Add an HTML linter/link tester for fuller coverage.

Docker-only: builds `Dockerfile` using Docker.

> Generated workflows are starting templates, not proof that all project-specific tests are complete. Customize them and use GitHub branch protection to require CI where appropriate.

## B. CD: Docker image -> staging -> production

Use the opt-in command:

```sh
gitpilot pipeline init --path /path/to/docker-project --with-deploy
```

Or enable it in an existing CI project:

```sh
gitpilot pipeline init --path /path/to/docker-project --with-deploy --force
```

**Prerequisite:** The project contains a working root `Dockerfile`. The generated `gitpilot.toml` has:

```toml
[deploy]
enabled = true

[deploy.staging]
runner_label = "gitpilot-staging"
compose_file = "/opt/gitpilot/staging/compose.yml"
health_url = "http://127.0.0.1:3000/health"

[deploy.production]
runner_label = "gitpilot-production"
compose_file = "/opt/gitpilot/production/compose.yml"
health_url = "http://127.0.0.1:3000/health"
```

**Before pushing**, replace all paths, runner labels, health URLs and port mappings with the actual infrastructure values. Rerun `gitpilot pipeline init --force` after adjusting `gitpilot.toml` to regenerate the workflow. A sample Compose file is at `deploy/compose.yml.example`.

### On every target Linux deployment machine

1. Install Docker Engine and the Compose v2 plugin; verify `docker compose version`.
2. Provision a **dedicated GitHub Actions self-hosted Linux runner** from the target repository/organization and label it `gitpilot-staging` or `gitpilot-production` as configured.
3. Configure runner access to Docker with least privileges feasible. Docker daemon access effectively grants root-equivalent control of the host; isolate this runner from other sensitive systems.
4. Create the configured Compose file **on that server**, e.g. `/opt/gitpilot/staging/compose.yml`. Its service image must be `${GITPILOT_IMAGE}` and it must expose the correct ports and load secrets from protected server-local files or a secrets manager.
5. Ensure `curl` and the Docker CLI exist and the runner account has access. The workflow logs in to GHCR with the job-scoped `GITHUB_TOKEN` and pulls the exact commit image. Package visibility/permissions must allow the repository's token to pull its own image.
6. Verify firewall routing, TLS termination and that the health URL is reachable from the deployment runner. Never publicly expose Docker sockets.
7. Review GitHub branch permissions and Environment settings. Configure approval/protection rules where your GitHub plan supports them. For plans where environment approvals are not available for private repos, require code-owner/manual reviews and protect the workflow/branch separately.
8. Test **staging first**, and maintain a proven database migration and rollback plan. GitPilot's current CD does not implement automated database rollback.

### CD job behavior

| Event | CI | Build/push GHCR image | Staging deploy | Production deploy |
|---|---|---|---|---|
| Pull request | yes | no | no | no |
| Push to configured branch | yes | yes | **yes** | no |
| Manual dispatch targeting staging | yes | yes | **yes** | no |
| Manual dispatch targeting production | yes | **no rebuild; uses earlier commit-tagged image** | no | **yes, with explicit GitPilot confirmation** |

Production can also be triggered by authorized users directly in GitHub's Actions UI; enforce repository permissions and Environment protections accordingly. Production requires that the same commit SHA image was published by an earlier push or staging run. Commit-SHA tags are not immutable registry digests; for high-assurance deployment, add signed digest promotion and tag immutability enforcement.

### Trigger CD after pushing the workflow

```sh
gitpilot pipeline validate --path /path/to/project
gitpilot push --path /path/to/project --message "Add CD pipeline"
gitpilot pipeline status --path /path/to/project

# Later, explicitly request a deployment:
gitpilot deploy staging --path /path/to/project
gitpilot deploy production --path /path/to/project
```

### Infrastructure troubleshooting

- **Queued forever:** no active self-hosted runner with the configured label.
- **GHCR pull forbidden:** private container package permissions/token not configured.
- **Docker permission denied:** runner account cannot access Docker or Compose.
- **Bad ports/health failure:** update Compose and `gitpilot.toml` to match application requirements.
- **YAML changes ignored:** workflow was generated locally but not committed and pushed.
- **Deploy runs unexpectedly:** staging is intentionally automatic on main branch pushes if CD is enabled. Disable `deploy.enabled`, regenerate the workflow and push to stop this.

### Security warning

Self-hosted runners can execute code with access to the machine, Docker and its network. Do not run untrusted pull requests on deployment runners. CI uses GitHub-hosted runners; deploy jobs run only after CI, and do not check out PR code on those servers. Pin external actions or use GitHub workflow lockfiles before production and restrict who can edit workflow YAML.

## B2. Environments, branches and releases (v0.5.0)

Prefer `gitpilot server add` + `gitpilot env add` over the hand-edited `[deploy.*]` targets above: GitPilot
connects the server (runner or restricted deploy key) and generates one deploy job per environment.

- `feature/*` -> PR into `develop` (squash) -> `gitpilot deploy uat` (UAT tracks `develop`).
- `develop` -> release PR into `main` (merge commit) -> `gitpilot deploy prod` (red confirm + GitHub approval).
- Environments deploy only when you run `deploy` and confirm, unless created with `--auto`.

## C. Observability and future work

`gh run list` and `gh run watch` give remote job status/logs. Full metrics dashboards, release artifact retention, canary traffic shifting, automatic rollback, Jenkins-like job scheduling and K8s target adapters are **not yet implemented**. See [ROADMAP.md](ROADMAP.md).
