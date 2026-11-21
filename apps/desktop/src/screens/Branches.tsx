import { useCallback, useEffect, useState } from "react";
import { api } from "../api";
import { Badge, CancelButton, ErrorBox, Log, Steps, useOperation } from "../components";
import { branchNameError, branchSyncText, canMergeAny, checksBadge, defaultPrBase, mergeMethodLabel, prBaseFor } from "../logic";
import type { BranchList, CommandError, MergeOutcome, PrInfo, ProjectRow, UpdateInfo, UpdateMode, UpdateOutcome } from "../types";

/** Branches (here and on GitHub), update from a base branch, pull requests, merge when green. */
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
  const [head, setHead] = useState("");
  const [base, setBase] = useState("");
  const [title, setTitle] = useState("");
  const [merged, setMerged] = useState<MergeOutcome | null>(null);
  const [notes, setNotes] = useState<string[]>([]);
  const [updatePick, setUpdatePick] = useState("");
  const [mode, setMode] = useState<UpdateMode>("merge");
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [update, setUpdate] = useState<UpdateOutcome | null>(null);
  const [aborted, setAborted] = useState(false);
  const [openError, setOpenError] = useState<CommandError | null>(null);
  // Bumped after every operation so the merge/rebase state is read again.
  const [tick, setTick] = useState(0);
  const op = useOperation();
  const autoBase = list ? (list.has_develop && list.current !== "develop" ? "develop" : list.default_branch) : "";
  const updateBase = updatePick || autoBase;
  const setUpdateBase = (b: string) => setUpdatePick(b === autoBase ? "" : b);

  const load = useCallback(async () => {
    setError(null);
    let l: BranchList | null = null;
    try {
      l = await api.branches(project.path);
      setList(l);
      const current = l.current;
      // "" = the current branch (follows switches); an explicit other branch is kept.
      setHead((h) => (h && h !== current && l!.branches.some((b) => b.name === h) ? h : ""));
      setFrom((f) => (f && l!.branches.some((b) => b.name === f) ? f : l!.has_develop ? "develop" : l!.default_branch));
      // "" = automatic (develop for feature branches, else the default branch); an explicit
      // choice is kept while it is valid.
      setUpdatePick((u) => (u && u !== current && l!.branches.some((b) => b.name === u) ? u : ""));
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

  // PR target follows the chosen From branch (feature -> develop, develop -> main).
  useEffect(() => {
    if (list) setBase(prBaseFor(head || list.current, list.branches, list.default_branch, list.has_develop));
  }, [head, list, list?.current, list?.has_develop, list?.branches.length, tick]);

  // Merge/rebase state and whether rebase is allowed for this branch.
  useEffect(() => {
    if (!active || !list) return;
    api
      .updateInfo(project.path, updateBase || null)
      .then((i) => {
        setInfo(i);
        if (i.rebase && !i.rebase.allowed) setMode("merge");
      })
      .catch(() => setInfo(null));
  }, [active, list, updateBase, project.path, tick]);

  // Refresh PR checks every 15 s while visible and something is pending.
  useEffect(() => {
    if (!active || !prs.some((p) => p.checks_state === "pending" || p.checks_state === "none")) return;
    const t = setTimeout(() => api.prs(project.path).then(setPrs).catch(() => undefined), 15_000);
    return () => clearTimeout(t);
  }, [active, prs, project.path]);

  const run = async <T,>(task: Parameters<typeof op.run<T>>[0]) => {
    setMerged(null);
    setAborted(false);
    const out = await op.run<T>(task);
    await load();
    setTick((t) => t + 1);
    return out;
  };

  const fetchAll = () => run((on, id) => api.fetchBranches(project.path, on, id));
  const create = () =>
    run((on, id) => api.createBranch(project.path, name.trim(), from || null, true, on, id)).then((b) => {
      if (b) setName("feature/");
    });
  const switchTo = (b: string) => run((on, id) => api.switchBranch(project.path, b, on, id));
  const push = () => run((on, id) => api.pushBranch(project.path, on, id));
  const deleteLocal = (b: string) => run((on, id) => api.deleteLocalBranch(project.path, b, on, id));
  const setupDevelop = async () => {
    const out = await run((on, id) => api.setupDevelop(project.path, on, id));
    if (out) {
      setNotes(out.notes);
      setFrom("develop");
    }
  };
  const openPr = () =>
    run((on, id) => api.openPr(project.path, base, title.trim() || null, head && head !== list?.current ? head : null, on, id)).then(
      () => setTitle(""),
    );
  const merge = async (n: number) => {
    const out = await run<MergeOutcome>((on, id) => api.mergeBranchPr(project.path, n, on, id));
    if (out) setMerged(out);
  };
  const doUpdate = async () => {
    setUpdate(null);
    const out = await run<UpdateOutcome>((on, id) => api.updateFrom(project.path, updateBase, mode, on, id));
    if (out) setUpdate(out);
  };
  const doContinue = async () => {
    const out = await run<UpdateOutcome>((on, id) => api.continueUpdate(project.path, on, id));
    if (out) setUpdate(out);
  };
  const doAbort = async () => {
    const out = await run<UpdateMode>((on, id) => api.abortUpdate(project.path, on, id));
    if (out) {
      setUpdate(null);
      setAborted(true);
    }
  };
  const forcePush = () => run((on, id) => api.forcePush(project.path, on, id)).then((b) => b && setUpdate(null));
  const openFile = (file: string) => {
    setOpenError(null);
    api.openEditor(project.path, file, null).catch((e) => setOpenError(e as CommandError));
  };

  const nameErr = branchNameError(name);
  const current = list?.current ?? null;
  const dirty = (list?.dirty.length ?? 0) > 0;
  const prHead = head || current;
  const headIsCurrent = prHead === current;
  const inProgress = info?.in_progress ?? null;
  const conflicted = inProgress?.conflicted ?? update?.conflicted ?? [];
  const rebase = info?.rebase ?? null;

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

      {inProgress && (
        <div className="card warn-card" data-testid="conflicts">
          <h3>
            {inProgress.kind === "merge" ? "Merge" : "Rebase"} in progress{inProgress.branch ? ` on ${inProgress.branch}` : ""}
          </h3>
          {conflicted.length > 0 ? (
            <>
              <p className="small-text">
                Resolve each file in VS Code (choose the changes, remove the &lt;&lt;&lt;&lt;&lt;&lt;&lt; ======= &gt;&gt;&gt;&gt;&gt;&gt;&gt;
                markers, save), then Continue. Abort puts the branch back exactly as it was.
              </p>
              <ul className="plain mono">
                {conflicted.map((f) => (
                  <li key={f}>
                    ✗ {f}{" "}
                    <button className="small" onClick={() => openFile(f)}>
                      Open in VS Code
                    </button>
                  </li>
                ))}
              </ul>
            </>
          ) : (
            <p className="small-text">No conflicts left: Continue to finish.</p>
          )}
          <ErrorBox error={openError} />
          <div className="actions">
            <button className="primary" disabled={op.running} onClick={doContinue}>
              Continue
            </button>
            <button className="danger" disabled={op.running} onClick={doAbort}>
              Abort
            </button>
          </div>
        </div>
      )}
      {aborted && <div className="banner ok" data-testid="aborted">Aborted. The branch is back where it was before the update.</div>}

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
                  <td className={`mono small-text ${b.gone ? "muted" : ""}`} data-testid={`sync-${b.name}`}>
                    {branchSyncText(b)}
                  </td>
                  <td className="small-text muted">{b.last_commit}</td>
                  <td className="actions tight">
                    {b.current ? (
                      (!b.remote || b.ahead > 0) &&
                      !b.gone && (
                        <button className="small primary" disabled={op.running} onClick={push}>
                          Push branch
                        </button>
                      )
                    ) : (
                      <button className="small" disabled={op.running} onClick={() => switchTo(b.name)}>
                        Switch
                      </button>
                    )}
                    {b.gone && !b.current && !b.protected && (
                      <button className="small danger" disabled={op.running} onClick={() => deleteLocal(b.name)}>
                        Delete local copy
                      </button>
                    )}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {list && current && (
        <div className="card" data-testid="update-from">
          <h3>Update {current} from…</h3>
          <div className="form-grid">
            <label className="field">
              Base branch
              <select value={updateBase} onChange={(e) => setUpdateBase(e.target.value)}>
                {list.branches
                  .filter((b) => b.name !== current)
                  .map((b) => (
                    <option key={b.name} value={b.name}>
                      {b.name}
                    </option>
                  ))}
              </select>
            </label>
            <div className="field">
              How
              <label className="check">
                <input type="radio" name={`mode-${project.path}`} checked={mode === "merge"} onChange={() => setMode("merge")} />
                Merge <span className="muted small-text">(default, keeps history)</span>
              </label>
              <label className="check">
                <input
                  type="radio"
                  name={`mode-${project.path}`}
                  checked={mode === "rebase"}
                  disabled={!rebase?.allowed}
                  onChange={() => setMode("rebase")}
                />
                Rebase{" "}
                <span className="muted small-text">
                  {rebase?.allowed
                    ? rebase.pushed
                      ? "(already on GitHub: needs a force-with-lease push afterwards)"
                      : "(not pushed yet)"
                    : rebase?.reason ?? ""}
                </span>
              </label>
            </div>
          </div>
          <p className="muted small-text">
            Brings GitHub's {updateBase || "base"} into {current}. Conflicts stop it: you resolve them in VS Code, then Continue
            (or Abort). Nothing is pushed until you push.
          </p>
          <button className="primary" disabled={!updateBase || dirty || !!inProgress || op.running} onClick={doUpdate}>
            Update from {updateBase}
          </button>
          {dirty && <div className="small-text muted">Push your uncommitted changes first.</div>}
          {update?.state === "up_to_date" && <div className="banner ok">{update.branch} already has everything from {update.base}.</div>}
          {update?.state === "updated" && (
            <div className="banner ok" data-testid="updated">
              {update.branch} updated{update.incoming ? ` (${update.incoming} commit(s) from ${update.base})` : ""}.
              <div className="actions">
                {update.needs_force_push ? (
                  <button className="small danger" disabled={op.running} onClick={forcePush}>
                    Push (force-with-lease)
                  </button>
                ) : (
                  <button className="small primary" disabled={op.running} onClick={() => push().then(() => setUpdate(null))}>
                    Push branch
                  </button>
                )}
              </div>
            </div>
          )}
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

        <div className="card" data-testid="pr-form">
          <h3>Pull request</h3>
          <div className="form-grid">
            <label className="field">
              From
              <select value={prHead ?? ""} onChange={(e) => setHead(e.target.value === current ? "" : e.target.value)} data-testid="pr-from">
                {list?.branches
                  .filter((b) => !b.gone)
                  .map((b) => (
                    <option key={b.name} value={b.name}>
                      {b.name}
                      {b.current ? " (current)" : ""}
                    </option>
                  ))}
              </select>
            </label>
            <label className="field">
              Into
              <select value={base} onChange={(e) => setBase(e.target.value)} data-testid="pr-into">
                {list?.branches
                  .filter((b) => b.name !== prHead && b.remote)
                  .map((b) => (
                    <option key={b.name} value={b.name}>
                      {b.name}
                    </option>
                  ))}
              </select>
            </label>
            <label className="field">
              Title (optional)
              <input value={title} onChange={(e) => setTitle(e.target.value)} placeholder={prHead === "develop" ? "Release" : ""} />
            </label>
          </div>
          {prHead && list && (
            <p className="muted small-text">
              Merge method: {mergeMethodLabel(prHead, base, list.default_branch)}. GitPilot pushes {prHead} first if needed and
              merges only when every check is green.
              {base !== defaultPrBase(prHead, list.default_branch, list.has_develop) && " (Not the usual target for this branch.)"}
            </p>
          )}
          <button
            className="primary"
            disabled={!prHead || !base || prHead === base || (headIsCurrent && dirty) || op.running}
            onClick={openPr}
          >
            Open pull request
          </button>
          {headIsCurrent && dirty && <div className="small-text muted">Push your uncommitted changes first.</div>}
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
