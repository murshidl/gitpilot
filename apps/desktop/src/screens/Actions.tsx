import { useEffect, useRef, useState } from "react";
import { api } from "../api";
import { Badge, ErrorBox } from "../components";
import { isActive, pollDelay, relativeTime, runBadge } from "../logic";
import type { CommandError, ProjectRow, RunSummary } from "../types";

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
            {runs.map((r) => (
              <tr key={r.id}>
                <td>
                  <Badge badge={runBadge(r)} />
                </td>
                <td>{r.workflow}</td>
                <td>{r.title}</td>
                <td className="mono">{r.branch}</td>
                <td>{r.event}</td>
                <td className="muted">{relativeTime(r.created_at, now)}</td>
                <td>
                  <button className="small" onClick={() => api.openUrl(r.url).catch((e) => setError(e))}>
                    Open on GitHub
                  </button>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </section>
  );
}
