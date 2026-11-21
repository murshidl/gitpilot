import { useCallback, useEffect, useState } from "react";
import { api } from "../api";
import { CancelButton, ErrorBox, Log, Steps, useOperation } from "../components";
import type { CommandError, UntrackOutcome, UntrackPlan, UntrackSuggestion } from "../types";

const HISTORY_GUIDE =
  "https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/removing-sensitive-data-from-a-repository";

/**
 * Stop tracking: pick tracked files/folders -> preview (.gitignore diff, file count,
 * history warning) -> commit through the gates (confirmed in the modal). Files stay on disk.
 */
export default function StopTracking({
  path,
  active,
  preset,
  onDone,
}: {
  path: string;
  active: boolean;
  preset?: string[];
  onDone?: (out: UntrackOutcome) => void;
}) {
  const [suggestions, setSuggestions] = useState<UntrackSuggestion[]>([]);
  const [query, setQuery] = useState("");
  const [matches, setMatches] = useState<string[]>([]);
  const [items, setItems] = useState<string[]>(preset ?? []);
  const [plan, setPlan] = useState<UntrackPlan | null>(null);
  const [message, setMessage] = useState("Stop tracking files that do not belong in Git");
  const [error, setError] = useState<CommandError | null>(null);
  const [done, setDone] = useState<UntrackOutcome | null>(null);
  const op = useOperation();

  const load = useCallback(() => {
    api
      .untrackSuggestions(path)
      .then(setSuggestions)
      .catch(() => setSuggestions([]));
  }, [path]);
  useEffect(() => {
    if (active) load();
  }, [active, load]);
  useEffect(() => {
    if (preset) setItems(preset);
  }, [preset?.join("|")]);

  useEffect(() => {
    if (!active || query.trim().length < 2) {
      setMatches([]);
      return;
    }
    const t = setTimeout(() => {
      api
        .untrackSearch(path, query)
        .then(setMatches)
        .catch(() => setMatches([]));
    }, 250);
    return () => clearTimeout(t);
  }, [query, path, active]);

  // Preview whenever the selection changes.
  useEffect(() => {
    setPlan(null);
    setError(null);
    if (items.length === 0) return;
    api
      .untrackPlan(path, items)
      .then(setPlan)
      .catch((e) => setError(e as CommandError));
  }, [items.join("|"), path]);

  const add = (item: string) => {
    const clean = item.replace(/\/$/, "");
    setDone(null);
    setItems((cur) => (cur.includes(clean) ? cur : [...cur, clean]));
  };
  const remove = (item: string) => setItems((cur) => cur.filter((x) => x !== item));

  const apply = async () => {
    const out = await op.run<UntrackOutcome>((on, id) => api.untrack(path, items, message, on, id));
    if (out) {
      setDone(out);
      setItems([]);
      setQuery("");
      load();
      onDone?.(out);
    }
  };

  return (
    <div className="card" data-testid="stop-tracking">
      <h3>Stop tracking</h3>
      <p className="muted small-text">
        Remove files or folders from Git (they stay on this PC) and add .gitignore rules, e.g. an accidentally committed
        .env or node_modules/. Committed through the secret gate after you confirm; push it with Sync afterwards.
      </p>
      {suggestions.length > 0 && (
        <div className="chips" data-testid="untrack-suggestions">
          {suggestions.map((s) => (
            <button key={s.path} className={`small ${s.kind === "build_output" ? "" : "danger"}`} onClick={() => add(s.path)}>
              + {s.path} <span className="muted">({s.kind === "build_output" ? `${s.files} files` : s.kind})</span>
            </button>
          ))}
        </div>
      )}
      <label className="field">
        Find a tracked file or folder
        <input value={query} placeholder="e.g. .env, dist, secret" onChange={(e) => setQuery(e.target.value)} />
      </label>
      {matches.length > 0 && (
        <ul className="plain mono small-text picker">
          {matches.map((m) => (
            <li key={m}>
              <button className="link" onClick={() => add(m)}>
                + {m}
              </button>
            </li>
          ))}
        </ul>
      )}
      {items.length > 0 && (
        <div className="chips" data-testid="untrack-selected">
          {items.map((i) => (
            <span key={i} className="chip mono">
              {i}{" "}
              <button className="link" onClick={() => remove(i)} title="Remove from the selection">
                ✕
              </button>
            </span>
          ))}
        </div>
      )}
      <ErrorBox error={error} />
      {plan && (
        <div data-testid="untrack-plan">
          <p className="small-text">
            {plan.file_count} tracked file(s) leave Git; they stay on disk.
            {plan.rules.length === 0 && " Already ignored by .gitignore: only the untracking is committed."}
          </p>
          {plan.gitignore_diff && <pre className="diff">{plan.gitignore_diff}</pre>}
          {plan.on_github && (
            <div className="banner warn small-text" data-testid="untrack-history">
              Already in GitHub's history: this stops tracking from now on, it does not remove old commits.
              {plan.sensitive.length > 0 && <strong> Rotate the secrets in {plan.sensitive.join(", ")} now.</strong>} Cleaning
              history is a manual step; GitPilot never rewrites history.
              <div className="actions">
                <button className="small" onClick={() => api.openUrl(HISTORY_GUIDE).catch((e) => setError(e as CommandError))}>
                  GitHub guide: remove sensitive data
                </button>
              </div>
            </div>
          )}
          <label className="field">
            Commit message
            <input value={message} maxLength={5000} onChange={(e) => setMessage(e.target.value)} />
          </label>
          <div className="actions">
            <button className="primary" disabled={op.running || !message.trim()} onClick={apply}>
              Stop tracking and commit
            </button>
            <CancelButton op={op} />
          </div>
        </div>
      )}
      <Steps steps={op.steps} />
      <ErrorBox error={op.error} />
      {op.unstaged && <div className="banner warn">Nothing was committed; Git and .gitignore are as before.</div>}
      {done && (
        <div className="banner ok" data-testid="untrack-done">
          Committed {done.commit}: {done.file_count} file(s) no longer tracked
          {done.rules.length ? `, .gitignore + ${done.rules.join(" ")}` : ""}. Use Sync to push it.
        </div>
      )}
      <Log lines={op.log} />
    </div>
  );
}
