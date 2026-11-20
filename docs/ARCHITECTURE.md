# GitPilot Architecture (v0.5.1)

## Design principle

GitPilot is a **local Rust control plane**, not a 24/7 CI server. It handles authentication orchestration, local project discovery, Git operations, security scanning, and generation/monitoring of GitHub Actions workflows. **GitHub Actions** executes remote CI jobs; optional self-hosted Linux runners perform Docker Compose deployments.

## Workspace layout

Since v0.3.0 GitPilot is a Cargo workspace with one shared `Cargo.lock`. v0.4.0 adds the desktop app as a third member; `default-members` stays core + cli, so `cargo build`/`cargo install --path crates/gitpilot-cli` are CLI-only (`cargo test --workspace` also builds and tests the app crate):

```
Cargo.toml                    workspace (version 0.5.1, shared dependency versions)
crates/
  gitpilot-core/              the engine (library) - all logic, no terminal I/O
    src/ui.rs                 Ui trait, Event, Confirmation, ChildCommand, RecordingUi
    src/error.rs              typed errors: SecretsBlocked, SecurityGateFailed, MissingScope, Cancelled
    src/types.rs              Visibility, Target
    src/auth.rs               GitHub CLI (gh) login (+workflow scope) / refresh / switch / status, accounts + scopes, session cache
    src/config.rs             machine config + per-project gitpilot.toml
    src/project.rs            Private/, Public/ discovery, detection, clone
    src/git.rs                stage -> secret gate -> confirm -> commit -> fetch -> history gate -> push
    src/github.rs             publish / link / repo list + info via gh
    src/pipeline.rs           workflow generation, action pinning, validate, local CI, runs, deploy
    src/scan.rs               scanners (builtin, gitleaks, Semgrep, Trivy), report, gates
    src/secrets.rs            built-in high-confidence secret patterns
    src/security.rs           .gitignore baseline, sensitive filename screen
    src/process.rs            child process helpers (process::command: every spawn; optional no-console-window mode for GUIs)
    src/scaffold.rs           project new --template: bundled templates (templates/*.tmpl) + pinned create-next-app
    src/import.rs             project import: HealthReport, Proposal, apply via gitpilot/setup PR, PrInfo, merge
    src/servers.rs            connected servers (servers.toml), SSH test, runner install, deploy-key install
    src/branches.rs           branch list/new/switch/push, setup develop (+main protection), PR open/list/merge policy
    src/deploy.rs             deploy environments: env add/remove, GitHub environment + secrets, deploy jobs, deploy
    src/editor.rs             VS Code / Cursor detection, open project or file:line (--goto), open folder, open https URL
    src/ci_failures.rs        failed job/step + --log-failed tail, file:line refs (runner paths stripped), hints (v0.5.1)
    src/untrack.rs            Stop tracking: suggestions, plan (.gitignore diff), git rm --cached + gated commit (v0.5.1)
    src/local_deploy.rs       Deploy to This PC: Dockerfile generator, compose outside the repo, health check (v0.5.1)
    templates/                bundled template files (*.tmpl; placeholders {{name}} {{crate_name}} {{npm_name}} {{py_name}})
    tests/ui_flows.rs         engine flows through RecordingUi against real git + bare remotes
    tests/create_import.rs    project new / import / PR / merge / scope flows with a fake gh on PATH (unix)
    tests/branch_flows.rs     develop setup, feature/release PRs + merge policy, remote-only branches, security-only pipeline (unix)
    tests/deploy_flows.rs     servers + environments with fake ssh/gh/ssh-keygen, deploy script vs fake docker/curl
    tests/polish_flows.rs     v0.5.1: update/conflict/continue/abort, rebase + force-with-lease, stop tracking, gone branches, EOL-only, PR From, empty repo, dedupe, CI failures (unix)
  gitpilot-cli/               the `gitpilot` binary
    src/main.rs               Clap dispatch, error printing, exit code
    src/cli.rs                Clap definitions
    src/commands.rs           command handlers: call core with TerminalUi, print typed results
    src/terminal.rs           TerminalUi (events -> v0.2.1 text, Dialoguer confirm, inherited stdio)
    src/wizard.rs             interactive manager (Dialoguer)
    tests/cli_smoke.rs        binary-level tests
apps/desktop/                 desktop app (Tauri 2 + React/TypeScript + Vite)
  src/                        web view: App.tsx, screens/, components.tsx, api.ts, logic.ts (+ logic.test.ts)
  src-tauri/                  crate gitpilot-app (depends on gitpilot-core only)
    src/bridge.rs             TauriUi: events -> web view, confirm modal over a channel, streamed child output, gh device login
    src/commands.rs           the Tauri commands (the web view's only entry points)
    src/paths.rs              path validation (only workspace/registered projects)
    capabilities/main.json    exactly the app's commands + event listen + dialog open
    tauri.conf.json           window, strict CSP, NSIS bundle
```

