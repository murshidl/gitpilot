import { useCallback, useEffect, useState } from "react";
import { api } from "../api";
import { Badge, CancelButton, ErrorBox, Log, Steps, useOperation } from "../components";
import { branchNameError, canMergeAny, checksBadge, defaultPrBase, mergeMethodLabel } from "../logic";
import type { BranchList, CommandError, MergeOutcome, PrInfo, ProjectRow } from "../types";

/** Branches (here and on GitHub), feature/release pull requests, merge when green. */
export default function Branches({
  project,
  active,
  onGoto,
}: {
  project: ProjectRow;
  active: boolean;
  onGoto: (page: "push" | "deploy" | "actions") => void;
}) {
  const [list, setList] = useState<BranchList | null>(null);
  const [prs, setPrs] = useState<PrInfo[]>([]);
  const [error, setError] = useState<CommandError | null>(null);
  const [name, setName] = useState("feature/");
  const [from, setFrom] = useState("");
  const [base, setBase] = useState("");
  const [title, setTitle] = useState("");
  const [merged, setMerged] = useState<MergeOutcome | null>(null);
  const [notes, setNotes] = useState<string[]>([]);
  const op = useOperation();

  const load = useCallback(async () => {
    setError(null);
    try {
      const l = await api.branches(project.path);
      setList(l);
      setBase(defaultPrBase(l.current, l.default_branch, l.has_develop));
      setFrom((f) => (f && l.branches.some((b) => b.name === f) ? f : l.has_develop ? "develop" : l.default_branch));
    } catch (e) {
      setError(e as CommandError);
    }
    try {
      setPrs(await api.prs(project.path));
    } catch {
      setPrs([]);
    }
  }, [project.path]);

  useEffect(() => {
    if (active) load();
  }, [active, load]);

  // Refresh PR checks every 15 s while visible and something is pending.
  useEffect(() => {
    if (!active || !prs.some((p) => p.checks_state === "pending" || p.checks_state === "none")) return;
    const t = setTimeout(() => api.prs(project.path).then(setPrs).catch(() => undefined), 15_000);
    return () => clearTimeout(t);
  }, [active, prs, project.path]);

  const run = async <T,>(task: Parameters<typeof op.run<T>>[0]) => {
    setMerged(null);
    const out = await op.run<T>(task);
    await load();
    return out;
  };

  const fetchAll = () => run((on, id) => api.fetchBranches(project.path, on, id));
  const create = () =>
    run((on, id) => api.createBranch(project.path, name.trim(), from || null, true, on, id)).then((b) => {
      if (b) setName("feature/");
    });
  const switchTo = (b: string) => run((on, id) => api.switchBranch(project.path, b, on, id));
  const push = () => run((on, id) => api.pushBranch(project.path, on, id));
  const setupDevelop = async () => {
    const out = await run((on, id) => api.setupDevelop(project.path, on, id));
    if (out) {
      setNotes(out.notes);
      setFrom("develop");
    }
  };
  const openPr = () => run((on, id) => api.openPr(project.path, base, title.trim() || null, on, id)).then(() => setTitle(""));
  const merge = async (n: number) => {
    const out = await run<MergeOutcome>((on, id) => api.mergeBranchPr(project.path, n, on, id));
    if (out) setMerged(out);
  };

  const nameErr = branchNameError(name);
  const current = list?.current ?? null;
  const dirty = (list?.dirty.length ?? 0) > 0;

  return (
    <section>
      <div className="header-row">
        <h1>Branches — {project.name}</h1>
        <div className="actions tight">
          <button disabled={op.running} onClick={fetchAll} title="git fetch --prune origin">
            Fetch from GitHub
          </button>
          <CancelButton op={op} />
        </div>
      </div>
      <ErrorBox error={error} />

      {list && !list.has_develop && (
        <div className="banner info" data-testid="no-develop">
          No <span className="mono">develop</span> branch yet. Set it up to work on develop (UAT) and release to{" "}
          {list.default_branch} (production) through pull requests.
          <div className="actions">
            <button className="primary" disabled={op.running || dirty} onClick={setupDevelop}>
              Set up develop
            </button>
          </div>
        </div>
      )}
      {notes.map((n) => (
        <div key={n} className="banner info">
          {n}
        </div>
      ))}

      {list && (
        <div className="card">
          <div className="muted small-text">
            You are on <span className="mono strong">{current ?? "(detached)"}</span>.
            {dirty && ` ${list.dirty.length} uncommitted change(s) — they move with you when switching; Push them first to keep things clean.`}
          </div>
          <table className="table" data-testid="branches">
            <thead>
              <tr>
                <th>Branch</th>
                <th>Where</th>
                <th>Sync</th>
                <th>Last commit</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {list.branches.map((b) => (
                <tr key={b.name} className={b.current ? "current-row" : ""}>
                  <td className="mono strong">
                    {b.current ? "● " : ""}
                    {b.name} {b.protected && <span className="badge tone-none">protected</span>}
                  </td>
                  <td>{b.local && b.remote ? "here + GitHub" : b.local ? "here only" : "GitHub only"}</td>
                  <td className="mono small-text">
                    {b.local && !b.remote ? "not pushed" : ""}
                    {b.remote && b.ahead > 0 ? `↑${b.ahead} to push ` : ""}
                    {b.behind > 0 ? `↓${b.behind} to pull` : ""}
                    {b.local && b.remote && b.ahead === 0 && b.behind === 0 ? "in sync" : ""}
                  </td>
                  <td className="small-text muted">{b.last_commit}</td>
                  <td>
                    {b.current ? (
                      (!b.remote || b.ahead > 0) && (
                        <button className="small primary" disabled={op.running} onClick={push}>
                          Push branch
                        </button>
                      )
                    ) : (
                      <button className="small" disabled={op.running} onClick={() => switchTo(b.name)}>
                        Switch
                      </button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      <div className="form-cards">
        <div className="card">
          <h3>New branch</h3>
          <div className="form-grid">
            <label className="field">
              Name
              <input value={name} onChange={(e) => setName(e.target.value)} />
            </label>
            <label className="field">
              From
              <select value={from} onChange={(e) => setFrom(e.target.value)}>
                {list?.branches.map((b) => (
                  <option key={b.name} value={b.name}>
                    {b.name}
                  </option>
                ))}
              </select>
            </label>
          </div>
          {name && name !== "feature/" && nameErr && <div className="small-text fail-text">{nameErr}</div>}
          <p className="muted small-text">Created on this PC, switched to, and pushed to GitHub (origin).</p>
          <button className="primary" disabled={!!nameErr || op.running} onClick={create}>
            Create and push
          </button>
        </div>

        <div className="card">
          <h3>Pull request from {current ?? "…"}</h3>
          <div className="form-grid">
            <label className="field">
              Into
              <select value={base} onChange={(e) => setBase(e.target.value)}>
                {list?.branches
                  .filter((b) => b.name !== current && b.remote)
                  .map((b) => (
                    <option key={b.name} value={b.name}>
                      {b.name}
                    </option>
                  ))}
              </select>
            </label>
            <label className="field">
              Title (optional)
              <input value={title} onChange={(e) => setTitle(e.target.value)} placeholder={current === "develop" ? "Release" : ""} />
            </label>
          </div>
          {current && list && (
            <p className="muted small-text">
              Merge method: {mergeMethodLabel(current, base, list.default_branch)}. GitPilot pushes the branch first and
              merges only when every check is green.
            </p>
          )}
          <button className="primary" disabled={!current || !base || current === base || dirty || op.running} onClick={openPr}>
            Open pull request
          </button>
          {dirty && <div className="small-text muted">Push your uncommitted changes first.</div>}
        </div>
      </div>

      <h2>Open pull requests</h2>
      {prs.length === 0 && <p className="muted">None.</p>}
      {prs.map((p) => (
        <div key={p.number} className="card" data-testid={`pr-${p.number}`}>
          <div className="header-row">
            <h3>
              #{p.number} {p.title}{" "}
              <span className="muted small-text mono">
                {p.head} → {p.base}
              </span>
            </h3>
            <Badge badge={checksBadge(p.checks_state, p.state)} />
          </div>
          <ul className="plain small-text">
            {p.checks.map((c) => (
              <li key={c.name}>
                {c.status !== "completed" ? "⏳" : ["success", "skipped", "neutral"].includes(c.conclusion) ? "✓" : "✗"} {c.name}
              </li>
            ))}
          </ul>
          <div className="actions">
            <button onClick={() => api.openUrl(p.url).catch((e) => setError(e))}>Open on GitHub</button>
            <button className="primary" disabled={!canMergeAny(p) || op.running} onClick={() => merge(p.number)}>
              Merge ({list ? mergeMethodLabel(p.head, p.base, list.default_branch) : "…"})
            </button>
          </div>
        </div>
      ))}

      <Steps steps={op.steps} />
      <ErrorBox error={op.error} />
      {merged && (
        <div className="banner ok" data-testid="merged">
          PR #{merged.pr.number} merged ({merged.method}){merged.branch_deleted ? ", branch deleted" : ""}
          {merged.local_updated ? `, your ${merged.pr.base} is up to date` : ""}.
          <div className="actions">
            <button className="small primary" onClick={() => onGoto("deploy")}>
              Deploy {merged.pr.base === "develop" ? "to UAT" : ""}
            </button>
            <button className="small" onClick={() => onGoto("actions")}>
              Actions
            </button>
          </div>
        </div>
      )}
      <Log lines={op.log} />
    </section>
  );
}
