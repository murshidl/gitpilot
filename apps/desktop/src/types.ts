// Shapes of the engine's serde JSON (gitpilot-core) and the app commands.

export type Severity = "info" | "low" | "medium" | "high" | "critical";
export type Category = "secret" | "code" | "dependency" | "config" | "container";

export interface Finding {
  scanner: string;
  category: Category;
  severity: Severity;
  rule: string;
  title: string;
  file: string | null;
  line: number | null;
  package: string | null;
  fix: string | null;
}

export interface ScannerRun {
  category: string;
  tool: string;
  mode: string;
  outcome: string;
}

export interface ScanReport {
  project: string;
  fail_on: Severity;
  passed: boolean;
  scanners: ScannerRun[];
  findings: Finding[];
}

export type DockerState = "available" | "engine_down" | "missing";

export interface ToolsReport {
  docker: boolean;
  docker_state: DockerState;
  tools: { name: string; mode: string | null; engine_down: boolean; install_hint: string }[];
}

export type StepKind =
  | "stage"
  | "secret_scan_staged"
  | "commit"
  | "fetch"
  | "secret_scan_history"
  | "push"
  | "create_repository"
  | "scanner"
  | "local_ci"
  | "scaffold"
  | "generator"
  | "branch"
  | "pull_request"
  | "merge"
  | "server"
  | "environment"
  | "update"
  | "docker"
  | "untrack";

export type EngineEvent =
  | { type: "step_started"; kind: StepKind; label: string }
  | { type: "step_finished"; kind: StepKind; label: string; ok: boolean }
  | { type: "info" | "notice" | "warning"; message: string }
  | { type: "staged_files"; files: string[] }
  | { type: "unstaged" }
  | {
      type: "secret_findings";
      scope: "staged_files" | "unpushed_commits";
      findings: Finding[];
      blocking: number;
    }
  | { type: "scanner_status"; run: ScannerRun }
  | { type: "child_output"; program: string; line: string; stderr: boolean }
  | { type: "pull_request_opened"; number: number; url: string }
  | { type: "action_pins" | "publish_plan" | "deploy_plan" | "local_ci_plan" };

export type ConfirmKind =
  | "commit_and_push"
  | "publish"
  | "public_repository"
  | "link_origin"
  | "local_ci"
  | "merge_pr"
  | "deploy_environment"
  | "stop_tracking"
  | "delete_branch"
  | "force_push"
  | "local_deploy"
  | { deploy: "staging" | "production" };

export interface ConfirmRequest {
  id: number;
  opId: string;
  confirmation: { kind: ConfirmKind; prompt: string; default: boolean };
  timeoutSecs: number;
}

export interface CommandError {
  kind:
    | "secrets_blocked"
    | "security_gate_failed"
    | "missing_scope"
    | "import_blocked"
    | "cancelled"
    | "busy"
    | "invalid"
    | "error";
  message: string;
  details?: {
    findings?: Finding[];
    blocking?: number;
    in_history?: boolean;
    scope?: string;
    account?: string;
    failed?: Check[];
  };
}

export interface Editor {
  kind: "vs_code" | "cursor";
  name: string;
  program: string;
}

export interface AppInfo {
  version: string;
  platform: string;
  editors: Editor[];
}

export interface AuthStatus {
  gh_installed: boolean;
  git_installed: boolean;
  logged_in: boolean;
  user: string | null;
  accounts: string[];
  scopes: string[] | null;
  missing_scopes: string[];
  structured: boolean;
}

export interface ProjectRow {
  label: string;
  group: string;
  name: string;
  path: string;
  kind: string | null;
  kind_label: string;
}

export interface GitStatus {
  directory: string;
  branch: string;
  origin: string;
  changes: string;
}

export interface ProjectDetail {
  path: string;
  kind_label: string;
  is_repo: boolean;
  git: GitStatus | null;
  changes: { status: string; file: string }[];
  github_url: string | null;
  has_pipeline_config: boolean;
  note: string | null;
  /** Changed files that differ only in CRLF/LF line endings. */
  eol_only?: string[];
  in_progress?: InProgress | null;
}

export interface RunSummary {
  id: number;
  title: string;
  workflow: string;
  branch: string;
  event: string;
  status: string;
  conclusion: string;
  created_at: string;
  url: string;
}

