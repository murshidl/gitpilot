import { useEffect, useState } from "react";
import { api } from "../api";
import { CancelButton, ErrorBox, Log, Steps, useOperation } from "../components";
import { projectNameError } from "../logic";
import type { AppInfo, CommandError, NewProjectResult, TemplateInfo, TemplateId, Visibility } from "../types";

type Stage = "template" | "details" | "run";

/** New project wizard: template cards -> name/visibility -> options -> live progress -> result. */
export default function NewProject({
  info,
  loggedIn,
  onCreated,
  onOpenProject,
}: {
  info: AppInfo | null;
  loggedIn: boolean;
  onCreated: () => void;
  onOpenProject: (path: string) => void;
}) {
  const [templates, setTemplates] = useState<TemplateInfo[]>([]);
  const [loadError, setLoadError] = useState<CommandError | null>(null);
  const [stage, setStage] = useState<Stage>("template");
  const [template, setTemplate] = useState<TemplateId | null>(null);
  const [name, setName] = useState("");
  const [visibility, setVisibility] = useState<Visibility>("private");
  const [publish, setPublish] = useState(true);
  const [openEditor, setOpenEditor] = useState(true);
  const [develop, setDevelop] = useState(true);
  const [result, setResult] = useState<NewProjectResult | null>(null);
  const [actionError, setActionError] = useState<CommandError | null>(null);
  const op = useOperation();

  useEffect(() => {
    api.templates().then(setTemplates).catch((e) => setLoadError(e as CommandError));
  }, []);

  const chosen = templates.find((t) => t.id === template) ?? null;
  const nameError = projectNameError(name);
  const editorName = info?.editors[0]?.name ?? "VS Code";
  const hasEditor = (info?.editors.length ?? 0) > 0;

  const create = async () => {
    if (!template || nameError) return;
    setStage("run");
    setResult(null);
    setActionError(null);
    const out = await op.run<NewProjectResult>((on, id) =>
      api.newProject(
        { name: name.trim(), template, visibility, publish: publish && loggedIn, develop: develop && publish && loggedIn },
        on,
        id,
      ),
    );
    if (out) {
      setResult(out);
      onCreated();
      if (openEditor && hasEditor) {
        api.openEditor(out.path).catch((e) => setActionError(e as CommandError));
      }
    }
  };

  const reset = () => {
    setStage("template");
    setTemplate(null);
    setName("");
    setVisibility("private");
    setResult(null);
    setActionError(null);
  };

  const act = (p: Promise<void>) => {
    setActionError(null);
    p.catch((e) => setActionError(e as CommandError));
  };

  return (
    <section>
      <div className="header-row">
        <h1>New project</h1>
        {stage !== "template" && !op.running && (
          <button onClick={reset}>Start over</button>
        )}
      </div>
      <ErrorBox error={loadError} />

      {stage === "template" && (
        <>
          <p className="muted">Pick a template. Everything except Next.js is bundled in GitPilot (no download needed).</p>
          <div className="cards">
            {templates.map((t) => (
              <button
                key={t.id}
                className={`template-card ${template === t.id ? "selected" : ""}`}
                data-template={t.id}
                onClick={() => {
                  setTemplate(t.id);
                  setStage("details");
                }}
              >
                <span className="strong">{t.title}</span>
                <span className="muted small-text">{t.description}</span>
                <span className="small-text">
                  {t.needs_network ? "needs Node.js, npm + network" : "offline template"}
                </span>
              </button>
            ))}
          </div>
        </>
      )}

      {stage === "details" && chosen && (
        <div className="card">
          <div className="muted small-text">Template</div>
          <div className="strong">{chosen.title}</div>
          <label className="field">
            Project name (folder + GitHub repository)
            <input
              value={name}
              autoFocus
              maxLength={100}
              placeholder="my-project"
              onChange={(e) => setName(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && !nameError && create()}
            />
          </label>
          {name && nameError && <div className="small-text fail-text">{nameError}</div>}
          <div className="field">
            Visibility
            <div className="radio-row">
              <label>
                <input type="radio" checked={visibility === "private"} onChange={() => setVisibility("private")} /> Private
                (default)
              </label>
              <label>
                <input type="radio" checked={visibility === "public"} onChange={() => setVisibility("public")} /> Public
              </label>
            </div>
          </div>
          {visibility === "public" && (
            <div className="banner fail">
              PUBLIC: every file and commit is visible to everyone. GitPilot asks for a separate confirmation before
              publishing.
            </div>
          )}
          <div className="field">
            Options
            <label className="check">
              <input type="checkbox" checked={publish && loggedIn} disabled={!loggedIn} onChange={(e) => setPublish(e.target.checked)} />
              Publish to GitHub now {loggedIn ? "" : "(log in first)"}
            </label>
            <label className="check">
              <input
                type="checkbox"
                checked={develop && publish && loggedIn}
                disabled={!publish || !loggedIn}
                onChange={(e) => setDevelop(e.target.checked)}
              />
              Create develop branch (work on develop, release to main; main protected)
            </label>
            <label className="check">
              <input type="checkbox" checked={openEditor && hasEditor} disabled={!hasEditor} onChange={(e) => setOpenEditor(e.target.checked)} />
              Open in {editorName} after creation
            </label>
          </div>
          <p className="muted small-text">
            Creates {visibility === "public" ? "Public" : "Private"}/{name.trim() || "<name>"} in your workspace with README,
            .gitignore, .gitattributes, gitpilot.toml, a SHA-pinned workflow, git init and a first commit through the
            secret gate. Existing folders are never overwritten.
          </p>
          <div className="actions">
            <button className="primary" disabled={!!nameError} onClick={create}>
              Create project
            </button>
            <button onClick={() => setStage("template")}>Back</button>
          </div>
        </div>
      )}

      {stage === "run" && (
        <>
          <div className="actions">
            <CancelButton op={op} />
          </div>
          {op.running && <p className="muted">Creating {name.trim()}…</p>}
          <Steps steps={op.steps} />
          {op.error?.kind === "missing_scope" && (
            <div className="banner fail">
              {op.error.message}
              <div className="actions">
                <button className="small" onClick={() => window.dispatchEvent(new CustomEvent("gitpilot:goto", { detail: "account" }))}>
                  Fix on Account
                </button>
              </div>
            </div>
          )}
          {op.error?.kind !== "missing_scope" && <ErrorBox error={op.error} />}
          {!op.running && op.error && (
            <div className="actions">
              <button onClick={() => setStage("details")}>Back to details</button>
            </div>
          )}
          {result && (
            <div className="card ok-card" data-testid="new-result">
              <h3>Created {result.name}</h3>
              <dl className="facts">
                <dt>Folder</dt>
                <dd className="mono">{result.path}</dd>
                <dt>First commit</dt>
                <dd className="mono">
                  {result.commit} ({result.files.length} files)
                </dd>
                <dt>Repository</dt>
                <dd>{result.published ? `${result.published.repository} [${result.published.visibility}]` : "not published"}</dd>
                <dt>Actions pins</dt>
                <dd className="mono small-text">
                  {result.pins.map((p) => `${p.action} ${p.sha ? p.sha.slice(0, 12) : "(tag, not pinned)"}`).join(" · ")}
                </dd>
              </dl>
              {result.develop?.notes.map((n) => (
                <div key={n} className="banner info">
                  {n}
                </div>
              ))}
              {result.warnings.map((w) => (
                <div key={w} className="banner warn">
                  {w}
                </div>
              ))}
              <div className="actions">
                <button className="primary" onClick={() => act(api.openEditor(result.path))}>
                  Open in {editorName}
                </button>
                {result.published && (
                  <>
                    <button onClick={() => act(api.openUrl(result.published!.url))}>Open on GitHub</button>
                    <button onClick={() => act(api.openUrl(`${result.published!.url}/actions`))}>Actions</button>
                  </>
                )}
                <button onClick={() => onOpenProject(result.path)}>Go to project</button>
                <button onClick={reset}>New project</button>
              </div>
            </div>
          )}
          <ErrorBox error={actionError} />
          <Log lines={op.log} />
        </>
      )}
    </section>
  );
}
