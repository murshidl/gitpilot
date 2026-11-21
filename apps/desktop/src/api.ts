// Typed wrappers around the app's Tauri commands and events.
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AppInfo,
  BranchInfo,
  BranchList,
  CiState,
  DevelopSetup,
  MergeOutcome,
  DeployDispatch,
  EnvironmentConfig,
  EnvironmentResult,
  Server,
  ServerCheck,
  ServerEntry,
  CiMode,
  HealthReport,
  ImportOutcome,
  ManagedResult,
  NewProjectResult,
  PrInfo,
  Proposal,
  TemplateId,
  TemplateInfo,
  ValidateReport,
  Visibility,
  LocalPlan,
  LocalResult,
  LocalStatus,
  RunFailure,
  UntrackOutcome,
  UntrackPlan,
  UntrackSuggestion,
  UpdateInfo,
  UpdateMode,
  UpdateOutcome,
  AuthStatus,
  CommandError,
  EngineEvent,
  ProjectDetail,
  ProjectRow,
  PushOutcome,
  RunSummary,
  ScanReport,
  SyncOutcome,
  ToolsReport,
} from "./types";

export const EVENT_CHANNEL = "gitpilot://event";
export const CONFIRM_CHANNEL = "gitpilot://confirm";
export const CONFIRM_CLOSED_CHANNEL = "gitpilot://confirm-closed";
export const AUTH_CHANNEL = "gitpilot://auth";

export function newOpId(): string {
  if (typeof crypto !== "undefined" && "randomUUID" in crypto) return crypto.randomUUID();
  return Array.from({ length: 4 }, () => Math.random().toString(16).slice(2, 10)).join("-");
}

export function asCommandError(e: unknown): CommandError {
  if (e && typeof e === "object" && "kind" in e && "message" in e) return e as CommandError;
  return { kind: "error", message: String(e) };
}

export type OnEvent = (event: EngineEvent) => void;

/** Run a long engine operation `opId`; `onEvent` receives its progress events. */
export async function runOp<T>(
  command: string,
  args: Record<string, unknown>,
  onEvent: OnEvent,
  opId: string = newOpId(),
): Promise<T> {
  const unlisten: UnlistenFn = await listen<{ opId: string; event: EngineEvent }>(
    EVENT_CHANNEL,
    (message) => {
      if (message.payload.opId === opId) onEvent(message.payload.event);
    },
  );
  try {
    return await invoke<T>(command, { ...args, opId });
  } catch (e) {
    throw asCommandError(e);
  } finally {
    // Late events of this op are dropped after a short grace period.
    setTimeout(unlisten, 500);
  }
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(command, args);
  } catch (e) {
    throw asCommandError(e);
  }
}

