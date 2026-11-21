import { useCallback, useEffect, useRef, useState } from "react";
import { api, newOpId } from "./api";
import { applyStep, location, openable, STEP_TITLES, stderrIsError, stripAnsi, type Badge as BadgeT, type Step } from "./logic";
import type { CommandError, EngineEvent, Finding } from "./types";

export function Badge({ badge }: { badge: BadgeT }) {
  return <span className={`badge tone-${badge.tone}`}>{badge.text}</span>;
}

export function ErrorBox({ error }: { error: CommandError | null }) {
  if (!error) return null;
  return (
    <div className={`banner ${error.kind === "cancelled" ? "warn" : "fail"}`}>
      <strong>{error.kind === "cancelled" ? "Cancelled" : "Error"}:</strong> {error.message}
    </div>
  );
}

export interface LogLine {
  text: string;
  tone: "out" | "err" | "info" | "notice" | "warning";
}

/** State of one long operation: steps, log, staged files, secret findings. */
export function useOperation() {
  const [steps, setSteps] = useState<Step[]>([]);
  const [log, setLog] = useState<LogLine[]>([]);
  const [staged, setStaged] = useState<string[] | null>(null);
  const [secretFindings, setSecretFindings] = useState<{ findings: Finding[]; blocking: number; history: boolean } | null>(null);
  const [unstaged, setUnstaged] = useState(false);
  const [running, setRunning] = useState(false);
  const [error, setError] = useState<CommandError | null>(null);
  const extra = useRef<((e: EngineEvent) => void) | null>(null);
  const opId = useRef<string | null>(null);
  const [cancelling, setCancelling] = useState(false);

  const onEvent = useCallback((e: EngineEvent) => {
    setSteps((s) => applyStep(s, e));
    switch (e.type) {
      case "child_output":
        setLog((l) => {
          const text = stripAnsi(e.line);
          return [...l, { text, tone: e.stderr && stderrIsError(text) ? "err" : "out" }];
        });
        break;
      case "info":
      case "notice":
      case "warning":
        setLog((l) => [...l, { text: e.message, tone: e.type }]);
        break;
      case "staged_files":
        setStaged(e.files);
        break;
      case "secret_findings":
        setSecretFindings({ findings: e.findings, blocking: e.blocking, history: e.scope === "unpushed_commits" });
        break;
      case "unstaged":
        setUnstaged(true);
        break;
    }
    extra.current?.(e);
  }, []);

  const run = useCallback(
    async <T,>(
      task: (on: (e: EngineEvent) => void, opId: string) => Promise<T>,
      also?: (e: EngineEvent) => void,
    ): Promise<T | null> => {
      setSteps([]);
      setLog([]);
      setStaged(null);
      setSecretFindings(null);
      setUnstaged(false);
      setError(null);
      setRunning(true);
      setCancelling(false);
      extra.current = also ?? null;
      const id = newOpId();
      opId.current = id;
      try {
        return await task(onEvent, id);
      } catch (e) {
        setError(e as CommandError);
        return null;
      } finally {
        opId.current = null;
        setRunning(false);
        setCancelling(false);
      }
    },
    [onEvent],
  );

  /** Stop the running operation (kills its git/gh/docker child). */
  const cancel = useCallback(() => {
    if (!opId.current) return;
    setCancelling(true);
    api.cancel(opId.current).catch(() => undefined);
  }, []);

  return { steps, log, staged, secretFindings, unstaged, running, cancelling, error, run, cancel };
}

export type Operation = ReturnType<typeof useOperation>;

export function CancelButton({ op }: { op: Operation }) {
  if (!op.running) return null;
  return (
    <button className="danger" disabled={op.cancelling} onClick={op.cancel}>
      {op.cancelling ? "Cancelling…" : "Cancel"}
    </button>
  );
}

export function Steps({ steps }: { steps: Step[] }) {
  if (steps.length === 0) return null;
  return (
    <ol className="steps">
      {steps.map((s, i) => (
        <li key={i} className={`step ${s.state}`}>
          <span className="dot" />
          <span className="title">{s.kind === "scanner" ? s.label : STEP_TITLES[s.kind]}</span>
          {s.kind !== "scanner" && <span className="muted"> {s.label}</span>}
        </li>
      ))}
    </ol>
  );
}

export function Log({ lines }: { lines: LogLine[] }) {
  const end = useRef<HTMLDivElement>(null);
  useEffect(() => {
    // Braces matter: newer Chromium (WebView2) returns a Promise from scrollIntoView,
    // and an effect must not return anything but a cleanup function.
    end.current?.scrollIntoView({ block: "nearest" });
  }, [lines.length]);
  if (lines.length === 0) return null;
  return (
    <details className="log" open>
      <summary>Output ({lines.length} lines)</summary>
      <pre>
        {lines.map((l, i) => (
          <div key={i} className={`line ${l.tone}`}>
            {l.tone === "warning" ? "WARNING: " : ""}
            {l.text}
          </div>
        ))}
        <div ref={end} />
      </pre>
    </details>
  );
}

export function FindingsTable({
  findings,
  projectPath,
  showFix = true,
}: {
  findings: Finding[];
  projectPath: string;
  showFix?: boolean;
}) {
  const [openError, setOpenError] = useState<CommandError | null>(null);
  const open = (f: Finding) => {
    setOpenError(null);
    api.openEditor(projectPath, f.file, f.line).catch((e) => setOpenError(e as CommandError));
  };
  return (
    <>
      <ErrorBox error={openError} />
      <table className="table findings">
        <thead>
          <tr>
            <th>Severity</th>
            <th>Category</th>
            <th>Location</th>
            <th>Finding</th>
            <th>Rule</th>
            {showFix && <th>Fix</th>}
            <th />
          </tr>
        </thead>
        <tbody>
          {findings.map((f, i) => (
            <tr key={i} className={openable(f) ? "clickable" : ""} onClick={() => openable(f) && open(f)}>
              <td>
                <span className={`sev sev-${f.severity}`}>{f.severity.toUpperCase()}</span>
              </td>
              <td>{f.category}</td>
              <td className="mono">{location(f)}</td>
              <td>{f.title}</td>
              <td className="mono muted">
                {f.scanner} {f.rule}
              </td>
              {showFix && <td>{f.fix ?? ""}</td>}
              <td>
                {openable(f) && (
                  <button
                    className="small"
                    onClick={(e) => {
                      e.stopPropagation();
                      open(f);
                    }}
                  >
                    Open in VS Code
                  </button>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </>
  );
}
