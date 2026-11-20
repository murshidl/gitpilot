import { useCallback, useEffect, useState } from "react";
import { api } from "../api";
import { CancelButton, ErrorBox, Log, Steps, useOperation } from "../components";
import { isProductionLike, labelNameError } from "../logic";
import LocalDeploy from "./LocalDeploy";
import type { CommandError, DeployDispatch, EnvironmentConfig, EnvironmentResult, ProjectRow, ServerEntry } from "../types";

/** Project deploy environments: connect to a server, deploy, remove. */
export default function Deploy({
  project,
  active,
  onDeployed,
  onGoto,
}: {
  project: ProjectRow;
  active: boolean;
  onDeployed: () => void;
  onGoto: (page: "push" | "actions" | "servers") => void;
}) {
  const [envs, setEnvs] = useState<EnvironmentConfig[]>([]);
  const [servers, setServers] = useState<ServerEntry[]>([]);
  const [error, setError] = useState<CommandError | null>(null);
  const [name, setName] = useState("uat");
  const [server, setServer] = useState("");
  const [auto, setAuto] = useState(false);
  const [branch, setBranch] = useState("");
  const [approval, setApproval] = useState(false);
  const [health, setHealth] = useState("http://127.0.0.1:3000/health");
  const [added, setAdded] = useState<EnvironmentResult | null>(null);
  const [dispatched, setDispatched] = useState<DeployDispatch | null>(null);
  const op = useOperation();

  const load = useCallback(async () => {
    setError(null);
    try {
      const [e, s] = await Promise.all([api.environments(project.path), api.servers()]);
      setEnvs(e);
      setServers(s);
      setServer((cur) => cur || s[0]?.name || "");
    } catch (e) {
      setError(e as CommandError);
    }
  }, [project.path]);
  useEffect(() => {
    if (active) load();
  }, [active, load]);

  // Deploys run only after your confirmation (auto off); production also needs approval.
  useEffect(() => {
    setApproval(isProductionLike(name));
    setAuto(false);
  }, [name]);

  const nameErr = labelNameError("environment", name);
  const add = async () => {
    setAdded(null);
    setDispatched(null);
    const out = await op.run<EnvironmentResult>((on, id) =>
      api.addEnvironment(
        {
          path: project.path,
          name: name.trim(),
          server,
          autoDeploy: auto,
          approval,
          healthUrl: health.trim() || null,
          branch: branch.trim() || null,
        },
        on,
        id,
      ),
    );
    if (out) setAdded(out);
    load();
  };
  const deploy = async (env: string) => {
    setAdded(null);
    setDispatched(null);
    const out = await op.run<DeployDispatch>((on, id) => api.deployEnvironment(project.path, env, on, id));
    if (out) {
      setDispatched(out);
      onDeployed();
    }
  };
  const remove = async (env: string) => {
    await op.run((on, id) => api.removeEnvironment(project.path, env, on, id));
    load();
  };

  return (
    <section>
      <h1>Deploy — {project.name}</h1>
      <LocalDeploy project={project} active={active} />
      <h2>Servers</h2>
      <ErrorBox error={error} />
      {envs.length === 0 ? (
        <p className="muted">No environments yet. Connect this project to a server below.</p>
      ) : (
        <table className="table" data-testid="environments">
          <thead>
            <tr>
              <th>Environment</th>
              <th>Server</th>
              <th>Method</th>
              <th>Deploys</th>
              <th>Health check</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {envs.map((e) => (
              <tr key={e.name}>
                <td className="strong">
                  {e.name} {isProductionLike(e.name) && <span className="badge tone-fail">production</span>}
                </td>
                <td>{e.server}</td>
                <td>{e.method}</td>
                <td>
                  {e.branch || "main"} · {e.auto_deploy ? "every push" : "on Deploy (you confirm)"}
                  {e.approval && e.github_environment ? " · approval" : ""}
                  {!e.github_environment && <span className="muted"> · no GitHub environment</span>}
                </td>
                <td className="mono small-text">{e.health_url}</td>
                <td>
                  <div className="actions tight">
                    <button
                      className={`small ${isProductionLike(e.name) ? "danger" : "primary"}`}
                      disabled={op.running}
                      onClick={() => deploy(e.name)}
                    >
                      Deploy
                    </button>
                    <button className="small" disabled={op.running} onClick={() => remove(e.name)}>
                      Remove
                    </button>
                  </div>
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      )}

      {dispatched && (
        <div className="banner ok" data-testid="deploy-dispatched">
          Deploy of {dispatched.git_ref} to {dispatched.environment} started.
          {dispatched.approval && " It waits for your approval on GitHub (run → Review deployments)."}
          <div className="actions">
            <button className="small" onClick={() => onGoto("actions")}>
              Follow on Actions
            </button>
          </div>
        </div>
      )}

      <div className="card">
        <h3>Add environment</h3>
        {servers.length === 0 ? (
          <p>
            No servers connected yet.{" "}
            <button className="small" onClick={() => onGoto("servers")}>
              Add a server
            </button>
          </p>
        ) : (
          <>
            <div className="form-grid">
              <label className="field">
                Name
                <input value={name} placeholder="uat" onChange={(e) => setName(e.target.value)} />
              </label>
              <label className="field">
                Server
                <select value={server} onChange={(e) => setServer(e.target.value)}>
                  {servers.map((s) => (
                    <option key={s.name} value={s.name}>
                      {s.name} ({s.method}, {s.host})
                    </option>
                  ))}
                </select>
              </label>
              <label className="field">
                Branch to deploy
                <input value={branch} placeholder={isProductionLike(name) ? "main" : "develop (if set up), else main"} onChange={(e) => setBranch(e.target.value)} />
              </label>
              <label className="field wide">
                Health check URL (called on the server)
                <input value={health} onChange={(e) => setHealth(e.target.value)} />
              </label>
            </div>
            {name && nameErr && <div className="small-text fail-text">{nameErr}</div>}
            <label className="check">
              <input type="checkbox" checked={auto} onChange={(e) => setAuto(e.target.checked)} /> Also deploy automatically
              on every push (off: only when you press Deploy and confirm)
            </label>
            <label className="check">
              <input type="checkbox" checked={approval} onChange={(e) => setApproval(e.target.checked)} /> Require my approval
              on GitHub before each deploy
            </label>
            <p className="muted small-text">
              GitPilot creates the GitHub environment, connects the server (installs the runner, or a deploy key for the ssh
              method), adds deploy/compose.yml if missing and regenerates the workflow. Push afterwards to activate it.
            </p>
            <div className="actions">
              <button className="primary" disabled={!!nameErr || !server || op.running} onClick={add}>
                Connect and add {name || "environment"}
              </button>
              <CancelButton op={op} />
            </div>
          </>
        )}
      </div>

      <Steps steps={op.steps} />
      <ErrorBox error={op.error} />
      {added && (
        <div className="card ok-card" data-testid="env-added">
          <h3>
            {added.environment.name} connected to {added.environment.server}
          </h3>
          <ul className="plain small-text">
            {added.runner && (
              <li>
                Runner {added.runner.label} {added.runner.version}
                {added.runner.service ? " running as a service" : " registered (start it as a service, see warning)"}
              </li>
            )}
            {added.github_values.map((v) => (
              <li key={v}>GitHub {v}</li>
            ))}
            {added.compose_created && <li>Created deploy/compose.yml</li>}
            <li>Workflow regenerated</li>
          </ul>
          {added.warnings.map((w) => (
            <div key={w} className="banner warn">
              {w}
            </div>
          ))}
          <div className="actions">
            <button className="primary" onClick={() => onGoto("push")}>
              Push to activate
            </button>
          </div>
        </div>
      )}
      <Log lines={op.log} />
    </section>
  );
}
