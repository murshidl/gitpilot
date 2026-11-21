import { useCallback, useEffect, useState } from "react";
import { api } from "../api";
import { CancelButton, ErrorBox, Log, Steps, useOperation } from "../components";
import type { CommandError, LocalPlan, LocalResult, LocalStatus, ProjectRow } from "../types";

/** Deploy to This PC: build + run the project with Docker Desktop, health check, Stop, Logs. */
export default function LocalDeploy({ project, active }: { project: ProjectRow; active: boolean }) {
  const [plan, setPlan] = useState<LocalPlan | null>(null);
  const [status, setStatus] = useState<LocalStatus | null>(null);
  const [error, setError] = useState<CommandError | null>(null);
  const [postgres, setPostgres] = useState(false);
  const [writeFiles, setWriteFiles] = useState(true);
  const [port, setPort] = useState("");
  const [result, setResult] = useState<LocalResult | null>(null);
  const [logs, setLogs] = useState<string[] | null>(null);
  const [showFile, setShowFile] = useState<string | null>(null);
  const op = useOperation();

  const load = useCallback(async () => {
    setError(null);
    try {
      const p = await api.localPlan(project.path);
      setPlan(p);
      setPostgres((cur) => cur || p.postgres_suggested);
      setPort((cur) => cur || String(p.port));
    } catch (e) {
      setError(e as CommandError);
    }
    api
      .localStatus(project.path)
      .then(setStatus)
      .catch(() => setStatus(null));
  }, [project.path]);
  useEffect(() => {
    if (active) load();
  }, [active, load]);

  const portNumber = Number(port);
  const portOk = Number.isInteger(portNumber) && portNumber >= 1024 && portNumber <= 65535;
  const needsFiles = plan ? plan.files.some((f) => !f.exists) : false;

  const start = async () => {
    setResult(null);
    setLogs(null);
    const out = await op.run<LocalResult>((on, id) =>
      api.localUp({ path: project.path, postgres, writeFiles, port: portOk ? portNumber : null }, on, id),
    );
    if (out) setResult(out);
    load();
  };
  const stop = async () => {
    await op.run((on, id) => api.localDown(project.path, on, id));
    setResult(null);
    load();
  };
  const showLogs = async () => {
    try {
      setLogs(await api.localLogs(project.path, 200));
    } catch (e) {
      setError(e as CommandError);
    }
  };

  if (!plan) {
    return (
      <div className="card" data-testid="local-deploy">
        <h3>This PC (Docker Desktop)</h3>
        <ErrorBox error={error} />
        {!error && <p className="muted">Checking…</p>}
      </div>
    );
  }

  const engine = plan.docker;
  const running = status?.running ?? false;

  return (
    <div className="card" data-testid="local-deploy">
      <div className="header-row">
        <h3>This PC (Docker Desktop)</h3>
        {running ? <span className="badge tone-ok">running</span> : <span className="badge tone-none">stopped</span>}
      </div>
      <ErrorBox error={error} />
      {!plan.supported && <div className="banner warn">{plan.reason}</div>}
      {engine === "engine_down" && (
        <div className="banner fail" data-testid="engine-down">
          Docker engine not running. Start Docker Desktop and wait for “Engine running”. If it stays down: quit Docker Desktop,
          run <span className="mono">wsl --shutdown</span>, start it again. Then press Refresh.
        </div>
      )}
      {engine === "missing" && <div className="banner fail">Docker Desktop is not installed.</div>}
      {plan.supported && (
        <>
          <dl className="facts">
            <dt>Build</dt>
            <dd>{plan.source}</dd>
            <dt>URL</dt>
            <dd className="mono">{status?.url ?? plan.url}</dd>
            <dt>Settings</dt>
            <dd className="small-text">
              {plan.uses_env_file ? "your .env (not committed)" : "no .env"} + GitPilot's local values (outside the repository)
            </dd>
          </dl>
          {plan.files.map((f) => (
            <div key={f.path} className="small-text">
              <span className="mono">{f.path}</span>:{" "}
              {f.exists ? (
                <span className="muted">exists, used as is</span>
              ) : (
                <>
                  GitPilot adds it{" "}
                  <button className="link" onClick={() => setShowFile(showFile === f.path ? null : f.path)}>
                    {showFile === f.path ? "hide" : "preview"}
                  </button>
                </>
              )}
              {showFile === f.path && <pre className="yaml">{f.content}</pre>}
            </div>
          ))}
          {needsFiles && (
            <label className="check">
              <input type="checkbox" checked={writeFiles} onChange={(e) => setWriteFiles(e.target.checked)} />
              Add the missing file(s) to the project (not committed; commit them with Push if you want to keep them)
            </label>
          )}
          {plan.prisma && (
            <label className="check">
              <input type="checkbox" checked={postgres} onChange={(e) => setPostgres(e.target.checked)} />
              Local Postgres database (password generated on this PC, stored outside the repository; migrations run first)
            </label>
          )}
          <label className="field inline">
            Port on this PC
            <input value={port} onChange={(e) => setPort(e.target.value)} style={{ width: "6em" }} />
          </label>
          {plan.notes.map((n) => (
            <div key={n} className="muted small-text">
              {n}
            </div>
          ))}
          <div className="actions">
            <button
              className="primary"
              disabled={op.running || engine !== "available" || !portOk || (!plan.has_dockerfile && !writeFiles)}
              onClick={start}
            >
              {running ? "Rebuild and restart" : "Deploy to This PC"}
            </button>
            <button disabled={op.running || !status || status.services.length === 0} onClick={stop}>
              Stop
            </button>
            <button disabled={op.running || !status || status.services.length === 0} onClick={showLogs}>
              Logs
            </button>
            <button disabled={op.running} onClick={load}>
              Refresh
            </button>
            <CancelButton op={op} />
          </div>
        </>
      )}
      {status && status.services.length > 0 && (
        <table className="table small-text" data-testid="local-services">
          <tbody>
            {status.services.map((s) => (
              <tr key={s.service}>
                <td className="mono">{s.service}</td>
                <td>{s.state}</td>
                <td>{s.health || "—"}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      <Steps steps={op.steps} />
      <ErrorBox error={op.error} />
      {result && (
        <div className={`banner ${result.healthy ? "ok" : "warn"}`} data-testid="local-result">
          {result.healthy
            ? `Running and healthy: ${result.url} (HTTP ${result.http_status}). Open it in your browser.`
            : `Started, but ${result.url} does not answer yet${result.http_status ? ` (HTTP ${result.http_status})` : ""}. Check Logs.`}
          {result.written.length > 0 && <div>Added to the project: {result.written.join(", ")} (not committed).</div>}
        </div>
      )}
      {logs && (
        <details open className="log">
          <summary>Container logs (last {logs.length} lines)</summary>
          <pre>{logs.join("\n")}</pre>
        </details>
      )}
      <Log lines={op.log} />
    </div>
  );
}