export interface PushOutcome {
  committed: boolean;
  branch: string;
  history_scanned: boolean;
}

export interface SyncOutcome {
  branch: string;
  fast_forwarded: boolean;
  history_scanned: boolean;
}

// ---------------------------------------------------------------- Phase 4: create & import

export type Visibility = "private" | "public";
export type TemplateId = "rust" | "node-ts" | "python" | "static" | "docker" | "nextjs";
export type ProjectKind = "rust" | "node" | "python" | "go" | "dotnet" | "static" | "docker" | "other";

export interface TemplateInfo {
  id: TemplateId;
  title: string;
  description: string;
  kind: ProjectKind;
  requires: string[];
  needs_network: boolean;
}

export interface PinStatus {
  action: string;
  sha: string | null;
}

export interface PublishResult {
  repository: string;
  url: string;
  visibility: Visibility;
  history_scanned: boolean;
}

export interface NewProjectResult {
  name: string;
  path: string;
  template: TemplateId;
  kind: ProjectKind;
  visibility: Visibility;
  files: string[];
  commit: string;
  workflow: string;
  pins: PinStatus[];
  warnings: string[];
  published: PublishResult | null;
  develop: DevelopSetup | null;
}

export type Level = "ok" | "warn" | "fail";

export interface Check {
  id: string;
  level: Level;
  title: string;
  detail: string | null;
}

export type CiMode = "keep" | "side-by-side" | "take-over";
export type ApplyRoute = "pull_request" | "publish" | "publish_into";

export interface HealthReport {
  path: string;
  name: string;
  technology: ProjectKind | null;
  technology_label: string;
  framework: string | null;
  package_manager: string | null;
  lockfile: string | null;
  scripts: { name: string; command: string }[];
  workflows: { path: string; managed: boolean }[];
  dockerfile: boolean;
  compose: string[];
  git: {
    is_repo: boolean;
    nested: boolean;
    has_commits: boolean;
    branch: string | null;
    default_branch: string | null;
    origin: string | null;
    github_repo: string | null;
    dirty: string[];
    ahead: number | null;
    behind: number | null;
    remote_empty?: boolean | null;
    line_ending_files?: string[];
  };
  monorepo: string[];
  has_gitpilot_config: boolean;
  secret_findings: Finding[];
  checks: Check[];
  gitignore_suggestions: string[];
  tracked_build_output?: UntrackSuggestion[];
  blocking: boolean;
  route: ApplyRoute;
}

export interface Proposal {
  mode: CiMode;
  route: ApplyRoute;
  config_toml: string;
  workflow_yaml: string | null;
  writes: string[];
  deletions: string[];
  /** Rules appended to .gitignore in the setup pull request (PR route only). */
  gitignore_additions?: string[];
  branch: string;
  base: string | null;
  pins: PinStatus[];
  warnings: string[];
}

export type ChecksState = "none" | "pending" | "success" | "failure";

export interface PrCheck {
  name: string;
  status: string;
  conclusion: string;
  url: string;
}

export interface PrInfo {
  repository: string;
  number: number;
  url: string;
  state: string;
  title: string;
  head: string;
  base: string;
  mergeable: string;
  checks: PrCheck[];
  checks_state: ChecksState;
}

export type ImportOutcome =
  | {
      route: "pull_request";
      pr: PrInfo;
      branch: string;
      base: string;
      files: string[];
      deletions: string[];
      history_scanned: boolean;
    }
  | { route: "publish"; result: PublishResult; files: string[] }
  | { route: "publish_into"; repository: string; branch: string; history_scanned: boolean; files: string[] };

export interface ValidateReport {
  name: string;
  kind: ProjectKind;
  workflow: string;
  deploy_enabled: boolean;
  modified: boolean;
  unpinned: string[];
  managed: boolean;
  marker: boolean;
  hand_edited: boolean;
}

export interface ManagedResult {
  workflow: string;
  managed: boolean;
  workflow_hash: string;
}

// ---------------------------------------------------------------- servers + environments

export type ConnectMethod = "runner" | "ssh";

export interface Server {
  host: string;
  user: string;
  port: number;
  method: ConnectMethod;
  deploy_dir: string;
}

export interface ServerEntry extends Server {
  name: string;
}

export interface ServerCheck {
  name: string;
  reachable: boolean;
  os: string;
  arch: string;
  distro: string;
  docker: string;
  compose: string;
  curl: boolean;
  sudo_passwordless: boolean;
  deploy_dir: string;
  runners: string[];
  problems: string[];
}

