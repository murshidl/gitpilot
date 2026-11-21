# Security notes

This project operates on source repositories and can trigger deployments. Treat it as privileged software.

## Identity

- GitPilot uses `gh auth login` rather than requesting account passwords.
- `gh` normally stores credentials in the OS credential store; on machines without credential-manager support GitHub CLI can fall back to a local token file. Do not sync that file between machines.
- Each computer authenticates separately. `gh auth switch --user USER` changes the active GitHub.com account and therefore the user whose repositories can be modified.
- Git author identity (`git config user.name` / `user.email`) is separate from GitHub authentication.

## Repositories

- Default repository visibility: Private.
- Public publishing requires explicit warning/confirmation.
- No force push, hard reset, deletion or remote override operations are implemented.
- Existing origin links are never replaced silently.
- No auto-merge of unrelated or diverged histories.
- GitPilot checks dangerous filenames and the 100 MiB regular Git limit, then content-scans staged files for secrets (built-in patterns) and, when gitleaks is installed, scans every commit about to be pushed. See **Security scanning** below.
- Public CI workflows may execute source code from forks via pull requests on GitHub-hosted runners; do not provide production secrets to these CI jobs.

## Builds

- The local `pipeline run` command executes package build scripts and is unsafe on untrusted repositories. GitPilot requests consent, then uses an argument-array based process runner to avoid shell interpolation from input file names.
- The generated workflow should be code-reviewed and dependency versions pinned/locked before production.
- The runner image/toolchains may change over time. Lock language dependencies and use least-privilege GitHub Actions token permissions.

## Deployments

- CD is disabled unless explicitly requested.
- Self-hosted runners should be dedicated to a trusted deployment workload, with narrow network access and protected environment secrets.
- Docker access is root-equivalent on Linux. Never attach a production host's Docker socket to CI jobs for untrusted pull requests.
- Production deployment requires manual dispatch; guard dispatch rights through GitHub branch/environment permissions. GitPilot's CLI confirmation does not constrain users who can trigger workflows in GitHub UI.
- Keep private environment configuration files and secrets outside the Git repository.
- The generated health check confirms an HTTP endpoint returns a successful status; it cannot by itself validate business functionality, database compatibility, or safe rollbacks.
- There is no automatic migration rollback. Take backups and use separate migration procedures.

## Security scanning

`gitpilot scan` runs four scanner categories and applies one gate (`fail_on`, default `high`):

| Category | Tool | Finds |
|---|---|---|
| Secrets | built-in patterns + gitleaks (full Git history) | API keys, tokens, private keys, credentialed URLs |
| Code (SAST) | Semgrep (`p/default` rules) | Injection, XSS, unsafe deserialisation, dangerous APIs, bug patterns |
| Dependencies | Trivy | Known CVEs in lockfiles (npm/pnpm/yarn, Cargo, pip/poetry, Go, NuGet, ...) |
| Config / IaC | Trivy misconfiguration checks | Root containers, missing healthchecks, insecure compose/K8s/Terraform |
| Container (optional) | Trivy image | Vulnerable OS/library packages in a built image (`--image`, and in CI before push) |

Each external scanner runs natively when installed, otherwise from its pinned Docker image, otherwise it is reported as skipped (coverage incomplete). If the Docker CLI is installed but its engine is not running, the scanner is reported as `skipped: docker engine not running` with the restart steps (not as missing). `gitpilot scan --tools` shows what is available.

The desktop app (v0.4.0) holds no tokens, exposes only its own commands to the web view (no shell/fs/http permissions, strict CSP), and accepts only paths of workspace/registered projects; see docs/ARCHITECTURE.md.

Where scanning happens:

1. **Before commit** (`push`, `publish`): built-in secret scan of staged files. High/critical findings block.
2. **Before push** (`push`, `publish`, `sync`): gitleaks scan of exactly the unpushed commits (or full history on first publish). A secret deleted in a later commit is still blocked, because it would otherwise reach GitHub through history.
3. **Local CI** (`pipeline run`): the full scan runs after build/test.
4. **GitHub Actions**: a parallel `security` job on every push, pull request and a weekly schedule (new CVEs appear without code changes). Deploy jobs require it to pass; the built image is scanned before it is pushed to GHCR.

Scanner images are pinned (`gitleaks v8.30.1`, `semgrep 1.185.0`, `trivy 0.69.3`). Trivy 0.69.4–0.69.6 and `aquasecurity/trivy-action` <= 0.34.2 were compromised in March 2026 (GHSA-69fq-xp46-6x23); GitPilot therefore runs scanner images directly instead of third-party scanner actions. For maximum assurance pin by digest in `gitpilot.toml` (`[security.images] trivy = "aquasec/trivy@sha256:..."`).

Suppressing findings: add `gitpilot:allow-secret` (or `gitleaks:allow`) on a documented test-fixture line, or exclude paths with `[security] ignore = ["tests/fixtures/**"]`. Never suppress a real credential: rotate it.

