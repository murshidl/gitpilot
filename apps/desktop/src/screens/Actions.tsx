import { Fragment, useEffect, useRef, useState } from "react";
import { api } from "../api";
import { Badge, ErrorBox } from "../components";
import { isActive, openableHint, pollDelay, relativeTime, runBadge } from "../logic";
import type { CommandError, ProjectRow, RunFailure, RunSummary } from "../types";

const FAILED = ["failure", "timed_out", "startup_failure"];

/** Why a run failed: failed job/step, last log lines, file:line -> editor, hints. */
export function FailurePanel({ project, failure }: { project: ProjectRow; failure: RunFailure }) {
  const [error, setError] = useState<CommandError | null>(null);
  const openFile = (file: string, line: number) => {
    setError(null);
    api.openEditor(project.path, file, line).catch((e) => setError(e as CommandError));
  };
  const openUrl = (url: string) => api.openUrl(url).catch((e) => setError(e as CommandError));
  return (
    <div className="card danger-card failure" data-testid="run-failure">
      <ErrorBox error={error} />
      {failure.jobs.length === 0 && <p className="muted">GitHub reports no failed job (cancelled or startup failure).</p>}
      {failure.jobs.map((j) => (
        <div key={j.name} className="small-text">
          <strong>Failed job:</strong> {j.name}
          {j.steps.map((s) => (
            <div key={s.number} className="mono">
              ✗ step {s.number}: {s.name}
            </div>
          ))}
        </div>
      ))}
      {failure.hints.map((h, i) => (
        <div key={i} className="banner info small-text" data-testid={`hint-${h.id}`}>
          <strong>{h.title}</strong>
          <div>{h.detail}</div>
          {openableHint(h.url) && (
            <div className="actions">
              <button className="small" onClick={() => openUrl(h.url!)}>
                {h.id === "semgrep" ? "Rule details" : h.id === "trivy" ? "Advisory" : "Guide"}
              </button>
            </div>
          )}
        </div>
      ))}
      {failure.locations.length > 0 && (
        <table className="table small-text" data-testid="failure-locations">
          <tbody>
            {failure.locations.map((r) => (
              <tr key={`${r.file}:${r.line}`}>
                <td className="mono">
                  {r.file}:{r.line}
                  {r.column ? `:${r.column}` : ""}
                </td>
                <td className="muted">{r.message}</td>
                <td>
                  {r.exists ? (
                    <button className="small primary" onClick={() => openFile(r.file, r.line)}>
                      Open in VS Code
                    </button>
                  ) : (
                    <span className="muted">not in this checkout</span>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
      {failure.lines.length > 0 && (
        <details open>
          <summary className="muted small-text">
            Last {failure.lines.length} relevant log lines (of {failure.total_lines})
          </summary>
          <pre className="log-lines">
            {failure.lines.map((l, i) => (
              <div key={i} className={/error|failed|panicked/i.test(l.text) ? "line err" : "line"}>
                {l.text}
              </div>
            ))}
          </pre>
        </details>
      )}
      <div className="actions">
        <button className="small" onClick={() => openUrl(failure.url)}>
          Full log on GitHub
        </button>
      </div>
    </div>
  );
}

type FailureState = RunFailure | "loading" | { error: CommandError };

/** Polls only while visible. */
export default function Actions({
  project,
  warmSince,
  active,
}: {
  project: ProjectRow;
  warmSince: number;
  active: boolean;
}) {
  const [runs, setRuns] = useState<RunSummary[]>([]);
  const [error, setError] = useState<CommandError | null>(null);
  const [updated, setUpdated] = useState<number | null>(null);
  const [now, setNow] = useState(Date.now());
  const mountedAt = useRef(Date.now());
  const [open, setOpen] = useState<number | null>(null);
  const [failures, setFailures] = useState<Record<number, FailureState>>({});

  useEffect(() => {
    if (!active) return;
    let alive = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    mountedAt.current = Date.now();
    const tick = async () => {
      let latest: RunSummary[] = [];
      try {
        latest = await api.runs(project.path, 15);
        if (!alive) return;
        setRuns(latest);
        setError(null);
        setUpdated(Date.now());
      } catch (e) {
        if (!alive) return;
        setError(e as CommandError);
      }
      const warm = Math.max(mountedAt.current, warmSince);
      timer = setTimeout(tick, pollDelay(latest, Date.now() - warm));
    };
    tick();
    return () => {
      alive = false;
      if (timer) clearTimeout(timer);
    };
  }, [project.path, warmSince, active]);

  useEffect(() => {
    if (!active) return;
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, [active]);

  const why = async (run: RunSummary) => {
    if (open === run.id) {
      setOpen(null);
      return;
    }
    setOpen(run.id);
    const known = failures[run.id];
    if (known && known !== "loading" && !("error" in known)) return;
    setFailures((f) => ({ ...f, [run.id]: "loading" }));
    try {
      const details = await api.runFailure(project.path, run.id);
      setFailures((f) => ({ ...f, [run.id]: details }));
    } catch (e) {
      setFailures((f) => ({ ...f, [run.id]: { error: e as CommandError } }));
    }
  };

  const live = runs.some(isActive);

  return (
    <section>
      <div className="header-row">
        <h1>Actions — {project.name}</h1>
        <span className={`live ${live ? "on" : ""}`}>
          {live ? "● live (5s)" : "auto-refresh"}
          {updated && <span className="muted"> · updated {relativeTime(new Date(updated).toISOString(), now)}</span>}
        </span>
      </div>
      <ErrorBox error={error} />
      {runs.length === 0 && !error && <p className="muted">Loading runs…</p>}
      {runs.length > 0 && (
        <table className="table">
          <thead>
            <tr>
              <th>Status</th>
              <th>Workflow</th>
              <th>Title</th>
              <th>Branch</th>
              <th>Event</th>
              <th>Started</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {runs.map((r) => {
              const f = failures[r.id];
              return (
                <Fragment key={r.id}>
                  <tr>
                    <td>
                      <Badge badge={runBadge(r)} />
                    </td>
                    <td>{r.workflow}</td>
                    <td>{r.title}</td>
                    <td className="mono">{r.branch}</td>
                    <td>{r.event}</td>
                    <td className="muted">{relativeTime(r.created_at, now)}</td>
                    <td className="actions tight">
                      {FAILED.includes(r.conclusion) && (
                        <button className="small primary" data-testid={`why-${r.id}`} onClick={() => why(r)}>
                          {open === r.id ? "Hide details" : "Why it failed"}
                        </button>
                      )}
                      <button className="small" onClick={() => api.openUrl(r.url).catch((e) => setError(e))}>
                        Open on GitHub
                      </button>
                    </td>
                  </tr>
                  {open === r.id && (
                    <tr>
                      <td colSpan={7}>
                        {f === undefined || f === "loading" ? (
                          <p className="muted">Reading the failed steps' log…</p>
                        ) : "error" in f ? (
                          <ErrorBox error={f.error} />
                        ) : (
                          <FailurePanel project={project} failure={f} />
                        )}
                      </td>
                    </tr>
                  )}
                </Fragment>
              );
            })}
          </tbody>
        </table>
      )}
    </section>
  );
}
