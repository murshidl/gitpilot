// Pure UI logic (unit-tested in logic.test.ts).
import type {
  CiState,
  Check,
  ChecksState,
  CiMode,
  ConfirmKind,
  HealthReport,
  Level,
  PrInfo,
  EngineEvent,
  Finding,
  ProjectRow,
  RunSummary,
  ScannerRun,
  Severity,
  StepKind,
} from "./types";

export type Tone = "ok" | "fail" | "running" | "warn" | "none";

export interface Badge {
  tone: Tone;
  text: string;
}

export function isActive(run: RunSummary): boolean {
  return run.status !== "completed";
}

/** CI badge of a project's latest run. */
export function runBadge(run: RunSummary | null | undefined): Badge {
  if (!run) return { tone: "none", text: "no runs" };
  if (isActive(run)) return { tone: "running", text: run.status.replace("_", " ") };
  switch (run.conclusion) {
    case "success":
      return { tone: "ok", text: "passing" };
    case "failure":
    case "timed_out":
    case "startup_failure":
      return { tone: "fail", text: "failing" };
    case "cancelled":
    case "skipped":
    case "neutral":
      return { tone: "warn", text: run.conclusion };
    default:
      return { tone: "none", text: run.conclusion || "unknown" };
  }
}

export const FAST_POLL_MS = 5_000;
export const SLOW_POLL_MS = 30_000;
/** After opening Actions (or a push) new runs may take a while to be created. */
export const WARM_WINDOW_MS = 3 * 60_000;

export function pollDelay(runs: RunSummary[], msSinceWarm: number): number {
  return runs.some(isActive) || msSinceWarm < WARM_WINDOW_MS ? FAST_POLL_MS : SLOW_POLL_MS;
}

export interface Step {
  kind: StepKind;
  label: string;
  state: "running" | "ok" | "failed";
}

export function applyStep(steps: Step[], event: EngineEvent): Step[] {
  if (event.type === "step_started") {
    return [...steps, { kind: event.kind, label: event.label, state: "running" }];
  }
  if (event.type === "step_finished") {
    const index = findLastIndex(
      steps,
      (s) => s.kind === event.kind && s.label === event.label && s.state === "running",
    );
    const done: Step = { kind: event.kind, label: event.label, state: event.ok ? "ok" : "failed" };
    if (index < 0) return [...steps, done];
    return steps.map((s, i) => (i === index ? done : s));
  }
  return steps;
}

function findLastIndex<T>(items: T[], predicate: (item: T) => boolean): number {
  for (let i = items.length - 1; i >= 0; i--) if (predicate(items[i])) return i;
  return -1;
}

export const STEP_TITLES: Record<StepKind, string> = {
  stage: "Stage changes",
  secret_scan_staged: "Secret gate: staged files",
  commit: "Commit",
  fetch: "Fetch origin",
  secret_scan_history: "Secret gate: commits to push",
  push: "Push",
  create_repository: "Create repository",
  scanner: "Scanner",
  local_ci: "Local CI",
  scaffold: "Write project files",
  generator: "Run project generator",
  branch: "Branch",
  pull_request: "Open pull request",
  merge: "Merge pull request",
  server: "Server (SSH)",
  environment: "GitHub environment",
  update: "Update from base branch",
  docker: "Docker (this PC)",
  untrack: "Stop tracking",
};

export const ENGINE_DOWN_PREFIX = "skipped: docker engine not running";

export type ScannerState = "ok" | "engine_down" | "skipped" | "failed";

export function scannerState(run: ScannerRun): ScannerState {
  if (run.outcome.startsWith(ENGINE_DOWN_PREFIX)) return "engine_down";
  if (run.outcome.startsWith("skipped")) return "skipped";
  if (run.outcome.startsWith("FAILED")) return "failed";
  return "ok";
}

const RANK: Record<Severity, number> = { info: 0, low: 1, medium: 2, high: 3, critical: 4 };

export function atOrAbove(severity: Severity, threshold: Severity): boolean {
  return RANK[severity] >= RANK[threshold];
}

export function location(f: Finding): string {
  if (f.file && f.line) return `${f.file}:${f.line}`;
  if (f.file && f.package) return `${f.file} (${f.package})`;
  if (f.file) return f.file;
  return f.package ?? "-";
}

/** Only findings in a project file can be opened in the editor. */
export function openable(f: Finding): boolean {
  return !!f.file && !f.file.startsWith("/") && !/^[A-Za-z]:/.test(f.file);
}

export function confirmIsDangerous(kind: ConfirmKind, prompt = ""): boolean {
  if (typeof kind === "object") return kind.deploy === "production";
  if (kind === "deploy_environment") return prompt.includes("PRODUCTION");
  return kind === "public_repository" || kind === "merge_pr" || kind === "force_push";
}

/**
 * git (and gh/docker) write progress and notes to stderr ("Switched to branch",
 * "To https://github.com/…", "remote: …", CRLF warnings). Only lines that look like a
 * real problem are shown red; the rest are plain output.
 */
