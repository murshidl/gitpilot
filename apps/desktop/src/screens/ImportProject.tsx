import { open } from "@tauri-apps/plugin-dialog";
import { useEffect, useState } from "react";
import { api } from "../api";
import { Badge, CancelButton, ErrorBox, FindingsTable, Log, Steps, useOperation } from "../components";
import { canApply, canMerge, checksBadge, countLevels, defaultMode, LEVEL_ICON, MODE_HELP, prPollDelay } from "../logic";
import type { CiMode, CommandError, HealthReport, ImportOutcome, PrInfo, ProjectRow, Proposal, Visibility } from "../types";
import StopTracking from "./StopTracking";

type Stage = "source" | "report" | "mode" | "apply" | "pr" | "done";

const MODES: CiMode[] = ["keep", "side-by-side", "take-over"];

/** Add existing: folder -> analysis -> report -> mode -> preview -> Apply via PR -> PR checks -> Merge -> done. */
export default function ImportProject({
  active,
  onRegistered,
  onOpenProject,
}: {
  active: boolean;
  onRegistered: () => void;
  onOpenProject: (path: string) => void;
}) {
  const [stage, setStage] = useState<Stage>("source");
  const [project, setProject] = useState<ProjectRow | null>(null);
  const [repo, setRepo] = useState("");
  const [report, setReport] = useState<HealthReport | null>(null);
  const [mode, setMode] = useState<CiMode>("side-by-side");
  const [visibility, setVisibility] = useState<Visibility>("private");
  const [addedRules, setAddedRules] = useState<string[] | null>(null);
  const [proposal, setProposal] = useState<Proposal | null>(null);
  const [outcome, setOutcome] = useState<ImportOutcome | null>(null);
  const [pr, setPr] = useState<PrInfo | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<CommandError | null>(null);
  const op = useOperation();

  const analyze = async (row: ProjectRow) => {
    setBusy("Analyzing (read-only)…");
    setError(null);
    setReport(null);
    setProposal(null);
    try {
      const r = await api.analyze(row.path);
      setReport(r);
      setMode(defaultMode(r));
      // An open GitPilot setup PR from an earlier run: continue there (checks, merge)
      // instead of offering a second apply that would fail on the existing branch.
      const open =
        r.route === "pull_request" ? await api.prStatus(row.path, null).catch(() => null) : null;
      if (open && open.state === "OPEN") {
        setPr(open);
        setStage("pr");
      } else {
        setStage("report");
      }
    } catch (e) {
      setError(e as CommandError);
    } finally {
      setBusy(null);
    }
  };

  // "Publish to GitHub…" on a project that is not on GitHub yet starts here with that project.
  useEffect(() => {
    const start = (e: Event) => {
      const row = (e as CustomEvent<ProjectRow>).detail;
      setStage("source");
      setOutcome(null);
      setPr(null);
      setVisibility("private");
      setAddedRules(null);
      setProject(row);
      analyze(row);
    };
    window.addEventListener("gitpilot:import", start);
    return () => window.removeEventListener("gitpilot:import", start);
  }, []);

  const [eolNote, setEolNote] = useState<string | null>(null);
  const fixLineEndings = async () => {
    if (!project) return;
    setError(null);
    try {
      const added = await api.fixLineEndings(project.path);
      setEolNote(
        added
          ? `Added "${added}" to .gitattributes. Commit it with Push (Push & Sync) so the files get one line-ending style, then Re-analyze.`
          : ".gitattributes already has a text rule; Push commits the normalised files.",
      );
      await analyze(project);
    } catch (e) {
      setError(e as CommandError);
    }
  };

  const fixGitignore = async () => {
    if (!project) return;
    setError(null);
    try {
      const added = await api.fixGitignore(project.path);
      setAddedRules(added);
      await analyze(project);
    } catch (e) {
      setError(e as CommandError);
    }
  };

  const pickFolder = async () => {
    setError(null);
    const picked = await open({ directory: true, multiple: false, title: "Add an existing project folder" });
    if (typeof picked !== "string") return;
    try {
      // Registered first, so every later command works on a known project.
      const row = await api.addProject(picked);
      setAddedRules(null);
      setProject(row);
      onRegistered();
      await analyze(row);
    } catch (e) {
      setError(e as CommandError);
    }
  };

  const clone = async () => {
    setError(null);
    const row = await op.run<ProjectRow>((on, id) => api.cloneProject(repo.trim(), on, id));
    if (row) {
      setAddedRules(null);
      setProject(row);
      onRegistered();
      await analyze(row);
    }
  };

  const preview = async (m: CiMode) => {
    if (!project) return;
    setMode(m);
    setProposal(null);
    setBusy("Generating preview…");
    setError(null);
    try {
      setProposal(await api.preview(project.path, m));
    } catch (e) {
      setError(e as CommandError);
    } finally {
      setBusy(null);
    }
  };

  const apply = async () => {
    if (!project) return;
    setStage("apply");
    setOutcome(null);
    const out = await op.run<ImportOutcome>((on, id) => api.applyImport(project.path, mode, visibility, on, id));
    if (out) {
      setOutcome(out);
      if (out.route === "pull_request") {
        setPr(out.pr);
        setStage("pr");
      } else {
        setStage("done");
      }
    }
  };

  // Poll the PR's checks while its screen is visible.
  useEffect(() => {
    if (!active || stage !== "pr" || !project || !pr) return;
    let alive = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const tick = async () => {
      let next: PrInfo | null = pr;
      try {
        next = await api.prStatus(project.path, pr.number);
        if (alive && next) setPr(next);
      } catch (e) {
        if (alive) setError(e as CommandError);
      }
      const delay = prPollDelay(next);
      if (alive && delay !== null) timer = setTimeout(tick, delay);
    };
    timer = setTimeout(tick, 3000);
    return () => {
      alive = false;
      if (timer) clearTimeout(timer);
    };
    // Keyed by PR number/state: polling re-arms when the PR changes state.
  }, [active, stage, project, pr?.number, pr?.state]);

  const merge = async () => {
    if (!project || !pr) return;
    const merged = await op.run<PrInfo>((on, id) => api.mergePr(project.path, pr.number, on, id));
    if (merged) {
      setPr(merged);
      setStage("done");
    }
  };

  const reset = () => {
    setAddedRules(null);
    setStage("source");
    setProject(null);
    setReport(null);
    setProposal(null);
    setOutcome(null);
    setPr(null);
    setError(null);
  };

  const levels = report ? countLevels(report.checks) : null;
  const openUrl = (url: string) => api.openUrl(url).catch((e) => setError(e as CommandError));

  return (
    <section>
      <div className="header-row">
        <h1>Add existing project{project ? ` — ${project.name}` : ""}</h1>
        {stage !== "source" && !op.running && <button onClick={reset}>Start over</button>}
      </div>

      {stage === "source" && (
        <div className="card">
          <h3>1. Choose the project</h3>
          <div className="actions">
            <button className="primary" onClick={pickFolder} disabled={op.running}>
              Choose folder…
            </button>
          </div>
          <div className="muted small-text">or clone it from GitHub into your workspace:</div>
          <div className="inline-form">
            <input value={repo} placeholder="OWNER/NAME" onChange={(e) => setRepo(e.target.value)} />
            <button disabled={!repo.includes("/") || op.running} onClick={clone}>
              Clone
            </button>
            <CancelButton op={op} />
          </div>
          <p className="muted small-text">
            The analysis is read-only. Nothing is written until you apply, and then only gitpilot.toml and GitPilot's
            workflow, on the branch gitpilot/setup through a pull request.
          </p>
          <Steps steps={op.steps} />
          <ErrorBox error={op.error} />
        </div>
      )}

      {busy && <p className="muted">{busy}</p>}
      <ErrorBox error={error} />

      {report && (stage === "report" || stage === "mode") && (
        <div className="card" data-testid="health-report">
          <div className="header-row">
            <h3>2. Health report</h3>
            <span className="small-text">
              <span className="lvl-ok">{LEVEL_ICON.ok} {levels!.ok}</span>{" "}
              <span className="lvl-warn">{LEVEL_ICON.warn} {levels!.warn}</span>{" "}
              <span className="lvl-fail">{LEVEL_ICON.fail} {levels!.fail}</span>
            </span>
          </div>
          <dl className="facts">
            <dt>Technology</dt>
            <dd>{report.technology_label}</dd>
            <dt>Packages</dt>
            <dd>{report.package_manager ? `${report.package_manager} (${report.lockfile})` : "—"}</dd>
            <dt>Scripts</dt>
            <dd className="mono">{report.scripts.map((s) => s.name).join(", ") || "—"}</dd>
            <dt>Git</dt>
            <dd className="mono">
              {report.git.is_repo
                ? `${report.git.branch ?? "(detached)"} · ${report.git.github_repo ?? report.git.origin ?? "no origin"}`
                : "not a repository"}
            </dd>
            <dt>Workflows</dt>
            <dd className="mono">{report.workflows.map((w) => w.path.replace(".github/workflows/", "")).join(", ") || "—"}</dd>
          </dl>
          <ul className="checks">
            {report.checks.map((c) => (
              <li key={c.id + c.title} className={`check-${c.level}`}>
                <span className="icon">{LEVEL_ICON[c.level]}</span>
                <span>
                  {c.title}
                  {c.detail && <div className="muted small-text">{c.detail}</div>}
                </span>
              </li>
            ))}
          </ul>
          {report.secret_findings.length > 0 && (
            <FindingsTable findings={report.secret_findings} projectPath={report.path} showFix={false} />
          )}
          {report.gitignore_suggestions.length > 0 && report.route === "pull_request" && (
            <div className="banner info small-text" data-testid="gitignore-in-pr">
              {report.gitignore_suggestions.length} missing .gitignore rule(s) will be added in the setup pull request.
              Your folder is not changed.
            </div>
          )}
          {report.gitignore_suggestions.length > 0 && report.route === "publish" && (
            <div className="card inner" data-testid="gitignore-fix">
              <div className="small-text">
                .gitignore is missing {report.gitignore_suggestions.length} of GitPilot's rules. Adding them keeps .env files,
                keys and build output off GitHub (.env.example stays). Existing lines are kept.
              </div>
              <details>
                <summary className="muted small-text">Rules</summary>
                <pre className="mono">{report.gitignore_suggestions.join("\n")}</pre>
              </details>
              <div className="actions">
                <button className="primary" onClick={fixGitignore}>
                  Add rules to .gitignore and re-analyze
                </button>
              </div>
            </div>
          )}
          {(report.git.line_ending_files?.length ?? 0) > 0 && (
            <div className="card inner" data-testid="eol-fix">
              <div className="small-text">
                {report.git.line_ending_files!.length} file(s) changed only in line endings. One rule fixes it for everyone:
              </div>
              <div className="actions">
                <button onClick={fixLineEndings}>Add .gitattributes (* text=auto eol=lf)</button>
              </div>
              {eolNote && <div className="small-text">{eolNote}</div>}
            </div>
          )}
          {(report.tracked_build_output?.length ?? 0) > 0 && project && (
            <div className="inner" data-testid="build-output">
              <StopTracking
                path={project.path}
                active={stage === "report"}
                preset={report.tracked_build_output!.map((s) => s.path)}
                onDone={() => analyze(project)}
              />
            </div>
          )}
          {report.route === "publish_into" && (
            <div className="banner info small-text" data-testid="publish-into-note">
              The GitHub repository exists but is empty, so there is nothing to open a pull request against. “Publish into it”
              commits this folder (you review the staged files; secret gate) and pushes it as the first branch.
            </div>
          )}
          {addedRules && (
            <div className="banner ok" data-testid="gitignore-added">
              {addedRules.length ? `Added to .gitignore: ${addedRules.join(" ")}` : ".gitignore already had GitPilot's rules."}
            </div>
          )}
          <div className="actions">
            <button onClick={() => project && analyze(project)}>Re-analyze</button>
            {stage === "report" && (
              <button className="primary" disabled={!canApply(report)} onClick={() => { setStage("mode"); preview(mode); }}>
                Next: CI mode
              </button>
            )}
          </div>
          {!canApply(report) && (
            <div className="banner fail">Fix the ✗ items above, then Re-analyze. Apply stays disabled until then.</div>
          )}
        </div>
      )}

      {report && stage === "mode" && (
        <div className="card">
          <h3>3. Existing CI and preview</h3>
          {MODES.map((m) => (
            <label key={m} className="check">
              <input type="radio" name="mode" checked={mode === m} onChange={() => preview(m)} />
              <span className="strong">{m}</span> <span className="muted small-text">{MODE_HELP[m]}</span>
            </label>
          ))}
          {proposal && (
            <div data-testid="proposal">
              <ul className="plain mono">
                {proposal.writes.map((f) => (
                  <li key={f}>+ {f}</li>
                ))}
                {proposal.deletions.map((f) => (
                  <li key={f} className="fail-text">
                    − {f}
                  </li>
                ))}
              </ul>
              <p className="muted small-text">
                {proposal.route === "pull_request"
                  ? `Committed on ${proposal.branch} (from origin/${proposal.base}), pushed through the secret gates, then a pull request into ${proposal.base}. ${proposal.base} itself is never pushed.`
                  : proposal.route === "publish_into"
                    ? `The GitHub repository ${report.git.github_repo ?? ""} is empty: GitPilot commits this folder through the secret gate after you review the staged files and pushes it as its first branch.`
                    : "Not on GitHub yet: GitPilot will git init (if needed), commit through the secret gate after you review the staged files, and create a new GitHub repository."}
              </p>
              {proposal.route === "publish" && (
                <div className="visibility-choice" data-testid="visibility">
                  <label className="check">
                    <input type="radio" name="import-visibility" checked={visibility === "private"} onChange={() => setVisibility("private")} />
                    <span className="strong">Private</span> <span className="muted small-text">only you (and people you invite) can see it</span>
                  </label>
                  <label className="check">
                    <input type="radio" name="import-visibility" checked={visibility === "public"} onChange={() => setVisibility("public")} />
                    <span className="strong">Public</span> <span className="muted small-text">anyone on the internet can see the code; you confirm separately</span>
                  </label>
                  {visibility === "public" && (
                    <div className="banner warn">Public: double-check the staged file list for anything internal before confirming.</div>
                  )}
                </div>
              )}
              {proposal.warnings.map((w) => (
                <div key={w} className="banner warn">
                  {w}
                </div>
              ))}
              {proposal.workflow_yaml && (
                <details open>
                  <summary className="muted small-text">.github/workflows/gitpilot.yml</summary>
                  <pre className="yaml">{proposal.workflow_yaml}</pre>
                </details>
              )}
              <details>
                <summary className="muted small-text">gitpilot.toml</summary>
                <pre className="yaml">{proposal.config_toml}</pre>
              </details>
              <div className="actions">
                <button className="primary" disabled={!canApply(report) || op.running} onClick={apply}>
                  {proposal.route === "pull_request"
                    ? "Apply via pull request"
                    : proposal.route === "publish_into"
                      ? "Publish into it"
                      : visibility === "public"
                        ? "Publish as PUBLIC repository"
                        : "Publish as private repository"}
                </button>
                <button onClick={() => setStage("report")}>Back</button>
              </div>
            </div>
          )}
        </div>
      )}

      {(stage === "apply" || stage === "pr" || stage === "done") && (
        <>
          <Steps steps={op.steps} />
          <div className="actions">
            <CancelButton op={op} />
          </div>
          {op.error?.kind === "missing_scope" && (
            <div className="banner fail">
              {op.error.message}
              <div className="actions">
                <button className="small" onClick={() => window.dispatchEvent(new CustomEvent("gitpilot:goto", { detail: "account" }))}>
                  Fix on Account
                </button>
              </div>
            </div>
          )}
          {op.error?.kind !== "missing_scope" && <ErrorBox error={op.error} />}
          {op.unstaged && <div className="banner warn">Nothing was committed; your project is unchanged.</div>}
          {stage === "apply" && !op.running && op.error && (
            <div className="actions">
              <button onClick={() => setStage("mode")}>Back</button>
            </div>
          )}
        </>
      )}

      {pr && (stage === "pr" || stage === "done") && (
        <div className="card" data-testid="pr-card">
          <div className="header-row">
            <h3>
              4. Pull request #{pr.number}: {pr.head} → {pr.base}
            </h3>
            <Badge badge={checksBadge(pr.checks_state, pr.state)} />
          </div>
          {pr.checks.length === 0 && <p className="muted">Waiting for GitHub Actions to report checks…</p>}
          <table className="table">
            <tbody>
              {pr.checks.map((c) => (
                <tr key={c.name}>
                  <td>
                    <Badge
                      badge={
                        c.status !== "completed"
                          ? { tone: "running", text: c.status.replace("_", " ") }
                          : ["success", "skipped", "neutral"].includes(c.conclusion)
                            ? { tone: "ok", text: c.conclusion }
                            : { tone: "fail", text: c.conclusion }
                      }
                    />
                  </td>
                  <td>{c.name}</td>
                  <td>
                    {c.url.startsWith("https://github.com/") && (
                      <button className="small" onClick={() => openUrl(c.url)}>
                        Details
                      </button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
          <div className="actions">
            <button onClick={() => openUrl(pr.url)}>Open PR on GitHub</button>
            {stage === "pr" && (
              <button className="primary" disabled={!canMerge(pr) || op.running} onClick={merge} title="Enabled when every check is green">
                Merge (squash)
              </button>
            )}
          </div>
          {stage === "pr" && pr.checks_state === "failure" && (
            <div className="banner fail">Checks are failing. Fix them on the branch (or close the PR); Merge stays disabled.</div>
          )}
        </div>
      )}

      {stage === "done" && (
        <div className="banner ok" data-testid="import-done">
          {outcome?.route === "publish"
            ? `Published ${outcome.result.repository} with GitPilot's setup.`
            : outcome?.route === "publish_into"
              ? `Pushed ${outcome.branch} into ${outcome.repository} with GitPilot's setup.`
            : `Merged. GitPilot's setup is on ${pr?.base}. Use Sync on ${pr?.base} to bring it into your local checkout.`}
          {project && (
            <div className="actions">
              <button className="small" onClick={() => onOpenProject(project.path)}>
                Go to project
              </button>
            </div>
          )}
        </div>
      )}
      <Log lines={op.log} />
    </section>
  );
}
