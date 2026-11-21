import { open } from "@tauri-apps/plugin-dialog";
import { useEffect, useState } from "react";
import { api } from "../api";
import { Badge, ErrorBox } from "../components";
import { ciBadge, groupProjects, mapLimit, type Badge as BadgeT } from "../logic";
import type { CommandError, ProjectRow } from "../types";

export default function Projects({
  projects,
  loading,
  error,
  loggedIn,
  refresh,
  onSelect,
  onNew,
  onImport,
}: {
  projects: ProjectRow[];
  loading: boolean;
  error: CommandError | null;
  loggedIn: boolean;
  refresh: () => void;
  onSelect: (p: ProjectRow) => void;
  onNew: () => void;
  onImport: () => void;
}) {
  const [badges, setBadges] = useState<Record<string, BadgeT | "loading" | "error">>({});
  const [addError, setAddError] = useState<CommandError | null>(null);
  const [askRemove, setAskRemove] = useState<string | null>(null);
  const remove = async (p: ProjectRow) => {
    setAskRemove(null);
    try {
      await api.removeProject(p.path);
      refresh();
    } catch (e) {
      setAddError(e as CommandError);
    }
  };

  useEffect(() => {
    if (!loggedIn || projects.length === 0) return;
    let alive = true;
    setBadges(Object.fromEntries(projects.map((p) => [p.path, "loading" as const])));
    mapLimit(projects, 3, async (p) => {
      let badge: BadgeT | "error";
      try {
        badge = ciBadge(await api.ci(p.path));
      } catch {
        badge = "error";
      }
      if (alive) setBadges((b) => ({ ...b, [p.path]: badge }));
    });
    return () => {
      alive = false;
    };
  }, [projects, loggedIn]);

  const add = async () => {
    setAddError(null);
    const picked = await open({ directory: true, multiple: false, title: "Add an existing project folder" });
    if (typeof picked !== "string") return;
    try {
      await api.addProject(picked);
      refresh();
    } catch (e) {
      setAddError(e as CommandError);
    }
  };

  return (
    <section>
      <div className="header-row">
        <h1>Projects</h1>
        <div className="actions">
          <button className="primary" onClick={onNew}>
            New project
          </button>
          <button onClick={onImport}>Add existing</button>
          <button onClick={add} title="Only register the folder (no analysis, no changes)">
            Register folder…
          </button>
          <button onClick={refresh} disabled={loading}>
            Refresh
          </button>
        </div>
      </div>
      <ErrorBox error={error ?? addError} />
      {loading && projects.length === 0 && <p className="muted">Loading…</p>}
      {!loading && projects.length === 0 && (
        <p className="muted">No projects yet. Use “New project” or “Add existing”.</p>
      )}
      {groupProjects(projects).map(([group, rows]) => (
        <div key={group} className="group">
          <h2>{group}</h2>
          <table className="table projects">
            <thead>
              <tr>
                <th>Name</th>
                <th>Technology</th>
                <th>CI</th>
                <th>Path</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {rows.map((p) => {
                const b = badges[p.path];
                return (
                  <tr key={p.label} className="clickable" onClick={() => onSelect(p)}>
                    <td className="strong">{p.name}</td>
                    <td>{p.kind_label}</td>
                    <td>
                      {!loggedIn ? (
                        <span className="muted">login first</span>
                      ) : b === "loading" || b === undefined ? (
                        <span className="muted">…</span>
                      ) : b === "error" ? (
                        <span className="badge tone-none" title="No GitHub origin or not reachable">
                          —
                        </span>
                      ) : (
                        <Badge badge={b} />
                      )}
                    </td>
                    <td className="mono muted">{p.path}</td>
                    <td onClick={(e) => e.stopPropagation()}>
                      {askRemove === p.path ? (
                        <span className="actions tight">
                          <button className="small danger" onClick={() => remove(p)} data-testid={`remove-${p.name}`}>
                            Remove from GitPilot
                          </button>
                          <button className="small" onClick={() => setAskRemove(null)}>
                            Keep
                          </button>
                          <span className="muted small-text">The folder and its files stay on disk.</span>
                        </span>
                      ) : (
                        <button className="small" title="Remove from GitPilot (the folder is not touched)" onClick={() => setAskRemove(p.path)}>
                          ✕
                        </button>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      ))}
    </section>
  );
}
