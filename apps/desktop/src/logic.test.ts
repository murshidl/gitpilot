import { describe, expect, it } from "vitest";
import {
  applyStep,
  atOrAbove,
  confirmIsDangerous,
  groupProjects,
  location,
  mapLimit,
  openable,
  pollDelay,
  relativeTime,
  runBadge,
  scannerState,
  FAST_POLL_MS,
  SLOW_POLL_MS,
  type Step,
  canApply,
  canMerge,
  checksBadge,
  countLevels,
  defaultMode,
  isWorkflowScopeMissing,
  prPollDelay,
  projectNameError,
  STEP_TITLES,
  hostError,
  isProductionLike,
  labelNameError,
  branchNameError,
  canMergeAny,
  ciBadge,
  defaultPrBase,
  mergeMethodLabel,
} from "./logic";
import type { Finding, HealthReport, PrInfo, RunSummary } from "./types";

const run = (status: string, conclusion = ""): RunSummary => ({
  id: 1,
  title: "t",
  workflow: "GitPilot CI/CD",
  branch: "main",
  event: "push",
  status,
  conclusion,
  created_at: "2026-11-18T08:00:00Z",
  url: "https://github.com/o/r/actions/runs/1",
});

describe("CI badge and polling", () => {
  it("maps run states to badges", () => {
    expect(runBadge(null)).toEqual({ tone: "none", text: "no runs" });
    expect(runBadge(run("completed", "success")).tone).toBe("ok");
    expect(runBadge(run("completed", "failure")).tone).toBe("fail");
    expect(runBadge(run("in_progress")).text).toBe("in progress");
    expect(runBadge(run("queued")).tone).toBe("running");
  });

  it("polls fast while a run is active or just after opening", () => {
    expect(pollDelay([run("in_progress")], 10 * 60_000)).toBe(FAST_POLL_MS);
    expect(pollDelay([run("completed", "success")], 1_000)).toBe(FAST_POLL_MS);
    expect(pollDelay([run("completed", "success")], 10 * 60_000)).toBe(SLOW_POLL_MS);
  });
});

describe("progress steps", () => {
  it("marks the matching running step finished", () => {
    let steps: Step[] = [];
    steps = applyStep(steps, { type: "step_started", kind: "stage", label: "git add -A" });
    steps = applyStep(steps, {
      type: "step_started",
      kind: "secret_scan_staged",
      label: "Secret scan of staged files",
    });
    steps = applyStep(steps, { type: "step_finished", kind: "stage", label: "git add -A", ok: true });
    steps = applyStep(steps, {
      type: "step_finished",
      kind: "secret_scan_staged",
      label: "Secret scan of staged files",
      ok: false,
    });
    expect(steps.map((s) => s.state)).toEqual(["ok", "failed"]);
    expect(applyStep(steps, { type: "info", message: "x" })).toBe(steps);
  });
});

describe("scanner and findings", () => {
  it("recognizes the docker-engine-down state", () => {
    const base = { category: "code", tool: "semgrep", mode: "docker semgrep/semgrep:1.185.0" };
    expect(
      scannerState({ ...base, outcome: "skipped: docker engine not running -> start Docker Desktop" }),
    ).toBe("engine_down");
    expect(scannerState({ ...base, outcome: "skipped: install semgrep" })).toBe("skipped");
    expect(scannerState({ ...base, outcome: "FAILED: boom" })).toBe("failed");
    expect(scannerState({ ...base, outcome: "ok (0 findings)" })).toBe("ok");
  });

  it("formats locations and only opens project-relative files", () => {
    const f: Finding = {
      scanner: "builtin",
      category: "secret",
      severity: "critical",
      rule: "github-token",
      title: "GitHub token",
      file: "creds.py",
      line: 1,
      package: null,
      fix: null,
    };
    expect(location(f)).toBe("creds.py:1");
    expect(openable(f)).toBe(true);
    expect(openable({ ...f, file: "C:\\x\\creds.py" })).toBe(false);
    expect(openable({ ...f, file: null })).toBe(false);
    expect(atOrAbove("critical", "high")).toBe(true);
    expect(atOrAbove("medium", "high")).toBe(false);
  });
});