export function stderrIsError(line: string): boolean {
  const l = line.trim();
  if (!l) return false;
  if (/^(error|fatal|panic)\b/i.test(l)) return true;
  if (/^! \[(rejected|remote rejected)\]/.test(l)) return true;
  if (/^CONFLICT \(/.test(l)) return true;
  if (/^(remote: )?error:/i.test(l)) return true;
  if (/\b(permission denied|authentication failed|could not read|unable to access|not a git repository|denied|refusing to)\b/i.test(l))
    return true;
  if (/^failed to /i.test(l) || /\bfailed with exit\b/i.test(l)) return true;
  return false;
}

/** Which branch a PR from `head` targets by default (feature -> develop, develop -> main). */
export function prBaseFor(head: string | null, branches: { name: string; remote: boolean }[], defaultBranch: string, hasDevelop: boolean): string {
  const preferred = defaultPrBase(head, defaultBranch, hasDevelop);
  if (branches.some((b) => b.name === preferred && b.remote && b.name !== head)) return preferred;
  return branches.find((b) => b.remote && b.name !== head)?.name ?? preferred;
}

/** Sync column of the branch table. */
export function branchSyncText(b: { local: boolean; remote: boolean; ahead: number; behind: number; gone?: boolean }): string {
  if (b.gone) return "merged on GitHub / deleted remotely";
  if (b.local && !b.remote) return "not pushed";
  const parts: string[] = [];
  if (b.remote && b.ahead > 0) parts.push(`↑${b.ahead} to push`);
  if (b.behind > 0) parts.push(`↓${b.behind} to pull`);
  if (b.local && b.remote && b.ahead === 0 && b.behind === 0) parts.push("in sync");
  return parts.join(" ");
}

/** Only these hosts can be opened from hints (the app command re-checks). */
export function openableHint(url: string | null): boolean {
  return !!url && /^https:\/\/(github\.com|docs\.github\.com|semgrep\.dev)\//.test(url);
}

export function relativeTime(iso: string, now: number = Date.now()): string {
  const t = Date.parse(iso);
  if (Number.isNaN(t)) return iso;
  const s = Math.max(0, Math.round((now - t) / 1000));
  if (s < 60) return `${s}s ago`;
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return `${Math.floor(s / 86400)}d ago`;
}

const GROUP_ORDER = ["Private", "Public", "registered"];

export function groupProjects(rows: ProjectRow[]): [string, ProjectRow[]][] {
  const groups = new Map<string, ProjectRow[]>();
  for (const row of rows) {
    const list = groups.get(row.group) ?? [];
    list.push(row);
    groups.set(row.group, list);
  }
  const rank = (g: string) => {
    const i = GROUP_ORDER.indexOf(g);
    return i < 0 ? GROUP_ORDER.length : i;
  };
  return [...groups.entries()]
    .sort(([a], [b]) => rank(a) - rank(b) || a.localeCompare(b))
    .map(([g, list]) => [g, [...list].sort((a, b) => a.name.localeCompare(b.name))]);
}

/** Run `task` over `items` with at most `limit` in flight. */
export async function mapLimit<T>(
  items: T[],
  limit: number,
  task: (item: T) => Promise<void>,
): Promise<void> {
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const item = items[next++];
      await task(item);
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, worker));
}

// ---------------------------------------------------------------- Phase 4 wizards

/** Same rules as the engine's scaffold::valid_project_name (engine re-checks). */
export function projectNameError(name: string): string | null {
  const n = name.trim();
  if (!n) return "Enter a name.";
  if (n.length > 100) return "At most 100 characters.";
  if (!/^[A-Za-z0-9][A-Za-z0-9._-]*$/.test(n)) return "Use letters, digits, '.', '-' or '_' and start with a letter or digit.";
  if (n === "." || n === ".." || n.toLowerCase().endsWith(".git")) return "That name is not allowed.";
  return null;
}

export const LEVEL_ICON: Record<Level, string> = { ok: "✓", warn: "⚠", fail: "✗" };

export function countLevels(checks: Check[]): Record<Level, number> {
  const out: Record<Level, number> = { ok: 0, warn: 0, fail: 0 };
  for (const c of checks) out[c.level]++;
  return out;
}

/** Apply is possible only without ✗ items. */
export function canApply(report: HealthReport | null): boolean {
  return (
    !!report &&
    !report.blocking &&
    !report.checks.some((c) => c.level === "fail" && !(c.id === "empty_repo" && report.route === "publish_into"))
  );
}

/** Merge is offered only for GitPilot's open setup PR with green checks. */
export function canMerge(pr: PrInfo | null): boolean {
  return !!pr && pr.state === "OPEN" && pr.head === "gitpilot/setup" && pr.checks_state === "success" && pr.mergeable !== "CONFLICTING";
}

