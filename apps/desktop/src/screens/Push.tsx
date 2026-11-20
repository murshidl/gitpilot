import { useState } from "react";
import { api } from "../api";
import { CancelButton, ErrorBox, FindingsTable, Log, Steps, useOperation } from "../components";
import type { ProjectRow, PushOutcome, SyncOutcome } from "../types";
import { useDetail } from "./Overview";
import StopTracking from "./StopTracking";

export default function Push({
  project,
  active,
  onPushed,
}: {
  project: ProjectRow;
  active: boolean;
  onPushed: () => void;
}) {
  const { detail, load } = useDetail(project, active);
  const op = useOperation();
  const [message, setMessage] = useState("");
  const [result, setResult] = useState<string | null>(null);

  const push = async () => {
    setResult(null);
    const out = await op.run<PushOutcome>((on, id) => api.push(project.path, message, on, id));
    if (out) {
      setResult(
        `${out.committed ? "Committed and pushed" : "Nothing new to commit; pushed"} ${out.branch}.` +
          (out.history_scanned ? " History secret gate ran." : " History gate skipped (gitleaks not installed natively)."),
      );
      setMessage("");
      onPushed();
    }
    load();
  };

  const sync = async () => {
    setResult(null);
    const out = await op.run<SyncOutcome>((on, id) => api.sync(project.path, on, id));
    if (out) {
      setResult(`Synced ${out.branch}${out.fast_forwarded ? " (fast-forwarded first)" : ""}.`);
      onPushed();
    }
    load();
  };

  const blocked = op.error?.kind === "secrets_blocked";
  const eol = new Set(detail?.eol_only ?? []);
  const [eolFix, setEolFix] = useState<string | null>(null);
  const fixEol = async () => {
    try {
      const added = await api.fixLineEndings(project.path);
      setEolFix(added ? `Added "${added}" to .gitattributes. Push now commits the files with one line-ending style.` : ".gitattributes already has a text rule.");
      load();
    } catch (e) {
      setEolFix((e as { message: string }).message);
    }
  };

  return (
    <section>
      <h1>Push &amp; Sync — {project.name}</h1>
      {detail?.in_progress && (
        <div className="banner warn" data-testid="push-in-progress">
          A {detail.in_progress.kind} is in progress ({detail.in_progress.conflicted.length} conflicted file(s)). Finish it on
          Branches &amp; PRs (Continue or Abort) before pushing.
        </div>
      )}
      <div className="card">
        <div className="muted small-text">
          Branch <span className="mono">{detail?.git?.branch ?? "…"}</span> → origin. GitPilot stages all changes, runs the
          secret gate, asks you to confirm the staged files, commits, scans the commits to push, then pushes. It never
          force-pushes.
        </div>
        <h3>Changes ({detail?.changes.length ?? "…"})</h3>
        {detail && detail.changes.length === 0 && <p className="muted">Working tree clean.</p>}
        {detail && detail.changes.length > 0 && (
          <ul className="plain mono">
            {detail.changes.map((c) => (
              <li key={c.file}>
                <span className="status">{c.status}</span> {c.file}
                {eol.has(c.file) && <span className="badge tone-none">line endings only</span>}
              </li>
            ))}
          </ul>
        )}
        {eol.size > 0 && (
          <div className="banner info small-text" data-testid="eol-only">
            {eol.size} file(s) differ only in line endings (CRLF/LF), not real edits: Git converts them on this PC. Fix once
            with a .gitattributes rule, then Push commits them in one style.
            <div className="actions">
              <button className="small" onClick={fixEol}>
                Add .gitattributes (* text=auto eol=lf)
              </button>
            </div>
            {eolFix && <div>{eolFix}</div>}
          </div>
        )}
        <label className="field">
          Commit message
          <input
            value={message}
            maxLength={5000}
            placeholder="Describe the change"
            onChange={(e) => setMessage(e.target.value)}
            onKeyDown={(e) => e.key === "Enter" && message.trim() && !op.running && push()}
          />
        </label>
        <div className="actions">
          <button className="primary" disabled={op.running || !message.trim()} onClick={push}>
            Push
          </button>
          <button disabled={op.running} onClick={sync} title="Fast-forward from origin, then push (needs a clean tree)">
            Sync
          </button>
          <CancelButton op={op} />
        </div>
      </div>

      {op.staged && op.staged.length > 0 && (
        <div className="card">
          <h3>Staged for review</h3>
          <ul className="plain mono">
            {op.staged.map((f) => (
              <li key={f}>{f}</li>
            ))}
          </ul>
        </div>
      )}

      <Steps steps={op.steps} />

      {op.secretFindings && op.secretFindings.findings.length > 0 && (
        <div className={`card ${op.secretFindings.blocking > 0 ? "danger-card" : ""}`}>
          <h3>
            Secret gate ({op.secretFindings.history ? "commits to push" : "staged files"}):{" "}
            {op.secretFindings.blocking > 0 ? `${op.secretFindings.blocking} blocking` : "warnings only"}
          </h3>
          <FindingsTable findings={op.secretFindings.findings} projectPath={project.path} showFix={false} />
        </div>
      )}

      {blocked && (
        <div className="banner fail">
          <strong>Push blocked by the secret gate.</strong> {op.error!.message}
        </div>
      )}
      {op.unstaged && (
        <div className="banner warn">Unstaged the files GitPilot staged; your working tree is unchanged.</div>
      )}
      {!blocked && <ErrorBox error={op.error} />}
      {result && <div className="banner ok">{result}</div>}
      <Log lines={op.log} />
      <StopTracking path={project.path} active={active} onDone={() => load()} />
    </section>
  );
}