describe("misc", () => {
  it("flags dangerous confirmations", () => {
    expect(confirmIsDangerous("commit_and_push")).toBe(false);
    expect(confirmIsDangerous("public_repository")).toBe(true);
    expect(confirmIsDangerous({ deploy: "production" })).toBe(true);
  });

  it("groups projects Private, Public, registered", () => {
    const row = (group: string, name: string) => ({
      label: `${group}/${name}`,
      group,
      name,
      path: `/p/${name}`,
      kind: null,
      kind_label: "Unknown",
    });
    const groups = groupProjects([row("registered", "z"), row("Public", "b"), row("Private", "c"), row("Private", "a")]);
    expect(groups.map(([g]) => g)).toEqual(["Private", "Public", "registered"]);
    expect(groups[0][1].map((r) => r.name)).toEqual(["a", "c"]);
  });

  it("formats relative times", () => {
    const now = Date.parse("2026-11-18T08:10:00Z");
    expect(relativeTime("2026-11-18T08:09:30Z", now)).toBe("30s ago");
    expect(relativeTime("2026-11-18T07:10:00Z", now)).toBe("1h ago");
  });

  it("limits concurrency", async () => {
    let inFlight = 0;
    let peak = 0;
    const seen: number[] = [];
    await mapLimit([1, 2, 3, 4, 5], 2, async (n) => {
      inFlight++;
      peak = Math.max(peak, inFlight);
      await new Promise((r) => setTimeout(r, 5));
      seen.push(n);
      inFlight--;
    });
    expect(peak).toBe(2);
    expect(seen.sort()).toEqual([1, 2, 3, 4, 5]);
  });
});

const report = (over: Partial<HealthReport> = {}): HealthReport => ({
  path: "/p",
  name: "p",
  technology: "node",
  technology_label: "Next.js (Node.js / web)",
  framework: "Next.js",
  package_manager: "npm",
  lockfile: "package-lock.json",
  scripts: [],
  workflows: [],
  dockerfile: false,
  compose: [],
  git: {
    is_repo: true,
    nested: false,
    has_commits: true,
    branch: "main",
    default_branch: "main",
    origin: "https://github.com/o/r.git",
    github_repo: "o/r",
    dirty: [],
    ahead: 0,
    behind: 0,
  },
  monorepo: [],
  has_gitpilot_config: false,
  secret_findings: [],
  checks: [
    { id: "technology", level: "ok", title: "Technology", detail: null },
    { id: "monorepo", level: "warn", title: "Monorepo", detail: null },
  ],
  gitignore_suggestions: [],
  blocking: false,
  route: "pull_request",
  ...over,
});

const pr = (over: Partial<PrInfo> = {}): PrInfo => ({
  repository: "o/r",
  number: 7,
  url: "https://github.com/o/r/pull/7",
  state: "OPEN",
  title: "Add GitPilot CI/CD",
  head: "gitpilot/setup",
  base: "main",
  mergeable: "MERGEABLE",
  checks: [],
  checks_state: "success",
  ...over,
});

describe("new project wizard", () => {
  it("validates names like the engine", () => {
    expect(projectNameError("gitpilot-new-demo")).toBeNull();
    expect(projectNameError("")).toMatch(/Enter/);
    expect(projectNameError("-rf")).not.toBeNull();
    expect(projectNameError("a b")).not.toBeNull();
    expect(projectNameError("x.git")).not.toBeNull();
    expect(projectNameError("a".repeat(101))).not.toBeNull();
  });
  it("has titles for the new steps", () => {
    expect(STEP_TITLES.generator).toBe("Run project generator");
    expect(STEP_TITLES.pull_request).toBe("Open pull request");
  });
});

