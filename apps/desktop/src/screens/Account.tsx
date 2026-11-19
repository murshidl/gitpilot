import { useState } from "react";
import { api } from "../api";
import { CancelButton, ErrorBox, Log, type Operation } from "../components";
import { isWorkflowScopeMissing } from "../logic";
import type { AuthStatus } from "../types";

/** `op` lives in App so a waiting login survives switching screens. */
export default function Account({
  auth,
  loading,
  op,
  refresh,
}: {
  auth: AuthStatus | null;
  loading: boolean;
  op: Operation;
  refresh: () => void;
}) {
  const [done, setDone] = useState<string | null>(null);

  const act = async (task: Parameters<typeof op.run>[0], verb: string) => {
    setDone(null);
    const result = await op.run(task);
    if (result !== null) setDone(typeof result === "string" ? `${verb} @${result}` : verb);
    refresh();
  };

  return (
    <section>
      <h1>GitHub account</h1>
      {loading && !auth && <p className="muted">Checking GitHub CLI…</p>}
      {auth && !auth.gh_installed && (
        <div className="banner fail">
          GitHub CLI (gh) is not installed or not on PATH. Install it from cli.github.com, then restart GitPilot.
        </div>
      )}
      {auth && !auth.git_installed && <div className="banner fail">Git is not installed or not on PATH.</div>}
      {auth?.gh_installed && (
        <div className="card">
          <div className="account-line">
            {auth.logged_in && auth.user ? (
              <>
                <span className="avatar">{auth.user.slice(0, 1).toUpperCase()}</span>
                <span className="account-name">@{auth.user}</span>
                <span className="badge tone-ok">connected</span>
              </>
            ) : (
              <span className="muted">Not connected to GitHub.</span>
            )}
          </div>
          <p className="muted small-text">
            Your token stays in GitHub CLI / the OS credential store; GitPilot never stores it.
          </p>
          {auth.logged_in && (
            <div className="small-text" data-testid="scopes">
              Token scopes:{" "}
              {auth.scopes === null ? (
                <span className="muted">not reported by gh (fine-grained or app token)</span>
              ) : (
                auth.scopes.map((s) => (
                  <span key={s} className={`badge ${s === "workflow" ? "tone-ok" : "tone-none"} scope`}>
                    {s}
                  </span>
                ))
              )}
            </div>
          )}
          {auth.logged_in && isWorkflowScopeMissing(auth.missing_scopes) && (
            <div className="banner fail" data-testid="missing-scope">
              Missing <span className="mono">workflow</span> scope: GitHub rejects pushes of .github/workflows/* files
              (new projects, imports, GitPilot's own CI).
              <div className="actions">
                <button
                  className="primary"
                  disabled={op.running}
                  onClick={() => act((on, id) => api.refreshScopes(on, id), "Workflow scope added for")}
                >
                  Fix: add workflow scope
                </button>
              </div>
              <div className="muted small-text">Runs gh auth refresh -h github.com -s workflow (browser + one-time code).</div>
            </div>
          )}
          <div className="actions">
            <button className="primary" disabled={op.running} onClick={() => act((on, id) => api.login(on, id), "Connected")}>
              {auth.logged_in ? "Add / re-login account" : "Login with browser"}
            </button>
            {auth.logged_in && auth.user && (
              <button
                className="danger"
                disabled={op.running}
                onClick={() => act((on, id) => api.logout(auth.user!, on, id), `Logged out @${auth.user}`)}
              >
                Logout @{auth.user}
              </button>
            )}
            <button disabled={op.running || loading} onClick={refresh}>
              Refresh
            </button>
            <CancelButton op={op} />
          </div>
          {auth.accounts.length > 1 && (
            <>
              <h3>Accounts</h3>
              <ul className="plain">
                {auth.accounts.map((a) => (
                  <li key={a}>
                    <span className="mono">@{a}</span>{" "}
                    {a === auth.user ? (
                      <span className="badge tone-ok">active</span>
                    ) : (
                      <button
                        className="small"
                        disabled={op.running}
                        onClick={() => act((on, id) => api.switchUser(a, on, id), "Switched to")}
                      >
                        Switch
                      </button>
                    )}
                  </li>
                ))}
              </ul>
            </>
          )}
        </div>
      )}
      {op.running && <p className="muted">Waiting for GitHub CLI…</p>}
      {done && <div className="banner ok">{done}</div>}
      <ErrorBox error={op.error} />
      <Log lines={op.log} />
    </section>
  );
}