export interface EnvironmentConfig {
  name: string;
  server: string;
  method: ConnectMethod;
  runner_label: string;
  auto_deploy: boolean;
  approval: boolean;
  github_environment: boolean;
  health_url: string;
  deploy_dir: string;
  branch: string;
}

export interface EnvironmentResult {
  environment: EnvironmentConfig;
  repository: string;
  workflow: string;
  runner: { server: string; repository: string; label: string; version: string; service: boolean } | null;
  github_values: string[];
  compose_created: boolean;
  warnings: string[];
}

export interface DeployDispatch {
  repository: string;
  environment: string;
  git_ref: string;
  approval: boolean;
}

// ---------------------------------------------------------------- branches + PRs

export interface CiState {
  on_github: boolean;
  has_workflow: boolean;
  run: RunSummary | null;
}

export interface BranchInfo {
  name: string;
  local: boolean;
  remote: boolean;
  current: boolean;
  ahead: number;
  behind: number;
  last_commit: string;
  protected: boolean;
  /** Was pushed, GitHub's copy is gone (merged + deleted there). */
  gone?: boolean;
}

export interface BranchList {
  current: string | null;
  default_branch: string;
  has_develop: boolean;
  branches: BranchInfo[];
  dirty: string[];
}

export interface DevelopSetup {
  created: boolean;
  protected: boolean;
  notes: string[];
}

export interface MergeOutcome {
  pr: PrInfo;
  method: string;
  branch_deleted: boolean;
  local_updated: boolean;
}

// ---------------------------------------------------------------- v0.5.1

export interface FailedStep {
  number: number;
  name: string;
  conclusion: string;
}

export interface FailedJob {
  name: string;
  conclusion: string;
  url: string;
  steps: FailedStep[];
}

export interface FailureLine {
  job: string;
  step: string;
  text: string;
}

export interface SourceRef {
  file: string;
  line: number;
  column: number | null;
  message: string;
  exists: boolean;
}

export interface Hint {
  id: string;
  title: string;
  detail: string;
  url: string | null;
}

export interface RunFailure {
  run_id: number;
  url: string;
  workflow: string;
  branch: string;
  conclusion: string;
  jobs: FailedJob[];
  lines: FailureLine[];
  total_lines: number;
  locations: SourceRef[];
  hints: Hint[];
}

export interface UntrackSuggestion {
  path: string;
  kind: "build_output" | "env" | "sensitive";
  files: number;
}

export interface UntrackPlan {
  items: string[];
  files: string[];
  file_count: number;
  rules: string[];
  gitignore_diff: string;
  on_github: boolean;
  sensitive: string[];
}

export interface UntrackOutcome {
  committed: boolean;
  file_count: number;
  rules: string[];
  commit: string;
  on_github: boolean;
  sensitive: string[];
}

export type UpdateMode = "merge" | "rebase";

export interface InProgress {
  kind: UpdateMode;
  conflicted: string[];
  branch: string | null;
}

export interface RebaseCheck {
  allowed: boolean;
  pushed: boolean;
  reason: string | null;
}

export interface UpdateInfo {
  in_progress: InProgress | null;
  rebase: RebaseCheck | null;
}

export interface UpdateOutcome {
  state: "up_to_date" | "updated" | "conflicts";
  mode: UpdateMode;
  branch: string;
  base: string;
  incoming: number;
  conflicted: string[];
  needs_force_push: boolean;
}

export interface GeneratedFile {
  path: string;
  content: string;
  exists: boolean;
}

export interface LocalPlan {
  project: string;
  supported: boolean;
  reason: string | null;
  docker: DockerState;
  source: string;
  has_dockerfile: boolean;
  files: GeneratedFile[];
  port: number;
  url: string;
  next_standalone: boolean | null;
  prisma: boolean;
  postgres_suggested: boolean;
  uses_env_file: boolean;
  compose_file: string;
  notes: string[];
}

export interface ServiceState {
  service: string;
  state: string;
  health: string;
}

export interface LocalStatus {
  running: boolean;
  services: ServiceState[];
  url: string;
}

export interface LocalResult {
  url: string;
  healthy: boolean;
  http_status: number;
  services: ServiceState[];
  written: string[];
}