describe("import wizard", () => {
  it("apply is disabled by any ✗", () => {
    expect(canApply(report())).toBe(true);
    const env = report({
      blocking: true,
      checks: [{ id: "tracked_env", level: "fail", title: "1 tracked .env file(s): .env", detail: null }],
    });
    expect(canApply(env)).toBe(false);
    expect(canApply(null)).toBe(false);
    expect(countLevels(report().checks)).toEqual({ ok: 1, warn: 1, fail: 0 });
  });
  it("defaults to side-by-side unless gitpilot.yml is someone else's", () => {
    expect(defaultMode(report())).toBe("side-by-side");
    expect(defaultMode(report({ workflows: [{ path: ".github/workflows/gitpilot.yml", managed: false }] }))).toBe("keep");
  });
  it("merge only for the open setup PR with green checks", () => {
    expect(canMerge(pr())).toBe(true);
    expect(canMerge(pr({ checks_state: "pending" }))).toBe(false);
    expect(canMerge(pr({ checks_state: "none" }))).toBe(false);
    expect(canMerge(pr({ checks_state: "failure" }))).toBe(false);
    expect(canMerge(pr({ head: "feature/x" }))).toBe(false);
    expect(canMerge(pr({ state: "MERGED" }))).toBe(false);
    expect(canMerge(pr({ mergeable: "CONFLICTING" }))).toBe(false);
    expect(canMerge(null)).toBe(false);
  });
  it("PR badge and polling", () => {
    expect(checksBadge("success").tone).toBe("ok");
    expect(checksBadge("pending").tone).toBe("running");
    expect(checksBadge("success", "MERGED").text).toBe("merged");
    expect(prPollDelay(pr({ checks_state: "pending" }))).toBe(FAST_POLL_MS * 2);
    expect(prPollDelay(pr({ checks_state: "success" }))).toBe(SLOW_POLL_MS);
    expect(prPollDelay(pr({ state: "MERGED" }))).toBeNull();
  });
  it("merge confirmation is styled as dangerous", () => {
    expect(confirmIsDangerous("merge_pr")).toBe(true);
    expect(isWorkflowScopeMissing(["workflow"])).toBe(true);
    expect(isWorkflowScopeMissing([])).toBe(false);
  });
});

describe("servers + environments", () => {
  it("validates names and hosts like the engine", () => {
    expect(labelNameError("server", "uat-01")).toBeNull();
    for (const bad of ["UAT", "1uat", "uat_01", "a-", "a".repeat(31), ""]) expect(labelNameError("server", bad)).not.toBeNull();
    expect(labelNameError("environment", "none")).not.toBeNull();
    expect(hostError("10.0.0.15")).toBeNull();
    expect(hostError("uat.example.com")).toBeNull();
    expect(hostError("-oProxyCommand=x")).not.toBeNull();
    expect(hostError("a b")).not.toBeNull();
  });
  it("treats prod/live as production (red confirm, approval default)", () => {
    expect(isProductionLike("prod")).toBe(true);
    expect(isProductionLike("production")).toBe(true);
    expect(isProductionLike("uat")).toBe(false);
    expect(confirmIsDangerous("deploy_environment", "Deploy main to prod (PRODUCTION, server prod)?")).toBe(true);
    expect(confirmIsDangerous("deploy_environment", "Deploy main to uat (server uat)?")).toBe(false);
  });
});

describe("branches + CI badge", () => {
  it("CI column distinguishes not on GitHub / no workflow / runs", () => {
    expect(ciBadge({ on_github: false, has_workflow: false, run: null }).text).toBe("not on GitHub");
    expect(ciBadge({ on_github: true, has_workflow: false, run: null }).text).toBe("no workflow");
    expect(ciBadge({ on_github: true, has_workflow: true, run: null }).text).toBe("no runs yet");
    expect(ciBadge({ on_github: true, has_workflow: true, run: run("completed", "success") }).tone).toBe("ok");
  });
  it("branch names like the engine", () => {
    for (const ok of ["feature/login", "fix/12-crash", "release-1.2"]) expect(branchNameError(ok)).toBeNull();
    for (const bad of ["-x", "a..b", "a b", "feature/", "x.lock", "a//b", "HEAD", "a/.b"]) expect(branchNameError(bad)).not.toBeNull();
  });
  it("PR target and merge method", () => {
    expect(defaultPrBase("feature/x", "main", true)).toBe("develop");
    expect(defaultPrBase("develop", "main", true)).toBe("main");
    expect(defaultPrBase("feature/x", "main", false)).toBe("main");
    expect(mergeMethodLabel("develop", "main", "main")).toContain("merge commit");
    expect(mergeMethodLabel("feature/x", "develop", "main")).toBe("squash");
    expect(canMergeAny(pr({ head: "feature/x" }))).toBe(true);
    expect(canMergeAny(pr({ checks_state: "pending" }))).toBe(false);
  });
});