```
Desktop / laptop (Windows, Linux, macOS)
    |
    | gitpilot-cli (Clap + Dialoguer + TerminalUi)      gitpilot-app (Tauri 2, TauriUi)
    |            \                                      /
    |             `----------- &dyn Ui ----------------'
    |                              |
    |                       gitpilot-core
    |       gh (auth, repos, runs)  git  gitleaks/Semgrep/Trivy (native or Docker)
    |
    `-- .github/workflows/gitpilot.yml
               +--> GitHub-hosted CI runner (lint/test/build) + Security scan job
               |            `--> GitHub Container Registry (optional)
               +--> self-hosted staging runner (optional)
               `--> self-hosted production runner (manual only)
```

**Rules for `gitpilot-core`:** no `println!`/`eprintln!`, no Dialoguer, no `process::exit`. Every operation takes `ui: &dyn Ui` when it reports progress, asks, or runs a user-visible child process, and returns a typed `serde::Serialize` result (`ScanReport`, `PipelineInitResult`, `PinResult`, `ValidateReport`, `PushOutcome`, `SyncOutcome`, `PublishResult`, `LinkOutcome`, `ProjectInfo`, `ProjectEntry`, `RepoInfo`, `RepoSummary`, `RunSummary`, `GitStatus`, `ConfigInfo`, `ToolsReport`, `LocalCiResult`, `DeployResult`). Errors are `anyhow::Error`; the ones a UI must show specially are typed (below). Clap derives on `Visibility`, `Target`, `Severity`, `ScanKind` are behind the core feature `clap` (enabled by the CLI only).

## The `Ui` trait

```rust
pub trait Ui: Send + Sync {              // v0.4.0: usable from worker threads
    fn event(&self, event: Event);                       // progress, notes, warnings, data
    fn confirm(&self, confirmation: &Confirmation) -> bool;   // every yes/no prompt
    fn run_child(&self, command: &ChildCommand) -> std::io::Result<ExitStatus>;
}
```

- `event` — `Event` is a `#[serde(tag = "type")]` enum, so an app can forward it to a web view unchanged:
  `StepStarted { kind, label }`, `StepFinished { kind, label, ok }` (kinds: `stage`, `secret_scan_staged`, `commit`, `fetch`, `secret_scan_history`, `push`, `create_repository`, `scanner`, `local_ci`),
  `Info`, `Notice`, `Warning`, `StagedFiles { files }`, `Unstaged`, `SecretFindings { scope, findings, blocking }`, `ScannerStatus { run }`, `ActionPins { pins }`, `PublishPlan`, `DeployPlan`, `LocalCiPlan`, `ChildOutput { program, line, stderr }`.
- `confirm` — `Confirmation { kind, prompt, default }`; kinds: `CommitAndPush`, `Publish`, `PublicRepository`, `LinkOrigin`, `Deploy(target)`, `LocalCi`. Returning `false` yields the `Cancelled` error. `--yes` is applied by the engine before asking, exactly as before: it skips `CommitAndPush`, `Publish` and `LocalCi`; `PublicRepository`, `LinkOrigin` and `Deploy` are always asked.
- `run_child` — git/gh operations whose output the user should see (`git add/commit/fetch/push/merge`, `gh repo create/clone/list/view`, `gh run list`, `gh workflow run`), the interactive ones (`gh auth login/switch/logout/setup-git` with `ChildPurpose::Auth`, `gh run watch` with `ChildPurpose::Watch`, `interactive = true`) and local CI builds. The default implementation runs the child with stdin closed and forwards every stdout/stderr line as `Event::ChildOutput` **while the process runs** (reader threads, v0.4.0; v0.3.0 buffered until exit); `ChildCommand::run_streaming` can also write bytes to stdin first. `TerminalUi` overrides it to inherit the terminal (v0.2.1 behaviour); `TauriUi` streams to the web view (below).

