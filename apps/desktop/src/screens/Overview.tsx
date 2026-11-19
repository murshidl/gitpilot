import { useCallback, useEffect, useState } from "react";
import { api } from "../api";
import { ErrorBox, Log, useOperation } from "../components";
import type { AppInfo, CommandError, ProjectDetail, ProjectRow, ValidateReport } from "../types";

/** Project detail, reloaded whenever the screen becomes active (files change outside). */
export function useDetail(project: ProjectRow, active: boolean) {
  const [detail, setDetail] = useState<ProjectDetail | null>(null);
  const [error, setError] = useState<CommandError | null>(null);
  const [loading, setLoading] = useState(false);
  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      setDetail(await api.detail(project.path));
    } catch (e) {
      setError(e as CommandError);
    } finally {
      setLoading(false);
    }
  }, [project.path]);
  useEffect(() => {
    setDetail(null);
  }, [project.path]);
  useEffect(() => {
    if (active) load();
  }, [load, active]);
  return { detail, error, loading, load };
}

export default function Overview({
  project,
  info,
  active,
}: {
  project: ProjectRow;
  info: AppInfo | null;
  active: boolean;
}) {
  const { detail, error, loading, load } = useDetail(project, active);
  const [actionError, setActionError] = useState<CommandError | null>(null);
  const [pipe, setPipe] = useState<ValidateReport | null>(null);
  const [askEject, setAskEject] = useState(false);
  const pipeOp = useOperation();

  const loadPipe = useCallback(() => {
    api
      .pipelineState(project.path)
      .then(setPipe)
      .catch(() => setPipe(null));
  }, [project.path]);
  useEffect(() => {
    if (active) loadPipe();
  }, [active, loadPipe, detail]);

  const resync = async () => {
    await pipeOp.run((on, id) => api.resync(project.path, on, id));
    loadPipe();
    load();
  };
  const eject = async () => {
    setAskEject(false);
    setActionError(null);
    try {
      await api.eject(project.path);
    } catch (e) {
      setActionError(e as CommandError);
    }
    loadPipe();
  };
  const editor = info?.editors[0]?.name ?? "VS Code";

  const act = (p: Promise<void>) => {
    setActionError(null);
    p.catch((e) => setActionError(e as CommandError));
  };

  return (
    <section>
      <div className="header-row">
        <h1>{project.name}</h1>
        <button onClick={load} disabled={loading}>
          Refresh
        </button>
      </div>
      <div className="actions">
        <button className="primary" onClick={() => act(api.openEditor(project.path))}>
          Open in {editor}
        </button>
        <button onClick={() => act(api.openFolder(project.path))}>Open folder</button>
        <button disabled={!detail?.github_url} onClick={() => detail?.github_url && act(api.openUrl(detail.github_url))}>
          Open on GitHub
        </button>
      </div>
      {info && info.editors.length === 0 && (
        <div className="banner warn">No code editor found. Install VS Code (or Cursor) and its “code” shell command.</div>
      )}
      <ErrorBox error={error ?? actionError} />
      {detail && (
        <div className="card">
          <dl className="facts">
            <dt>Path</dt>
            <dd className="mono">{detail.path}</dd>
            <dt>Technology</dt>
            <dd>{detail.kind_label}</dd>
            <dt>Branch</dt>
            <dd className="mono">{detail.git?.branch ?? "—"}</dd>
            <dt>Origin</dt>
            <dd className="mono">{detail.git?.origin ?? "—"}</dd>
            <dt>Pipeline</dt>
            <dd>{detail.has_pipeline_config ? "gitpilot.toml" : "not configured"}</dd>
          </dl>
          {detail.note && <p className="muted">{detail.note}</p>}
        </div>
      )}
      {pipe && (
        <div className={`card ${pipe.hand_edited ? "warn-card" : ""}`} data-testid="pipeline-state">
          <div className="header-row">
            <h3>GitPilot workflow</h3>
            <span className={`badge ${!pipe.managed ? "tone-none" : pipe.hand_edited ? "tone-warn" : "tone-ok"}`}>
              {!pipe.managed ? "not managed (ejected)" : pipe.hand_edited ? "edited by hand" : "managed"}
            </span>
          </div>
          {pipe.managed && pipe.hand_edited && (
            <>
              <p className="small-text">
                <span className="mono">.github/workflows/gitpilot.yml</span> differs from what GitPilot generated. Re-sync
                overwrites it with the generated version (review with git diff, then push); Eject keeps your edits and
                GitPilot stops managing the file.
              </p>
              <div className="actions">
                <button disabled={pipeOp.running} onClick={resync}>
                  Re-sync (overwrite with generated)
                </button>
                {!askEject ? (
                  <button disabled={pipeOp.running} onClick={() => setAskEject(true)}>
                    Eject (stop managing)
                  </button>
                ) : (
                  <>
                    <button className="danger" onClick={eject}>
                      Yes, stop managing
                    </button>
                    <button onClick={() => setAskEject(false)}>No</button>
                  </>
                )}
              </div>
            </>
          )}
          {pipe.unpinned.length > 0 && (
            <div className="banner warn">Unpinned actions: {pipe.unpinned.join(", ")} (gitpilot pipeline pin)</div>
          )}
          <ErrorBox error={pipeOp.error} />
          <Log lines={pipeOp.log} />
        </div>
      )}
      {detail?.is_repo && (
        <>
          <h2>Changed files</h2>
          {detail.changes.length === 0 ? (
            <p className="muted">Working tree clean.</p>
          ) : (
            <table className="table">
              <tbody>
                {detail.changes.map((c) => (
                  <tr key={c.file}>
                    <td className="mono status">{c.status}</td>
                    <td className="mono">{c.file}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          )}
        </>
      )}
    </section>
  );
}
