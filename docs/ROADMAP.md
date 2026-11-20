# GitPilot Development roadmap

## Release line

| Version | Content |
|---|---|
| v0.2.0 | Security scanning (`gitpilot scan`, push/publish secret gates, security CI job) |
| v0.2.1 | Engine fixes: SHA-pinned actions, Windows shims, Yarn/Go/Python CI fixes, unstage on cancel |
| v0.3.0 | Engine split: `gitpilot-core` library (Ui trait, typed results/errors) + `gitpilot-cli`; behaviour unchanged |
| v0.4.0 | Desktop app MVP (Tauri 2) on `gitpilot-core`: account, projects + CI badge, push with review/gates, security, actions; core: `Ui: Send + Sync`, streamed child output, Docker engine-down status, editor module |
| v0.5.0 | Create & import: bundled templates (rust, node-ts, python, static, docker) + pinned create-next-app; import with read-only health report and onboarding PR (`gitpilot/setup`, checks, merge when green); managed workflow marker + hash (re-sync/eject); login requests the `workflow` scope, MissingScope pre-check; app session auth cache, single fetch in sync; servers + deploy environments (runner/ssh, confirm-only deploys, rollback); branches + PRs (`develop`, feature squash, release merge, merge when green); security-only pipeline for folders with nothing to build |
| v0.6.0 | Customisable pipelines (gitpilot.toml schema v2) |
| v0.7.0 | Deployment hardening: deploy history screen, manual rollback button, multi-server environments, org-level runners (connect server + environments + automatic rollback, branches/PRs were pulled into v0.5.0) |
| v1.0 | Signed installers, auto-update, docs |

## What is in v0.1.0 source

- Rust CLI with a first-run interactive GitHub connect wizard.
- GitHub.com login/status/switch/logout through GitHub CLI, with machine-local credentials.
- Per-user OS configuration + configurable workspace (Private/Public) + external project registration.
- Clone existing GitHub repos into Private/Public based on remote visibility.
- Safe local Git init, stage, commit, push, fast-forward sync; refusal to force-push or overwrite origin.
- Repository creation with explicit visibility; existing-repo linking.
- Static technology detection and GitHub Actions CI templates for Rust, Node, Python, Go, .NET, static HTML, and Docker.
- Optional container CI/CD: Docker -> GHCR -> self-hosted Linux Compose runner staging and manually triggered production.
- Local CI command execution, basic pipeline validation, and GitHub Actions runs listing/watch.
- Unit tests for pure helper functions and GitPilot's own Actions CI workflow.

## Phase-by-phase extensions

| Phase | Milestone | Status / acceptance criteria |
|---|---|---|
| 1 — CLI foundations | Commands, config, error handling, tests | Implemented in source; runtime verification required |
| 2 — GitHub accounts | Login/switch/whoami without embedded credentials | Implemented via gh; test on Windows |
| 3 — Project registry | Discover/private/public/clone | Implemented (one-level scan + registered paths) |
| 4 — Safe Git | Push/sync/link/new projects | Implemented; future integration tests with temporary remotes |
| 5 — Repo lifecycle | Create private/public, view/list | Implemented via gh; verify live with test account |
| 6 — Pipeline adapters | Rust/Node/Python/Go/.NET/HTML/Docker | Implemented baseline; tune monorepos and versions |
| 7 — CI pipeline | Remote GitHub Actions lint/test/build + local checks | Generated; validate runs with fixture repositories |
| 8 — Release management | Versioned release artifacts, changelog, SHA digests | **Not yet implemented** |
| 9 — CD targets | Docker/GHCR + self-hosted staging/production | Generated; requires real infrastructure and live testing |
| 10 — Monitoring & rollback | Deploy health, history, rollback | Health check in workflows; broader tooling pending |
| 11 — Rich dashboard | Ratatui TUI with live status across projects | **Not yet implemented** |
| 12 — Distribution | Portable signed binaries, installer, release automation | Source installers provided; release packaging pending |

## Near-term quality tasks

1. Build and run unit tests on Windows and Linux; include a checked-in `Cargo.lock`.
2. Add Git/gh integration tests using local bare remotes (done for push/secret gates in v0.3.0, `crates/gitpilot-core/tests/ui_flows.rs`) and a disposable GitHub account.
3. Make CI adapter versions configurable per project and support monorepos/workspaces.
4. Use verified pinned Actions commits or GitHub workflow dependency lockfiles.
5. Integrate dedicated secret scanning including *past Git history* before publishing.
6. Add dry-run mode, JSON output, safer git staging selection, backup of app settings.
7. Model CI as typed steps with dependencies and an adapter/plugin interface.
8. Add artifact packaging, release tags, build cache and deployment audit logs.
9. Add real rollback and environment protection enforcement.
10. Test self-hosted runners with a disposable staging machine and intentional failure injection.

## Why this separation matters

A universal pipeline *manager* is achievable as a local CLI because it delegates build execution to existing runners. A fully self-hosted CI controller needs a database, isolated workers, job queue, signed webhooks, scheduler, secret store, resource limits, logs, retention, and multi-tenant auth. Those are separate product phases, not hidden promises of v0.1.0.