Limits: scanners reduce risk, they do not prove absence of vulnerabilities. Semgrep community rules are pattern-based (no cross-file taint analysis); business-logic and authorization flaws need code review and penetration testing.

## Actions hardening

GitHub's official guidance recommends permissions scoped per job and SHA-pinned actions. Since v0.2.1, `pipeline init` resolves each action tag to its commit SHA with `gh` and writes `uses: owner/repo@<sha> # tag`; `gitpilot pipeline pin` refreshes the pins and `pipeline validate` warns about any unpinned action. Scanner images can be pinned by digest under `[security.images]`.

Docs: https://docs.github.com/en/actions/reference/security/secure-use

## Create & import (v0.5.0)

- Login requests the `workflow` OAuth scope; pushes, publishes and imports that would change
  `.github/workflows/*` fail early with `MissingScope` when the active token lacks it
  (fix: `gitpilot auth refresh`). Fine-grained tokens without reported scopes are not pre-checked.
- `project new` never overwrites an existing folder; bundled templates need no network; the Next.js
  generator is pinned (`create-next-app@16.4.6`, every option explicit, telemetry off). The first
  commit goes through the same staged-file review and secret gate as every push.
- `project import` analysis is read-only (no fetch, `git --no-optional-locks`). Applying requires a
  clean working tree and no ✗ checks (tracked `.env*`, keys/credential files, secrets at HIGH+, files
  over 100 MiB, unmanaged `gitpilot.yml`). It commits only GitPilot-owned paths on `gitpilot/setup`
  (unexpected staged paths abort), pushes that branch through the history gate with the range
  `origin/<default>..HEAD`, never pushes the default branch and never force-pushes. Merge is offered
  only for GitPilot's open setup PR with all checks green and always asks (`merge_pr`).
- Generated workflows start with `# managed-by: gitpilot` and their sha256 is stored in
  gitpilot.toml; hand edits are reported, and files without the marker are never overwritten.

## Servers and deploy environments (v0.5.0)

- GitPilot stores only server name, host, user, port, method and deploy folder on the PC
  (`servers.toml` next to config.toml). SSH logs in with the user's own key (`BatchMode=yes`, no
  password prompts, host key pinned on first use with `StrictHostKeyChecking=accept-new`).
- Remote scripts (test, runner install, deploy-key install) travel on ssh's stdin; the runner
  registration token and deploy private key never appear in argv, events or logs (`ChildCommand.stdin`
  is not serialized and its Debug output is redacted).
- Runner method: refused for public repositories; the runner tarball is verified against the sha256
  digest GitHub publishes for the release asset (no digest = no install); runner label `gitpilot-<server>`.
- SSH method: a dedicated ed25519 key per environment, installed with `no-agent-forwarding,
  no-port-forwarding,no-X11-forwarding,no-pty`; private key and known_hosts are GitHub environment
  secrets (repository secrets with an `_<ENV>` suffix when the plan has no environments); the local key
  file is deleted immediately. The deploy job uses `StrictHostKeyChecking=yes` with the pinned host key.
- Deploy jobs run only from the default branch, after `ci` + `security` and the image scan; production
  can require a GitHub required-reviewer approval and is always confirmed in red in GitPilot. The GHCR
  token reaches the server only via `docker login --password-stdin` and is unset/logged out after use.

## Branches and releases (v0.5.0)

- GitPilot merges only through pull requests whose checks are all green, after an explicit confirmation
  (never skipped by `--yes`). It never force-pushes and never deletes `main`/`develop`.
- `setup-develop` asks GitHub to protect the default branch (pull request required, no force-push, no
  deletion). On free private repositories GitHub refuses; GitPilot reports it and keeps working PR-only.
- Deploys are manual by default: `deploy <env>` asks for confirmation (red for production-like names) and
  production can additionally require approval in the GitHub environment.

## Polish (v0.5.1)

- Stop tracking commits only its own change (refuses with other staged changes), through the staged
  secret gate and a confirmation; on "no" the index and `.gitignore` are restored. It warns when the
  files are already in GitHub's history and links GitHub's guide; history is never rewritten.
- Update from a base branch never force-pushes `main`/`develop`/the default branch. Rebase is offered
  for unpushed feature branches, or pushed ones whose commits (beyond the base) are all yours; their
  push is a separate red confirmation using `--force-with-lease` with the last fetched commit.
- Continue refuses while conflict markers remain and runs the staged secret gate before committing.
- Delete local copy only deletes a branch whose tip is on GitHub (contained in a remote branch or the
  head of a merged pull request), never `main`/`develop`/the current branch, always after a confirm.
- Deploy to This PC: always confirmed (it runs the project's build scripts in Docker); ports bound to
  127.0.0.1; the compose file, a random local Postgres password and a random `AUTH_SECRET` (OS
  randomness) are stored in GitPilot's data folder, never in the repository; the generated
  `.dockerignore` keeps `.env*` and keys out of image builds; generated files are never overwritten.
- The app opens only https links on github.com, docs.github.com and semgrep.dev.
