# GitPilot

Portable GitHub project manager and CI/CD workflow generator, written in Rust.

GitPilot connects to GitHub through GitHub CLI, manages Private/Public project workspaces,
publishes and syncs repositories safely (no force-push, no history rewrite), generates GitHub
Actions CI/CD workflows for Rust, Node.js, Python, Go, .NET, static and Docker projects, and
**scans projects for secrets, vulnerable code, vulnerable dependencies and misconfigurations**.

## Requirements

- Rust (stable, edition 2024), Git, GitHub CLI (`gh`)
- Security scanners (optional but recommended): gitleaks, Semgrep, Trivy 0.69.3 —
  or Docker, which GitPilot uses to run any scanner that is not installed

## Quick start

```sh
cargo install --path crates/gitpilot-cli
gitpilot auth login            # browser login via GitHub CLI (incl. the `workflow` scope)
gitpilot workspace init        # creates Private/ and Public/
gitpilot                       # interactive manager
```

## Create & import (v0.5.0)

| Task | Command |
|---|---|
| New project from a template | `gitpilot project new NAME --template rust\|node-ts\|python\|static\|docker\|nextjs [--public] [--publish] [--develop] [--open]` |
| Onboard an existing project via PR | `gitpilot project import --path PATH [--mode keep\|side-by-side\|take-over] [--dry-run]` |
| Setup PR checks / merge when green | `gitpilot project pr --path PATH [--merge]` |
| Add the `workflow` scope | `gitpilot auth refresh` |
| Stop tracking a registered folder | `gitpilot project remove NAME_OR_PATH` (files and GitHub untouched) |
| App needs a DB / secret to build | `[ci]` in gitpilot.toml (auto-detected for Prisma + Postgres), then `gitpilot pipeline resync` |
| Hand-edited GitPilot workflow | `gitpilot pipeline resync` (overwrite) or `gitpilot pipeline eject` (stop managing) |

New projects get README, `.gitignore`, `.gitattributes`, `gitpilot.toml`, a SHA-pinned workflow,
`git init -b main` and a first commit through the secret gate. Templates are bundled (offline);
`nextjs` runs the pinned `create-next-app@16.4.6`. Import is read-only until you apply; applying
writes only `gitpilot.toml` + `.github/workflows/gitpilot.yml` (take-over also removes the other
workflow files) on branch `gitpilot/setup` and opens a pull request — the default branch is never
pushed. Generated workflows start with `# managed-by: gitpilot`; files without it are never overwritten.
A folder with nothing GitPilot can build (documents, designs, unknown tech) gets a security-only
pipeline (`kind = "other"`: secret + dependency/config scanning, no build).

## Branches, pull requests and releases (v0.5.0)

```sh
gitpilot branch setup-develop              # develop from main, pushed; main protected where the plan allows
gitpilot branch new feature/login          # from develop (or main), switched to and pushed
gitpilot push -m "Login page"              # work as usual
gitpilot pr open                           # feature/* -> develop (develop -> main = release PR)
gitpilot pr list
gitpilot pr merge 7                        # only when every check is green; you confirm
gitpilot branch list | switch NAME | push
```

Feature PRs are squash-merged and the branch deleted; release PRs (develop -> main) use a merge commit
and never delete develop. A new branch's first push scans only the commits that are not on GitHub's
default branch yet. Branch protection on private repositories needs GitHub Pro/Team; without it GitPilot
still only ever merges through pull requests.

## Polish (v0.5.1)

| Task | App | CLI |
|---|---|---|
| Why did CI fail? (job/step, last log lines, file:line, hints) | Actions → Why it failed → Open in VS Code | `gitpilot pipeline failures [--run ID] [--open]` |
| Stop tracking `.env`, `node_modules/`… (stays on disk, `.gitignore` rule, gated commit) | Push & Sync → Stop tracking | `gitpilot untrack PATH... [--dry-run]` |
| Update a feature branch from develop (merge; rebase opt-in) with conflict Continue/Abort | Branches & PRs → Update from… | `gitpilot branch update --from develop [--rebase]`, `branch continue`, `branch abort`, `branch force-push` |
| PR from a branch that is not checked out | Branches & PRs → Pull request → From | `gitpilot pr open --from feature/x --base develop` |
| Delete the local copy of a branch merged/deleted on GitHub | Branches & PRs → Delete local copy | `gitpilot branch delete-local NAME` |
| Run the project in Docker Desktop on this PC (health check, Logs, Stop) | Deploy → This PC | `gitpilot local plan/up/status/logs/down` |

