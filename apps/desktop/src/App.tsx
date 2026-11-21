import { listen } from "@tauri-apps/api/event";
import { useCallback, useEffect, useRef, useState } from "react";
import { api, AUTH_CHANNEL, CONFIRM_CHANNEL, CONFIRM_CLOSED_CHANNEL, EVENT_CHANNEL } from "./api";
import { CancelButton, useOperation } from "./components";
import { confirmIsDangerous } from "./logic";
import Account from "./screens/Account";
import Actions from "./screens/Actions";
import Branches from "./screens/Branches";
import Deploy from "./screens/Deploy";
import LocalDeploy from "./screens/LocalDeploy";
import Servers from "./screens/Servers";
import ImportProject from "./screens/ImportProject";
import NewProject from "./screens/NewProject";
import Overview from "./screens/Overview";
import Projects from "./screens/Projects";
import Push from "./screens/Push";
import Security from "./screens/Security";
import type { AppInfo, AuthStatus, CiState, CommandError, ConfirmRequest, EngineEvent, ProjectRow } from "./types";

/** Shown instead of GitHub-only screens for a folder that is not on GitHub yet. */
function NotOnGitHub({ project, onPublish }: { project: ProjectRow; onPublish: () => void }) {
  return (
    <section>
      <div className="card" data-testid="not-on-github">
        <h3>{project.name} is not on GitHub yet</h3>
        <p className="muted">
          This folder has no GitHub repository linked, so there are no Actions runs, branches or pull requests to show.
          Publish it first: GitPilot checks it, adds its CI setup, commits through the secret gate and creates the
          repository, private or public, your choice.
        </p>
        <div className="actions">
          <button className="primary" onClick={onPublish}>
            Publish to GitHub…
          </button>
        </div>
      </div>
    </section>
  );
}

type Page = "account" | "projects" | "new" | "import" | "servers" | "overview" | "push" | "security" | "actions" | "branches" | "deploy";

const PROJECT_PAGES: [Page, string][] = [
  ["overview", "Overview"],
  ["push", "Push & Sync"],
  ["branches", "Branches & PRs"],
  ["security", "Security"],
  ["actions", "Actions"],
  ["deploy", "Deploy"],
];