export const api = {
  appInfo: () => call<AppInfo>("app_info"),
  authStatus: () => call<AuthStatus>("auth_status"),
  projects: () => call<ProjectRow[]>("projects_list"),
  addProject: (path: string) => call<ProjectRow>("project_add", { path }),
  detail: (path: string) => call<ProjectDetail>("project_detail", { path }),
  ci: (path: string) => call<CiState>("project_ci", { path }),
  runs: (path: string, limit = 15) => call<RunSummary[]>("runs_list", { path, limit }),
  scanTools: (path: string) => call<ToolsReport>("scan_tools", { path }),
  openEditor: (path: string, file?: string | null, line?: number | null) =>
    call<void>("open_editor", { path, file: file ?? null, line: line ?? null }),
  openFolder: (path: string) => call<void>("open_folder", { path }),
  openUrl: (url: string) => call<void>("open_url", { url }),
  answer: (id: number, accepted: boolean) => call<boolean>("confirm_answer", { id, accepted }),
  cancel: (opId: string) => call<boolean>("cancel_op", { opId }),

  login: (on: OnEvent, opId?: string) => runOp<string>("auth_login", {}, on, opId),
  switchUser: (user: string, on: OnEvent, opId?: string) =>
    runOp<string>("auth_switch", { user }, on, opId),
  logout: (user: string, on: OnEvent, opId?: string) =>
    runOp<void>("auth_logout", { user }, on, opId),
  push: (path: string, message: string, on: OnEvent, opId?: string) =>
    runOp<PushOutcome>("push", { path, message }, on, opId),
  sync: (path: string, on: OnEvent, opId?: string) =>
    runOp<SyncOutcome>("sync", { path }, on, opId),
  scan: (path: string, on: OnEvent, opId?: string) =>
    runOp<ScanReport>("scan", { path }, on, opId),

  // Phase 4
  refreshScopes: (on: OnEvent, opId?: string) => runOp<string>("auth_refresh", {}, on, opId),
  templates: () => call<TemplateInfo[]>("templates_list"),
  newProject: (
    args: { name: string; template: TemplateId; visibility: Visibility; publish: boolean; develop: boolean },
    on: OnEvent,
    opId?: string,
  ) => runOp<NewProjectResult>("project_new", args, on, opId),
  cloneProject: (repo: string, on: OnEvent, opId?: string) =>
    runOp<ProjectRow>("project_clone", { repo }, on, opId),
  analyze: (path: string) => call<HealthReport>("import_analyze", { path }),
  fixGitignore: (path: string) => call<string[]>("import_fix_gitignore", { path }),
  preview: (path: string, mode: CiMode) => call<Proposal>("import_preview", { path, mode }),
  applyImport: (path: string, mode: CiMode, visibility: Visibility, on: OnEvent, opId?: string) =>
    runOp<ImportOutcome>("import_apply", { path, mode, visibility }, on, opId),
  prStatus: (path: string, number: number | null) => call<PrInfo | null>("pr_status", { path, number }),
  mergePr: (path: string, number: number, on: OnEvent, opId?: string) =>
    runOp<PrInfo>("pr_merge", { path, number }, on, opId),
  pipelineState: (path: string) => call<ValidateReport | null>("pipeline_state", { path }),
  resync: (path: string, on: OnEvent, opId?: string) =>
    runOp<ManagedResult>("pipeline_resync", { path }, on, opId),
  eject: (path: string) => call<ManagedResult>("pipeline_eject", { path }),

  // Servers + environments
  servers: () => call<ServerEntry[]>("servers_list"),
  addServer: (name: string, server: Server, replace = false) =>
    call<ServerEntry>("server_add", { name, server, replace }),
  removeServer: (name: string) => call<void>("server_remove", { name }),
  testServer: (name: string, on: OnEvent, opId?: string) => runOp<ServerCheck>("server_test", { name }, on, opId),
  environments: (path: string) => call<EnvironmentConfig[]>("env_list", { path }),
  addEnvironment: (
    args: {
      path: string;
      name: string;
      server: string;
      autoDeploy: boolean;
      approval: boolean;
      healthUrl: string | null;
      branch: string | null;
    },
    on: OnEvent,
    opId?: string,
  ) => runOp<EnvironmentResult>("env_add", args, on, opId),
  removeEnvironment: (path: string, name: string, on: OnEvent, opId?: string) =>
    runOp<string>("env_remove", { path, name }, on, opId),
  deployEnvironment: (path: string, name: string, on: OnEvent, opId?: string) =>
    runOp<DeployDispatch>("deploy_env", { path, name }, on, opId),

  // Branches + pull requests
  removeProject: (path: string) => call<string>("project_remove", { path }),
  branches: (path: string) => call<BranchList>("branches_list", { path }),
  fetchBranches: (path: string, on: OnEvent, opId?: string) => runOp<BranchList>("branches_fetch", { path }, on, opId),
  createBranch: (path: string, name: string, from: string | null, push: boolean, on: OnEvent, opId?: string) =>
    runOp<BranchInfo>("branch_create", { path, name, from, push }, on, opId),
  switchBranch: (path: string, name: string, on: OnEvent, opId?: string) =>
    runOp<void>("branch_switch", { path, name }, on, opId),
  pushBranch: (path: string, on: OnEvent, opId?: string) => runOp<string>("branch_push", { path }, on, opId),
  setupDevelop: (path: string, on: OnEvent, opId?: string) => runOp<DevelopSetup>("develop_setup", { path }, on, opId),
  prs: (path: string) => call<PrInfo[]>("prs_list", { path }),
  openPr: (path: string, base: string, title: string | null, head: string | null, on: OnEvent, opId?: string) =>
    runOp<PrInfo>("pr_open", { path, base, title, head }, on, opId),
  mergeBranchPr: (path: string, number: number, on: OnEvent, opId?: string) =>
    runOp<MergeOutcome>("pr_merge_branch", { path, number }, on, opId),

  // v0.5.1
  runFailure: (path: string, runId: number | null) => call<RunFailure>("run_failure", { path, runId }),
  untrackSuggestions: (path: string) => call<UntrackSuggestion[]>("untrack_suggestions", { path }),
  untrackSearch: (path: string, query: string) => call<string[]>("untrack_search", { path, query }),
  untrackPlan: (path: string, items: string[]) => call<UntrackPlan>("untrack_plan", { path, items }),
  untrack: (path: string, items: string[], message: string, on: OnEvent, opId?: string) =>
    runOp<UntrackOutcome>("untrack_apply", { path, items, message }, on, opId),
  updateInfo: (path: string, base: string | null) => call<UpdateInfo>("update_info", { path, base }),
  updateFrom: (path: string, base: string, mode: UpdateMode, on: OnEvent, opId?: string) =>
    runOp<UpdateOutcome>("branch_update", { path, base, mode }, on, opId),
  continueUpdate: (path: string, on: OnEvent, opId?: string) => runOp<UpdateOutcome>("branch_continue", { path }, on, opId),
  abortUpdate: (path: string, on: OnEvent, opId?: string) => runOp<UpdateMode>("branch_abort", { path }, on, opId),
  forcePush: (path: string, on: OnEvent, opId?: string) => runOp<string>("branch_force_push", { path }, on, opId),
  deleteLocalBranch: (path: string, name: string, on: OnEvent, opId?: string) =>
    runOp<void>("branch_delete_local", { path, name }, on, opId),
  localPlan: (path: string) => call<LocalPlan>("local_plan", { path }),
  localUp: (
    args: { path: string; postgres: boolean; writeFiles: boolean; port: number | null },
    on: OnEvent,
    opId?: string,
  ) => runOp<LocalResult>("local_up", args, on, opId),
  localStatus: (path: string) => call<LocalStatus>("local_status", { path }),
  localLogs: (path: string, tail = 200) => call<string[]>("local_logs", { path, tail }),
  localDown: (path: string, on: OnEvent, opId?: string) => runOp<void>("local_down", { path }, on, opId),
  fixLineEndings: (path: string) => call<string | null>("import_fix_line_endings", { path }),
};