// ---------------------------------------------------------------- v0.5.1

import { stripAnsi, branchSyncText, openableHint, prBaseFor, stderrIsError, STEP_TITLES as TITLES, canApply as canApplyReport } from "./logic";

describe("v0.5.1 logic", () => {
  it("does not show git progress on stderr as errors", () => {
    for (const info of [
      "Switched to branch 'develop'",
      "Your branch is up to date with 'origin/develop'.",
      "To https://github.com/murshidl/demo.git",
      "   954f387..e0c3669  feature/x -> feature/x",
      "remote: Resolving deltas: 100% (2/2), done.",
      "From https://github.com/murshidl/demo",
      " * [new branch]      feature/x -> origin/feature/x",
      "warning: in the working copy of 'a.txt', CRLF will be replaced by LF the next time Git touches it",
      "branch 'feature/x' set up to track 'origin/feature/x'.",
      "Enumerating objects: 5, done.",
    ])
      expect(stderrIsError(info), info).toBe(false);
    for (const err of [
      "error: Your local changes to the following files would be overwritten by checkout:",
      "fatal: not a git repository (or any of the parent directories): .git",
      " ! [rejected]        main -> main (fetch first)",
      "CONFLICT (content): Merge conflict in src/app.ts",
      "remote: error: GH013: Repository rule violations found",
      "fatal: Authentication failed for 'https://github.com/x/y.git/'",
    ])
      expect(stderrIsError(err), err).toBe(true);
  });

  it("labels branch steps neutrally", () => {
    expect(TITLES.branch).toBe("Branch");
    expect(TITLES.update).toBeTruthy();
  });

  it("shows merged/deleted remote branches instead of 'not pushed'", () => {
    expect(branchSyncText({ local: true, remote: false, ahead: 3, behind: 0, gone: true })).toBe("merged on GitHub / deleted remotely");
    expect(branchSyncText({ local: true, remote: false, ahead: 3, behind: 0 })).toBe("not pushed");
    expect(branchSyncText({ local: true, remote: true, ahead: 0, behind: 0 })).toBe("in sync");
    expect(branchSyncText({ local: true, remote: true, ahead: 1, behind: 2 })).toBe("↑1 to push ↓2 to pull");
  });

  it("picks the PR target for the chosen From branch", () => {
    const branches = [
      { name: "main", remote: true },
      { name: "develop", remote: true },
      { name: "feature/a", remote: true },
      { name: "feature/b", remote: false },
    ];
    expect(prBaseFor("feature/b", branches, "main", true)).toBe("develop");
    expect(prBaseFor("develop", branches, "main", true)).toBe("main");
    expect(prBaseFor("feature/a", branches, "main", false)).toBe("main");
  });

  it("opens only allowed hint hosts", () => {
    expect(openableHint("https://semgrep.dev/r/x.y")).toBe(true);
    expect(openableHint("https://github.com/advisories?query=CVE-1")).toBe(true);
    expect(openableHint("https://docs.github.com/en/x")).toBe(true);
    expect(openableHint("https://evil.example/x")).toBe(false);
    expect(openableHint("http://github.com/x")).toBe(false);
    expect(openableHint(null)).toBe(false);
  });

  it("allows applying into an empty GitHub repository despite its ✗ line", () => {
    const base = { blocking: false, checks: [{ id: "empty_repo", level: "fail", title: "", detail: null }] };
    expect(canApplyReport({ ...base, route: "publish_into" } as never)).toBe(true);
    expect(canApplyReport({ ...base, route: "pull_request" } as never)).toBe(false);
  });
});

describe("log text", () => {
  it("strips terminal colour codes", () => {
    expect(stripAnsi("Creating a new Next.js app in \x1b[32mC:\\x\x1b[39m.")).toBe("Creating a new Next.js app in C:\\x.");
  });
});