export default function App() {
  const [page, setPage] = useState<Page>("account");
  const [info, setInfo] = useState<AppInfo | null>(null);
  const [auth, setAuth] = useState<AuthStatus | null>(null);
  const [authLoading, setAuthLoading] = useState(true);
  const [authCode, setAuthCode] = useState<string | null>(null);
  const [projects, setProjects] = useState<ProjectRow[]>([]);
  const [projectsLoading, setProjectsLoading] = useState(false);
  const [projectsError, setProjectsError] = useState<CommandError | null>(null);
  const [selected, setSelected] = useState<ProjectRow | null>(null);
  // Every project opened this session stays mounted (hidden), so a running push/scan
  // keeps its progress when you switch to another project and back.
  const [visited, setVisited] = useState<ProjectRow[]>([]);
  const [ci, setCi] = useState<Record<string, CiState>>({});
  const [confirms, setConfirms] = useState<ConfirmRequest[]>([]);
  const [warmSince, setWarmSince] = useState(0);
  const staged = useRef<Record<string, string[]>>({});
  // Lives here (not in Account) so a login waiting for the browser survives navigation.
  const authOp = useOperation();

  const refreshAuth = useCallback(async () => {
    setAuthLoading(true);
    try {
      setAuth(await api.authStatus());
    } catch {
      setAuth(null);
    } finally {
      setAuthLoading(false);
    }
  }, []);

  const refreshProjects = useCallback(async () => {
    setProjectsLoading(true);
    setProjectsError(null);
    try {
      setProjects(await api.projects());
    } catch (e) {
      setProjectsError(e as CommandError);
    } finally {
      setProjectsLoading(false);
    }
  }, []);

  useEffect(() => {
    api.appInfo().then(setInfo).catch(() => setInfo(null));
    refreshAuth();
    refreshProjects();
  }, [refreshAuth, refreshProjects]);

  // Start on Projects once we know the account is connected.
  const startedOnProjects = useRef(false);
  useEffect(() => {
    if (!startedOnProjects.current && auth?.logged_in) {
      startedOnProjects.current = true;
      setPage((p) => (p === "account" ? "projects" : p));
    }
  }, [auth]);

  useEffect(() => {
    const subscriptions = [
      listen<ConfirmRequest>(CONFIRM_CHANNEL, (m) => setConfirms((c) => [...c, m.payload])),
      listen<{ id: number }>(CONFIRM_CLOSED_CHANNEL, (m) =>
        setConfirms((c) => c.filter((r) => r.id !== m.payload.id)),
      ),
      listen<{ code: string }>(AUTH_CHANNEL, (m) => setAuthCode(m.payload.code)),
      listen<{ opId: string; event: EngineEvent }>(EVENT_CHANNEL, (m) => {
        const e = m.payload.event;
        if (e.type === "staged_files") staged.current[m.payload.opId] = e.files;
      }),
    ];
    return () => {
      subscriptions.forEach((s) => s.then((unlisten) => unlisten()));
    };
  }, []);

  const answer = (request: ConfirmRequest, accepted: boolean) => {
    setConfirms((c) => c.filter((r) => r.id !== request.id));
    delete staged.current[request.opId];
    api.answer(request.id, accepted).catch(() => undefined);
  };

  const loadCi = (path: string) =>
    api
      .ci(path)
      .then((state) => setCi((c) => ({ ...c, [path]: state })))
      .catch(() => undefined);

  const publishProject = (p: ProjectRow) => {
    setPage("import");
    window.dispatchEvent(new CustomEvent("gitpilot:import", { detail: p }));
  };

  const select = (p: ProjectRow) => {
    loadCi(p.path);
    setSelected(p);
    setVisited((v) => (v.some((x) => x.path === p.path) ? v : [...v, p]));
    setPage("overview");
  };

  // "Go to project" from the wizards: refresh the list, then open that project.
  const openProjectPath = useCallback(
    async (path: string) => {
      let rows = projects;
      try {
        rows = await api.projects();
        setProjects(rows);
      } catch {
        // keep the old list
      }
      const row = rows.find((r) => r.path === path);
      if (row) select(row);
    },
    // `select` only uses state setters.
    [projects],
  );

  // Buttons elsewhere (e.g. "Fix on Account" after a missing_scope error) navigate here.
  useEffect(() => {
    const go = (e: Event) => {
      const target = (e as CustomEvent<string>).detail;
      if (target === "account" || target === "projects" || target === "servers") setPage(target);
    };
    window.addEventListener("gitpilot:goto", go);
    return () => window.removeEventListener("gitpilot:goto", go);
  }, []);

  // A code belongs to one login attempt.
  useEffect(() => {
    if (!authOp.running) setAuthCode(null);
  }, [authOp.running]);

  const current = confirms[0];
  const show = (p: Page) => (page === p ? undefined : "hidden");

  return (
    <div className="app">
      <nav className="sidebar">
        <div className="brand">
          GitPilot <span className="muted">{info ? `v${info.version}` : ""}</span>
        </div>
        <button className={`nav ${page === "account" ? "active" : ""}`} onClick={() => setPage("account")}>
          Account
          <span className="nav-meta">{auth?.user ? `@${auth.user}` : authLoading ? "…" : "not connected"}</span>
        </button>
        <button className={`nav ${page === "projects" ? "active" : ""}`} onClick={() => setPage("projects")}>
          Projects
        </button>
        <button className={`nav sub ${page === "new" ? "active" : ""}`} onClick={() => setPage("new")}>
          New project
        </button>
        <button className={`nav sub ${page === "import" ? "active" : ""}`} onClick={() => setPage("import")}>
          Add existing
        </button>
        <button className={`nav ${page === "servers" ? "active" : ""}`} onClick={() => setPage("servers")}>
          Servers
        </button>
        {selected && (
          <div className="project-nav">
            <div className="project-name" title={selected.path}>
              {selected.label}
            </div>
            {PROJECT_PAGES.map(([id, label]) => (
              <button key={id} className={`nav sub ${page === id ? "active" : ""}`} onClick={() => setPage(id)}>
                {label}
              </button>
            ))}
          </div>
        )}
      </nav>
      <main className="content">
        {authOp.running && (
          <div className="banner info auth-code">
            {authCode ? (
              <>
                <div>Enter this one-time code on the GitHub page that opened in your browser:</div>
                <div className="code">{authCode}</div>
              </>
            ) : (
              <div>Starting GitHub login…</div>
            )}
            <div className="actions">
              <button className="small" onClick={() => api.openUrl("https://github.com/login/device")}>
                Open github.com/login/device
              </button>
              <CancelButton op={authOp} />
            </div>
          </div>
        )}
        <div className={show("account")}>
          <Account auth={auth} loading={authLoading} op={authOp} refresh={refreshAuth} />
        </div>
        <div className={show("projects")}>
          <Projects
            projects={projects}
            loading={projectsLoading}
            error={projectsError}
            loggedIn={!!auth?.logged_in}
            refresh={refreshProjects}
            onSelect={select}
            onNew={() => setPage("new")}
            onImport={() => setPage("import")}
          />
        </div>
        <div className={show("new")}>
          <NewProject info={info} loggedIn={!!auth?.logged_in} onCreated={refreshProjects} onOpenProject={openProjectPath} />
        </div>
        <div className={show("servers")}>
          <Servers active={page === "servers"} />
        </div>
        <div className={show("import")}>
          <ImportProject active={page === "import"} onRegistered={refreshProjects} onOpenProject={openProjectPath} />
        </div>
        {/* Project screens stay mounted per visited project so running operations keep their state. */}
        {visited.map((p) => {
          const current = selected?.path === p.path;
          const shown = (x: Page) => (current && page === x ? undefined : "hidden");
          // Unknown (still loading) counts as on GitHub, so nothing flickers for normal projects.
          const offline = ci[p.path]?.on_github === false;
          const notOnGitHub = <NotOnGitHub project={p} onPublish={() => publishProject(p)} />;
          return (
            <div key={p.path} data-project={p.path}>
              <div className={shown("overview")}>
                {offline && (
                  <div className="banner info" data-testid="publish-banner">
                    Not on GitHub yet.{" "}
                    <button className="small primary" onClick={() => publishProject(p)}>
                      Publish to GitHub…
                    </button>
                  </div>
                )}
                <Overview project={p} info={info} active={current && page === "overview"} />
              </div>
              <div className={shown("push")}>
                {offline ? notOnGitHub : <Push project={p} active={current && page === "push"} onPushed={() => setWarmSince(Date.now())} />}
              </div>
              <div className={shown("security")}>
                <Security project={p} />
              </div>
              <div className={shown("actions")}>
                {offline ? notOnGitHub : <Actions project={p} warmSince={warmSince} active={current && page === "actions"} />}
              </div>
              <div className={shown("branches")}>
                {offline ? (
                  notOnGitHub
                ) : (
                  <Branches project={p} active={current && page === "branches"} onGoto={(target) => setPage(target)} />
                )}
              </div>
              <div className={shown("deploy")}>
                {offline ? (
                  <section>
                    <h1>Deploy — {p.name}</h1>
                    <LocalDeploy project={p} active={current && page === "deploy"} />
                    {notOnGitHub}
                  </section>
                ) : (
                  <Deploy
                    project={p}
                    active={current && page === "deploy"}
                    onDeployed={() => setWarmSince(Date.now())}
                    onGoto={(target) => setPage(target)}
                  />
                )}
              </div>
            </div>
          );
        })}
      </main>
      {current && (
        <div className="modal-backdrop">
          <div
            className={`modal ${confirmIsDangerous(current.confirmation.kind, current.confirmation.prompt) ? "danger-card" : ""}`}
            role="dialog"
          >
            <h2>Confirm</h2>
            <p>{current.confirmation.prompt}</p>
            {current.confirmation.kind === "merge_pr" && (
              <p className="small-text">This changes the default branch on GitHub (squash merge). Checks are green.</p>
            )}
            {current.confirmation.kind === "force_push" && (
              <p className="small-text">Uses --force-with-lease: refused if GitHub's copy changed since your last fetch.</p>
            )}
            {staged.current[current.opId]?.length ? (
              <>
                <div className="muted small-text">Staged files ({staged.current[current.opId].length}):</div>
                <ul className="plain mono staged-list">
                  {staged.current[current.opId].map((f) => (
                    <li key={f}>{f}</li>
                  ))}
                </ul>
              </>
            ) : null}
            <p className="muted small-text">No answer within {Math.round(current.timeoutSecs / 60)} min cancels.</p>
            <div className="actions">
              <button className="primary" onClick={() => answer(current, true)}>
                Confirm
              </button>
              <button onClick={() => answer(current, false)} autoFocus>
                Cancel
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