export function checksBadge(state: ChecksState, prState = "OPEN"): Badge {
  if (prState === "MERGED") return { tone: "ok", text: "merged" };
  if (prState === "CLOSED") return { tone: "warn", text: "closed" };
  switch (state) {
    case "success":
      return { tone: "ok", text: "checks green" };
    case "failure":
      return { tone: "fail", text: "checks failing" };
    case "pending":
      return { tone: "running", text: "checks running" };
    default:
      return { tone: "none", text: "waiting for checks" };
  }
}

/** PR polling: fast while checks may still change, stop once merged/closed. */
export function prPollDelay(pr: PrInfo | null): number | null {
  if (!pr) return FAST_POLL_MS;
  if (pr.state !== "OPEN") return null;
  return pr.checks_state === "pending" || pr.checks_state === "none" ? FAST_POLL_MS * 2 : SLOW_POLL_MS;
}

export const MODE_HELP: Record<CiMode, string> = {
  keep: "Keep your workflows; add only gitpilot.toml (scan settings). No GitPilot workflow.",
  "side-by-side": "Add GitPilot's workflow next to your existing workflows.",
  "take-over": "Add GitPilot's workflow and remove your other workflow files in the same PR (git history keeps them).",
};

/** Default CI mode: side-by-side, or keep when GitPilot's workflow cannot be written. */
export function defaultMode(report: HealthReport): CiMode {
  return report.workflows.some((w) => w.path === ".github/workflows/gitpilot.yml" && !w.managed) ? "keep" : "side-by-side";
}

export function isWorkflowScopeMissing(missing: string[] | undefined | null): boolean {
  return !!missing?.includes("workflow");
}

// ---------------------------------------------------------------- servers + environments

/** Same rule as the engine (servers::valid_label_name): runner labels and job ids. */
export function labelNameError(kind: "server" | "environment", name: string): string | null {
  const n = name.trim();
  if (!n) return `Enter a ${kind} name.`;
  if (n.length > 30 || !/^[a-z][a-z0-9-]*$/.test(n) || n.endsWith("-"))
    return "Lowercase letters, digits and '-', starting with a letter (max 30).";
  if (kind === "environment" && n === "none") return "'none' is reserved.";
  return null;
}

export function hostError(host: string): string | null {
  const h = host.trim();
  if (!h) return "Enter the server's host name or IP.";
  if (h.startsWith("-") || !/^[A-Za-z0-9.:-]+$/.test(h)) return "Use a DNS name or IP address.";
  return null;
}

export function isProductionLike(name: string): boolean {
  const n = name.toLowerCase();
  return n.startsWith("prod") || n.includes("live");
}

export const METHOD_HELP: Record<"runner" | "ssh", string> = {
  runner: "GitHub's runner is installed on the server and calls GitHub (no inbound ports). For internal / VPN servers. Private repositories only.",
  ssh: "GitHub's runners SSH into the server with a deploy key GitPilot creates and stores in GitHub. For servers reachable from the internet.",
};

// ---------------------------------------------------------------- branches + CI badge

/** Projects CI column: distinguishes "not on GitHub" and "no workflow" from "no runs". */
export function ciBadge(state: CiState | null | undefined): Badge {
  if (!state) return { tone: "none", text: "…" };
  if (!state.on_github) return { tone: "none", text: "not on GitHub" };
  if (state.run) return runBadge(state.run);
  if (!state.has_workflow) return { tone: "none", text: "no workflow" };
  return { tone: "none", text: "no runs yet" };
}

/** Same rule as the engine (branches::valid_branch_name). */
export function branchNameError(name: string): string | null {
  const n = name.trim();
  if (!n) return "Enter a branch name, e.g. feature/login.";
  if (
    n.length > 100 ||
    !/^[A-Za-z0-9][A-Za-z0-9/._-]*$/.test(n) ||
    n.includes("..") ||
    n.includes("//") ||
    n.includes("/.") ||
    n.endsWith("/") ||
    n.endsWith(".") ||
    n.endsWith(".lock") ||
    n === "HEAD"
  )
    return "Letters, digits, '/', '.', '_' or '-' (e.g. feature/login).";
  return null;
}

/** Where a PR from `head` should go by default: develop for features, main for develop. */
export function defaultPrBase(head: string | null, defaultBranch: string, hasDevelop: boolean): string {
  if (!head) return defaultBranch;
  if (head === "develop" || !hasDevelop) return defaultBranch;
  return "develop";
}

export function mergeMethodLabel(head: string, base: string, defaultBranch: string): string {
  return head === "develop" && base === defaultBranch ? "merge commit (release)" : "squash";
}

/** Any open PR with green checks and no conflicts (the engine re-checks). */
export function canMergeAny(pr: PrInfo | null): boolean {
  return !!pr && pr.state === "OPEN" && pr.checks_state === "success" && pr.mergeable !== "CONFLICTING";
}

/** Terminal colour codes (create-next-app, docker) are not shown as text. */
export function stripAnsi(line: string): string {
  // eslint-disable-next-line no-control-regex
  return line.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "");
}
