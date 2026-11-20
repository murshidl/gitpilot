import { useCallback, useEffect, useState } from "react";
import { api } from "../api";
import { ErrorBox, Log, Steps, useOperation } from "../components";
import { hostError, labelNameError, METHOD_HELP } from "../logic";
import type { CommandError, ConnectMethod, ServerCheck, ServerEntry } from "../types";

/** Connected servers (stored on this PC; SSH key login, no passwords). */
export default function Servers({ active }: { active: boolean }) {
  const [servers, setServers] = useState<ServerEntry[]>([]);
  const [error, setError] = useState<CommandError | null>(null);
  const [name, setName] = useState("");
  const [host, setHost] = useState("");
  const [user, setUser] = useState("deploy");
  const [port, setPort] = useState(22);
  const [method, setMethod] = useState<ConnectMethod>("runner");
  const [dir, setDir] = useState("/opt/gitpilot");
  const [checks, setChecks] = useState<Record<string, ServerCheck>>({});
  const [askRemove, setAskRemove] = useState<string | null>(null);
  const op = useOperation();

  const load = useCallback(async () => {
    try {
      setServers(await api.servers());
    } catch (e) {
      setError(e as CommandError);
    }
  }, []);
  useEffect(() => {
    if (active) load();
  }, [active, load]);

  const nameErr = labelNameError("server", name);
  const hostErr = hostError(host);
  const add = async () => {
    setError(null);
    try {
      const entry = await api.addServer(name.trim(), { host: host.trim(), user: user.trim(), port, method, deploy_dir: dir.trim() });
      setName("");
      setHost("");
      await load();
      await test(entry.name);
    } catch (e) {
      setError(e as CommandError);
    }
  };
  const test = async (server: string) => {
    const out = await op.run<ServerCheck>((on, id) => api.testServer(server, on, id));
    if (out) setChecks((c) => ({ ...c, [server]: out }));
  };
  const remove = async (server: string) => {
    setAskRemove(null);
    try {
      await api.removeServer(server);
      await load();
    } catch (e) {
      setError(e as CommandError);
    }
  };

  return (
    <section>
      <h1>Servers</h1>
      <p className="muted">
        Connect each server once, then add it to a project as an environment (Deploy screen). GitPilot logs in with your
        own SSH key; nothing secret is stored on this PC.
      </p>
      <ErrorBox error={error} />
      {servers.length > 0 && (
        <table className="table" data-testid="servers">
          <thead>
            <tr>
              <th>Name</th>
              <th>Method</th>
              <th>Login</th>
              <th>Deploy folder</th>
              <th>Status</th>
              <th />
            </tr>
          </thead>
          <tbody>
            {servers.map((s) => {
              const c = checks[s.name];
              return (
                <tr key={s.name}>
                  <td className="strong">{s.name}</td>
                  <td>{s.method}</td>
                  <td className="mono">
                    {s.user}@{s.host}:{s.port}
                  </td>
                  <td className="mono">{s.deploy_dir}</td>
                  <td>
                    {!c ? (
                      <span className="muted">not tested</span>
                    ) : c.problems.length === 0 ? (
                      <span className="badge tone-ok">ready</span>
                    ) : (
                      <span className="badge tone-fail">{c.problems.length} problem(s)</span>
                    )}
                  </td>
                  <td>
                    <div className="actions tight">
                      <button className="small" disabled={op.running} onClick={() => test(s.name)}>
                        Test connection
                      </button>
                      {askRemove === s.name ? (
                        <>
                          <button className="small danger" onClick={() => remove(s.name)}>
                            Yes, remove
                          </button>
                          <button className="small" onClick={() => setAskRemove(null)}>
                            No
                          </button>
                        </>
                      ) : (
                        <button className="small" onClick={() => setAskRemove(s.name)}>
                          Remove
                        </button>
                      )}
                    </div>
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      )}

      {Object.values(checks).map((c) => (
        <div key={c.name} className={`card ${c.problems.length ? "danger-card" : "ok-card"}`} data-testid={`check-${c.name}`}>
          <h3>
            {c.name}: {c.problems.length ? "not ready" : "ready for deployments"}
          </h3>
          <dl className="facts">
            <dt>System</dt>
            <dd>
              {c.distro || c.os} ({c.arch})
            </dd>
            <dt>Docker</dt>
            <dd>{c.docker}</dd>
            <dt>Compose</dt>
            <dd>{c.compose}</dd>
            <dt>curl</dt>
            <dd>{c.curl ? "yes" : "missing"}</dd>
            <dt>sudo</dt>
            <dd>{c.sudo_passwordless ? "passwordless" : "asks for a password (one manual step for the runner service)"}</dd>
            <dt>Deploy folder</dt>
            <dd>{c.deploy_dir}</dd>
            {c.runners.length > 0 && (
              <>
                <dt>Runners</dt>
                <dd className="mono">{c.runners.join(", ")}</dd>
              </>
            )}
          </dl>
          {c.problems.map((p) => (
            <div key={p} className="banner fail">
              {p}
            </div>
          ))}
        </div>
      ))}

      <div className="card">
        <h3>Add server</h3>
        <div className="form-grid">
          <label className="field">
            Name
            <input value={name} placeholder="uat" onChange={(e) => setName(e.target.value)} />
          </label>
          <label className="field">
            Host / IP
            <input value={host} placeholder="10.0.0.15 or uat.example.com" onChange={(e) => setHost(e.target.value)} />
          </label>
          <label className="field">
            SSH user
            <input value={user} onChange={(e) => setUser(e.target.value)} />
          </label>
          <label className="field">
            Port
            <input type="number" min={1} max={65535} value={port} onChange={(e) => setPort(Number(e.target.value) || 22)} />
          </label>
          <label className="field">
            Deploy folder
            <input value={dir} onChange={(e) => setDir(e.target.value)} />
          </label>
        </div>
        {name && nameErr && <div className="small-text fail-text">{nameErr}</div>}
        {host && hostErr && <div className="small-text fail-text">{hostErr}</div>}
        <div className="field">
          Connection method
          {(["runner", "ssh"] as ConnectMethod[]).map((m) => (
            <label key={m} className="check">
              <input type="radio" checked={method === m} onChange={() => setMethod(m)} />
              <span className="strong">{m}</span> <span className="muted small-text">{METHOD_HELP[m]}</span>
            </label>
          ))}
        </div>
        <div className="actions">
          <button className="primary" disabled={!!nameErr || !!hostErr || !user.trim() || op.running} onClick={add}>
            Add and test connection
          </button>
        </div>
        <p className="muted small-text">
          First time? Put your public key on the server once (PowerShell):{" "}
          <span className="mono">
            type $env:USERPROFILE\.ssh\id_ed25519.pub | ssh {user || "user"}@{host || "host"} "mkdir -p ~/.ssh && cat &gt;&gt;
            ~/.ssh/authorized_keys"
          </span>
        </p>
      </div>
      <Steps steps={op.steps} />
      <ErrorBox error={op.error} />
      <Log lines={op.log} />
    </section>
  );
}