History is never rewritten automatically: Stop tracking warns when files are already in GitHub's
history (rotate secrets; GitHub's guide for cleaning history). Rebase is offered only for feature
branches; a pushed one needs your own commits only and a confirmed `--force-with-lease` push;
`main`/`develop` are never force-pushed. Deploy to This PC keeps its compose file, a generated
local-only Postgres password and `AUTH_SECRET` outside the repository (GitPilot's data folder).

## Common commands

| Task | Command |
|---|---|
| Publish a project as a private repo | `gitpilot publish --path PATH --private` |
| Commit and push (secret-gated) | `gitpilot push --path PATH -m "message"` |
| Fast-forward sync | `gitpilot sync --path PATH` |
| Generate CI (+ security job) | `gitpilot pipeline init --path PATH` |
| Generate CI + Docker/GHCR deploy | `gitpilot pipeline init --path PATH --with-deploy` |
| Run CI + security locally | `gitpilot pipeline run --path PATH` |
| Lock Actions to commit SHAs | `gitpilot pipeline pin --path PATH` |
| Security scan | `gitpilot scan --path PATH` |
| Scan a built image too | `gitpilot scan --path PATH --image myapp:latest` |
| Which scanners are available | `gitpilot scan --tools` |
| GitHub Actions status | `gitpilot pipeline status --path PATH` |

`gitpilot scan` exits non-zero when a finding is at or above `fail_on` (default `high`),
so it can gate scripts and hooks. `--json report.json` writes the full report.

## Servers and deploy environments (v0.5.0)

Connect a server once, then deploy any project to it as a named environment:

```sh
gitpilot server add uat --host 10.0.0.15 --user deploy --method runner   # internal / VPN server
gitpilot server add prod --host app.example.com --user deploy --method ssh
gitpilot server test uat                       # SSH key login, Docker, Compose, curl, sudo, deploy folder
gitpilot env add uat --server uat --branch develop   # in a project: UAT tracks develop
gitpilot env add prod --server prod --approval # deploy on demand, after your approval on GitHub
gitpilot push -m "Add deploy environments"     # activates the regenerated workflow
gitpilot deploy uat                            # confirm, then GitHub Actions deploys develop to UAT
gitpilot deploy prod                           # red confirmation, then GitHub Actions deploys
```

- Deploys happen only when you run `deploy` and confirm (add `--auto` to `env add` to deploy on every push
  to that environment's branch instead).
- `runner`: GitPilot installs GitHub's runner on the server over SSH (download verified with GitHub's
  published sha256, registration token only on stdin). The runner calls GitHub, so no inbound ports.
  Private repositories only.
- `ssh`: GitPilot creates a dedicated deploy key, installs it restricted (no forwarding, no pty) on the
  server and stores key, known_hosts and host/user/port in the GitHub environment; the local copy is deleted.
- Every deploy: CI + security must pass, the image is built, Trivy-scanned and pushed to GHCR, then the
  server runs `docker compose up --wait` with `deploy/compose.yml`, checks the health URL and on failure
  rolls back to the previous image (`<deploy_dir>/<project>/<env>/history.log`). Secrets stay in the
  server's `.env`, never in git. No hosts or secrets are written to the repository.

## Layout (v0.5.1)

GitPilot is a Cargo workspace:

| Crate | What it is |
|---|---|
| `crates/gitpilot-core` | The engine (library): auth, config, projects, Git, GitHub, pipelines, scanning. No terminal I/O; reports progress through a `Ui` trait and returns typed, serializable results. |
| `crates/gitpilot-cli` | The `gitpilot` binary: Clap commands, the Dialoguer wizard and `TerminalUi`. |
| `apps/desktop` | The desktop app (Tauri 2 + React/TypeScript): crate `gitpilot-app` on the same `gitpilot-core`. |

See `docs/ARCHITECTURE.md`.

## Desktop app

Screens: GitHub account (login with browser, switch, logout), Projects (Private/Public/registered,
technology, CI badge, add folder), project Overview (branch, origin, changed files, Open in VS Code /
folder / GitHub), Push & Sync (staged-file review, confirm modal, live gate steps, secret findings with
file:line and "Open in VS Code"), Security (scanner status incl. "Docker engine not running", findings
-> open at line, gate result) and Actions (recent runs, live refresh while a run is in progress).
v0.5.0 adds New project (template cards -> name/visibility -> options -> live progress -> Open in
VS Code / GitHub / Actions), Add existing (folder or clone -> read-only health report ✓/⚠/✗ -> CI mode ->
YAML preview -> Apply via PR -> live PR checks -> Merge when green), token scopes with a "Fix" button
on Account, and Re-sync / Eject for hand-edited workflows on Overview.

Requires Node.js 20+ and, on Windows, the WebView2 runtime (preinstalled on Windows 10/11).

```sh
cd apps/desktop
npm ci
npm run tauri dev      # development window
npm run tauri build    # release exe + NSIS installer (target/release, target/release/bundle/nsis)
```

## Documentation

- `docs/SECURITY.md` — security model and scanning
- `docs/CI_CD_GUIDE.md` — CI/CD setup and deployment runbook
- `docs/ARCHITECTURE.md`, `docs/ROADMAP.md`
- `examples/gitpilot.toml` — every per-project option with defaults

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked          # core + cli + desktop app crate
cargo install --path crates/gitpilot-cli --force --locked
cd apps/desktop && npm ci && npm run typecheck && npm test && npm run build
node e2e/run.cjs                          # optional: mocked-IPC Playwright click-through (needs playwright)
```
