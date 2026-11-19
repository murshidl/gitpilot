import { useEffect, useState } from "react";
import { api } from "../api";
import { CancelButton, ErrorBox, FindingsTable, Log, useOperation } from "../components";
import { scannerState } from "../logic";
import type { ProjectRow, ScannerRun, ScanReport, ToolsReport } from "../types";

const STATE_TEXT = {
  ok: "ok",
  engine_down: "engine not running",
  skipped: "skipped",
  failed: "failed",
} as const;

export default function Security({ project }: { project: ProjectRow }) {
  const op = useOperation();
  const [tools, setTools] = useState<ToolsReport | null>(null);
  const [live, setLive] = useState<ScannerRun[]>([]);
  const [report, setReport] = useState<ScanReport | null>(null);

  const loadTools = () =>
    api
      .scanTools(project.path)
      .then(setTools)
      .catch(() => setTools(null));

  useEffect(() => {
    setReport(null);
    setLive([]);
    loadTools();
  }, [project.path]);

  const scan = async () => {
    setReport(null);
    setLive([]);
    const out = await op.run<ScanReport>(
      (on, id) => api.scan(project.path, on, id),
      (e) => {
        if (e.type === "scanner_status") setLive((l) => [...l, e.run]);
      },
    );
    if (out) setReport(out);
    loadTools();
  };

  const scanners = report?.scanners ?? live;
  const ok = scanners.filter((s) => scannerState(s) === "ok").length;
  const engineDown = scanners.some((s) => scannerState(s) === "engine_down") || tools?.docker_state === "engine_down";

  return (
    <section>
      <div className="header-row">
        <h1>Security — {project.name}</h1>
        <div className="actions">
          <CancelButton op={op} />
          <button className="primary" disabled={op.running} onClick={scan}>
            {op.running ? "Scanning…" : "Run scan"}
          </button>
        </div>
      </div>
      <p className="muted small-text">
        Secrets (built-in + gitleaks), code (Semgrep), dependencies and config (Trivy) — native tools or pinned Docker
        images.
      </p>
      {tools && (
        <div className="card">
          <div>
            Docker:{" "}
            {tools.docker_state === "available" ? (
              <span className="badge tone-ok">engine running</span>
            ) : tools.docker_state === "engine_down" ? (
              <span className="badge tone-warn">engine not running</span>
            ) : (
              <span className="badge tone-none">not installed</span>
            )}
          </div>
          {engineDown && (
            <div className="banner warn">
              Docker engine is not running. Start Docker Desktop and wait for “Engine running”; if it stays down: quit
              Docker Desktop, run <span className="mono">wsl --shutdown</span>, start it again.
            </div>
          )}
        </div>
      )}

      {scanners.length > 0 && (
        <>
          <h2>
            Scanners {report && <span className="muted">({ok}/{scanners.length} ok)</span>}
          </h2>
          <table className="table">
            <thead>
              <tr>
                <th>Category</th>
                <th>Tool</th>
                <th>Mode</th>
                <th>State</th>
                <th>Outcome</th>
              </tr>
            </thead>
            <tbody>
              {scanners.map((s, i) => {
                const st = scannerState(s);
                return (
                  <tr key={i}>
                    <td>{s.category}</td>
                    <td>{s.tool}</td>
                    <td className="mono muted">{s.mode}</td>
                    <td>
                      <span className={`badge tone-${st === "ok" ? "ok" : st === "failed" ? "fail" : "warn"}`}>
                        {STATE_TEXT[st]}
                      </span>
                    </td>
                    <td className="small-text">{s.outcome}</td>
                  </tr>
                );
              })}
              {op.running && (
                <tr>
                  <td colSpan={5} className="muted">
                    running…
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </>
      )}

      {report && (
        <>
          <div className={`banner ${report.passed ? "ok" : "fail"}`}>
            Gate (fail on {report.fail_on.toUpperCase()} and above): <strong>{report.passed ? "PASSED" : "FAILED"}</strong>
            {" — "}
            {report.findings.length} finding(s)
            {scanners.length - ok > 0 && `; ${scanners.length - ok} scanner(s) did not run, coverage incomplete`}
          </div>
          {report.findings.length > 0 ? (
            <FindingsTable findings={report.findings} projectPath={project.path} />
          ) : (
            <p className="muted">No findings.</p>
          )}
        </>
      )}
      <ErrorBox error={op.error} />
      <Log lines={op.log} />
    </section>
  );
}