`RecordingUi` (public, in `ui.rs`) records events, confirmations and child commands (behind `Mutex`es, so it is `Send + Sync` too) and answers confirmations from a script; it drives the engine's tests and can drive front-end tests.

## Scanner availability and the Docker engine

`scan::docker_state()` distinguishes `Available`, `EngineDown` (Docker CLI installed, engine not answering: Docker Desktop stopped/starting or its `_ping` 500) and `Missing`. With the engine down, a scanner that would run through Docker reports `skipped: docker engine not running -> start Docker Desktop ...; quit Docker Desktop, run 'wsl --shutdown', start it again` instead of the install hint, and `scan --tools` / `ToolsReport` (`docker_state`, per-tool `engine_down`) say so. With no Docker CLI the v0.3.0 texts are unchanged.

## Desktop app

`apps/desktop` is a Tauri 2 app: React/TypeScript/Vite web view + the `gitpilot-app` crate, which depends on `gitpilot-core` only (plus `tauri`, `tauri-plugin-dialog`).

**TauriUi** (`src-tauri/src/bridge.rs`) implements `Ui` for one operation (`opId`):
- `event` -> `emit("gitpilot://event", {opId, event})` (the engine's serde JSON unchanged);
- `confirm` -> `emit("gitpilot://confirm", {id, opId, confirmation, timeoutSecs})`; the worker thread blocks on a channel until the web view calls `confirm_answer(id, accepted)`; no answer in 10 minutes = "no" (= `Cancelled`, files unstaged) and `gitpilot://confirm-closed` closes the modal;
- `run_child` -> output streamed as `ChildOutput` events. `ChildPurpose::Auth` (`gh auth login --web`, switch, logout, setup-git): stdout is a pipe, so gh runs non-interactively, prints the one-time code (sent as `gitpilot://auth {code}`) and the device URL; the app opens the fixed `https://github.com/login/device` (never a URL taken from output) and pre-answers gh's "Press Enter" prompt with a newline. The code banner is shown on every screen while the login waits.
- Cancel: `cancel_op(opId)` kills the operation's running child (`ChildCommand::run_streaming_until`) and turns an open confirmation into "no"; the command then returns `cancelled`. Screens stay mounted while switching pages, so a running login/push/scan keeps its progress. `ChildPurpose::Watch` is refused: the Actions screen polls `pipeline::runs` instead of `gh run watch`.

**Commands** (`src-tauri/src/commands.rs`): `app_info`, `auth_status`, `auth_login`, `auth_switch`, `auth_logout`, `projects_list`, `project_add`, `project_detail`, `project_ci`, `runs_list`, `push`, `sync`, `scan`, `scan_tools`, `open_editor`, `open_folder`, `open_url`, `confirm_answer`, `cancel_op`; v0.5.0: `auth_refresh`, `templates_list`, `project_new`, `project_clone`, `import_analyze`, `import_preview`, `import_apply`, `pr_status`, `pr_merge`, `pipeline_state`, `pipeline_resync`, `pipeline_eject`, and the servers/environments commands below (39). The app enables `auth::enable_session_cache` (account + OWNER/NAME reused for 10 min, invalidated on login/switch/logout/refresh); every project screen opened in a session stays mounted, so progress survives switching projects. All engine work runs on Tauri's blocking pool (never the main thread); one long operation per project (and one GitHub auth operation) at a time (`busy` error otherwise). Errors reach the web view as `{kind, message, details}` with kind `secrets_blocked` (details = findings), `security_gate_failed`, `missing_scope`, `import_blocked`, `cancelled`, `busy`, `invalid` or `error`.

**Security rules**
- Capabilities (`capabilities/main.json`): only `allow-<command>` for the 39 commands above (generated by `build.rs` via `AppManifest::commands`, so unlisted commands are not callable), `core:event:allow-listen/unlisten` and `dialog:allow-open`. No shell, fs, http or opener plugin; no remote URLs.
- CSP: `default-src 'self'; script-src 'self'; style-src 'self'; connect-src ipc: http://ipc.localhost; object-src 'none'; frame-src 'none'` (dev adds inline styles + the Vite websocket); `freezePrototype`.
- Paths: every project path is canonicalized and must equal a workspace (`Private/`, `Public/`) or registered project; finding files must be relative and stay inside the project (`editor::resolve_in_project`, symlinks resolved); `open_url` accepts only `https://github.com/...`; user names, op ids and commit messages are validated. No command takes a shell string; editors/explorer/browser are started with argument arrays.
- No tokens in the app: auth stays in gh / the OS credential store. On Windows child processes get `CREATE_NO_WINDOW` (`process::hide_console_windows`, app only).

## Typed errors

| Error | When | Payload |
|---|---|---|
| `SecretsBlocked` | push/publish secret gate found HIGH+ secrets | `findings`, `blocking`, `in_history` (staged files vs unpushed commits) |
| `SecurityGateFailed` | `pipeline run` security step failed (and `scan::enforce_gate`) | full `ScanReport` |
| `MissingScope` | a push/publish/import would change `.github/workflows/*` and the token lacks `workflow` | `scope`, `account` |
| `ImportBlocked` (`import`) | apply with ✗ checks in the HealthReport | `failed` checks |
| `Cancelled` | a confirmation was answered "no" | — |

Use `gitpilot_core::error::find::<T>(&err)` to recover them from an `anyhow::Error` chain. Their `Display` text is the v0.2.1 message, so the CLI output is unchanged.

## Core data

**Machine config** — obtained through `directories::ProjectDirs`, stored under the current user's OS-specific config directory. It includes `project_root`, `default_visibility`, and registered external project paths. This file never contains GitHub secrets.

**Project configuration** — `gitpilot.toml` in a project root. Stores detected type, default branch, action pins, security settings and optional deployment target **metadata only** (runner label, Compose path, local health check URL). Never place server credentials in the file.

**Pipeline** — `.github/workflows/gitpilot.yml`, generated from a supported adapter. Execution after pushing is done by GitHub Actions; GitPilot can list/watch runs through `gh`.

## Public/private semantics

`~/GitPilotProjects/Public` and `.../Private` are local categories, used **only as default suggestions** for NEW GitHub repositories. The remote visibility is explicitly set when creating a repository, and the publisher confirms upload. Moving a directory does not call GitHub's visibility-change API. Existing GitHub repositories can be cloned into their respective folders based on authoritative GitHub metadata.

## Authentication

First launch (`gitpilot`) checks `gh auth status`. If disconnected, it launches `gh auth login --web --git-protocol https --scopes workflow` (v0.5.0: GitHub rejects workflow-file pushes without that scope) and then `gh auth setup-git`. `gitpilot auth refresh` / the app's "Fix" button run `gh auth refresh -h github.com -s workflow`. Accounts and scopes come from `gh auth status --json hosts` when the installed gh supports it, else from the text output. Subsequent GitHub operations use the account selected in `gh`. Account switch uses `gh auth switch --user`. Each new PC authenticates independently.

## Safe Git workflow

1. Resolve project path using canonicalization; reject a child of some OTHER Git repository.
2. Initialize Git only for uninitialized source roots.
3. Add baseline `.gitignore` only if missing, then screen filenames and stage changes.
4. Built-in secret scan of staged files (blocks HIGH+, `SecretsBlocked`).
5. Ask confirmation; create a commit if staged changes exist. On cancel or any failure, files GitPilot staged are unstaged again (`Event::Unstaged`).
6. Create a new repository without replacing any existing remote or remote repo.
7. Fetch; push only if remote history permits a fast-forward. gitleaks scans exactly the unpushed range first (when installed natively). Never force push.
8. For existing repos, `sync` fetches first, accepts fast-forward only and stops on divergence.

## Adapter model (current)

Adapters are in `pipeline.rs` and map project markers to a fixed list of tool invocations. They do not dynamically execute user-provided TOML commands. Local execution goes through `Ui::run_child` with separate arguments and an explicit confirmation. Generated GitHub Actions YAML includes readable commands corresponding to the selected adapter.

## Extending adapters

To add a new language, implement detection in `project.rs`, add CI steps and setup actions in `pipeline.rs`, document its prerequisites, then add tests. Customisable pipelines (schema v2) are planned for v0.6.0.

## Why no central worker/queue yet?

A Jenkins-like system needs runner allocation, job isolation, queuing, webhook verification, logs, artifact storage, credentials, audit records, and controller high availability. GitHub Actions already provides most of these, so GitPilot deliberately delegates execution. A self-hosted orchestrator remains on the roadmap, not represented as complete.

## Create & import (v0.5.0)

**scaffold** — `create(ui, NewProjectRequest{name, template, visibility, publish, yes}) -> NewProjectResult`. Steps: validate name (letter/digit first, ≤100), refuse an existing folder, (publish: account, repo name free, `workflow` scope) -> `StepKind::Generator` (nextjs: `npx --yes create-next-app@16.4.6 NAME --ts --app --src-dir --eslint --tailwind --import-alias @/* --use-npm --disable-git --no-react-compiler --no-agents-md --no-agent-feedback --yes`, `ChildPurpose::Generator`, streamed + cancellable) -> `StepKind::Scaffold` (template files, README, .gitignore baseline, .gitattributes) -> `pipeline::init` (pins via gh) -> `git init -b main` -> `git::initial_commit` (stage review + staged secret gate) -> optional `github::publish`. Failure before the first commit removes the folder this run created.

**import** — `analyze(path) -> HealthReport` (read-only), `propose(ui, path, mode) -> Proposal`, `apply(ui, ImportRequest{path, mode, visibility, yes}) -> ImportOutcome::{PullRequest{pr: PrInfo, ...} | Publish{...}}`, `pr_status`, `find_setup_pr`, `merge(ui, path, number) -> PrInfo`. Modes `keep | side-by-side | take-over`. PR route: scope check -> fetch -> `git switch --no-track -c gitpilot/setup origin/<default>` -> write gitpilot files -> `git::commit_paths` (only those paths, staged gate, `CommitAndPush` confirm) -> `git::push_branch` (history gate `origin/<default>..HEAD`, refuses the default branch) -> `gh pr create` (`Event::PullRequestOpened`) -> switch back; before the push any failure resets the branch and deletes it. Merge: GitPilot's open setup PR, checks `success`, `ConfirmKind::MergePr` (never skipped) -> `gh pr merge --squash --delete-branch`.

**Managed workflow** — first line `# managed-by: gitpilot`; `gitpilot.toml` gains `managed` (default true) and `workflow_hash` (`sha256:<hex>` of what GitPilot wrote). `pipeline validate` reports `managed`, `marker`, `hand_edited`; `pipeline resync` overwrites (only files with the marker or the pre-v0.5 header), `pipeline eject` sets `managed = false` (pin/resync then refuse).

## Servers and deploy environments (v0.5.0)

**servers** — `Store` (machine-local `servers.toml`, no secrets): `add/list/get/remove`. `check(ui, name, server) -> ServerCheck` runs a read-only probe over `ssh -o BatchMode=yes ... sh -s` (script on stdin). `install_runner(ui, name, server, repo, private) -> RunnerInstall` (runner method): latest `actions/runner` release via gh, sha256 from the asset digest, registration token via `gh api -X POST .../registration-token`, install script on stdin (`config.sh --labels gitpilot-<server>`, `svc.sh install` with passwordless sudo, else one manual step). `generate_deploy_key` + `install_deploy_key` (ssh method).

**deploy** — `add_environment(ui, project, AddEnvironment) -> EnvironmentResult`: GitHub environment (`PUT repos/R/environments/E`, required reviewer when `approval`; fallback to repository secrets with suffix when unsupported), connect the server (runner or deploy key + `gh secret set` via stdin + `gh variable set`), `deploy/compose.yml` if missing, `[[environments]]` in gitpilot.toml and the managed workflow regenerated (`pipeline::rewrite_managed`). Workflow: `build_image` (push / dispatch with a target) -> `deploy_<env>` per environment (runner: `runs-on: [self-hosted, linux, gitpilot-<server>]`; ssh: `ubuntu-latest` + `ssh ... bash -s`), both piping the same `DEPLOY_SCRIPT` (compose up --wait, health check, rollback, history). `deploy(ui, project, env)` asks `ConfirmKind::DeployEnvironment` and runs `gh workflow run gitpilot.yml -f target=<env>`.

App: Servers screen (add/test/remove) and a project Deploy screen; commands `servers_list`, `server_add`, `server_remove`, `server_test`, `env_list`, `env_add`, `env_remove`, `deploy_env` (49 commands in total).

## Branches and pull requests (v0.5.0)

**branches** — `list(path) -> BranchList` (local + `origin/*`, ahead/behind, last commit, protected = default branch or `develop`, dirty files), `fetch`, `create(ui, path, name, from, push)`, `switch` (a GitHub-only branch is checked out tracking `origin/<name>`), `push_branch`. `setup_develop(ui, path) -> DevelopSetup`: clean tree required -> fetch -> `develop` from `origin/<default>` -> `integration_branch = "develop"` in gitpilot.toml + managed workflow regenerated (push triggers on both branches) -> `git::commit_paths` -> push -> `PUT repos/R/branches/<default>/protection` (PR required, 0 approvals, no force-push/deletion; failure on free private repos becomes a note). PRs: `open_pr(ui, path, base, title)` pushes the current branch first and refuses a dirty tree; `merge_pr(ui, path, n) -> MergeOutcome` requires green checks, asks `ConfirmKind::MergePr`, uses `--merge` for develop -> default (release) and `--squash --delete-branch` otherwise (protected heads are never deleted), then fast-forwards the local base. `git::push_branch` history-gates only `origin/<default>..HEAD` for a branch's first push.

**Environments and branches** — `[[environments]]` gain `branch` (default: the default branch); `auto_deploy` defaults to off, so a deploy happens only through `deploy` (confirm) and `gh workflow run --ref <branch> -f target=<env>`.

**Security-only pipeline** — `ProjectKind::Other` is never auto-detected; import picks it when no technology is found (a Warn, not a blocker). The `ci` job prints "Nothing to build"; the `security` job runs as for any project.

App: Branches & PRs screen; commands `project_remove`, `branches_list`, `branches_fetch`, `branch_create`, `branch_switch`, `branch_push`, `develop_setup`, `prs_list`, `pr_open`, `pr_merge_branch`. `project_ci` returns `CiState{on_github, has_workflow, run}` for the Projects CI column.

## Polish (v0.5.1)

- `branches::update_from` (merge default, rebase only per `rebase_check`), `in_progress` (MERGE_HEAD /
  rebase-merge state), `continue_update` (refuses while conflict markers remain; stages the resolved
  files, staged secret gate, `commit --no-edit` / `rebase --continue` with `core.editor=:`),
  `abort_update`, `force_push_rebased` (`--force-with-lease=<ref>:<last fetched sha>`, confirm
  `ForcePush`), `delete_local` (only when the tip is on GitHub or is a merged PR's head; confirm
  `DeleteBranch`), `BranchInfo.gone` from `%(upstream:track)`.
- `branches::open_pr(.., head)` pushes a non-current branch with `git::push_named_branch` (history gate,
  fast-forward only).
- `import`: `ApplyRoute::PublishInto` + `empty_repo` ✗ for an existing empty GitHub repository
  (`git::publish_into_empty`), `line_endings` ⚠ via `git::eol_only_changes`, `build_output_tracked` ⚠.
- `project`: registration de-duplicated by canonical path; `remove_from_list` hides workspace folders
  (`hidden_projects` in config.toml) or unregisters; files are never touched.
- New events/confirmations: StepKind `update`, `docker`, `untrack`; ConfirmKind `stop_tracking`,
  `delete_branch`, `force_push` (red), `local_deploy`.
- App: 17 new commands (capabilities grow only by their `allow-*`); `open_url` hosts github.com,
  docs.github.com, semgrep.dev; git informational stderr is no longer shown red.
