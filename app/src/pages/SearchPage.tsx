import { useEffect, useState, type FormEvent } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { SubagentTag } from "../components/Subagents.tsx";
import { search, type SearchMatch } from "../data/insights.ts";
import type { Session } from "../data/liveStore.ts";
import { clock } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";

/** How far back a search reaches: it scans every prompt and tool input in the window. */
const WINDOWS = [
  { key: "15m", label: "Past 15 minutes", ms: 15 * 60_000 },
  { key: "1h", label: "Past hour", ms: 60 * 60_000 },
  { key: "6h", label: "Past 6 hours", ms: 6 * 60 * 60_000 },
] as const;
const DEFAULT_WINDOW = WINDOWS[1];

/**
 * Finds a phrase in what users asked and what tools were given: prompts, commands, file paths
 * and patterns. Spiral's scan filters the rows; the newest matches come back.
 */
export function SearchPage() {
  const [params, setParams] = useSearchParams();
  const query = params.get("q") ?? "";
  const reach = WINDOWS.find((w) => w.key === params.get("window")) ?? DEFAULT_WINDOW;
  const [draft, setDraft] = useState(query);
  const [matches, setMatches] = useState<SearchMatch[]>();
  const [sessions, setSessions] = useState<Map<string, Session>>(new Map());
  const [error, setError] = useState<string>();
  const [searching, setSearching] = useState(false);

  const update = (next: { q?: string; window?: string }) => {
    const merged = { q: query, window: reach.key, ...next };
    setParams({ ...(merged.q ? { q: merged.q } : {}), ...(merged.window !== DEFAULT_WINDOW.key ? { window: merged.window } : {}) });
  };

  useEffect(() => {
    setMatches(undefined);
    setError(undefined);
    if (query.trim().length < 2) return;
    const controller = new AbortController();
    setSearching(true);
    search(query, Date.now() - reach.ms, controller.signal)
      .then(
        (found) => {
          setMatches(found.matches);
          setSessions(found.sessions);
        },
        (e: unknown) => !controller.signal.aborted && setError(e instanceof Error ? e.message : String(e)))
      .finally(() => !controller.signal.aborted && setSearching(false));
    return () => controller.abort();
  }, [query, reach]);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    update({ q: draft.trim() });
  };

  return (
    <div className="at-page">
      <header className="at-page-head">
        <h1 className="a-title">Search</h1>
        <p className="app-title-meta">
          Find a phrase in what users asked and what agents ran: prompts, commands, file paths and search patterns. Matches ignore
          case; the newest 60 come back.
        </p>
      </header>

      <form className="app-toolbar" role="search" onSubmit={submit}>
        <label className="app-search at-search">
          <Icon name="search" className="app-icon-sm" />
          <input
            type="search"
            placeholder="git push, migrations, a file name…"
            value={draft}
            onChange={(e) => setDraft(e.target.value)}
            aria-label="Search prompts and tool calls"
          />
        </label>
        <label className="app-select at-filter">
          <span className="sr-only">How far back</span>
          <select className="app-input" value={reach.key} onChange={(e) => update({ window: e.target.value })}>
            {WINDOWS.map((w) => (
              <option key={w.key} value={w.key}>{w.label}</option>
            ))}
          </select>
          <Icon name="expand_more" className="app-icon-sm" />
        </label>
        <button type="submit" className="btn btn-primary btn-app btn-sm" disabled={draft.trim().length < 2}>
          <span className="text-box-cap">Search</span>
        </button>
      </form>

      {searching && (
        <p className="at-note at-loading">
          <span className="app-spinner" aria-hidden="true" />
          Searching the past {reach.label.replace("Past ", "").toLowerCase()}…
        </p>
      )}
      {error && <p className="at-error">The search failed: {error}</p>}
      {matches && !searching && (
        <section className="at-section">
          <p className="at-note">
            {matches.length === 0
              ? `Nothing in the ${reach.label.toLowerCase()} mentions “${query}”.`
              : `${matches.length === 60 ? "The newest 60" : matches.length} ${matches.length === 1 ? "match" : "matches"} for “${query}”.`}
          </p>
          {matches.length > 0 && (
            <ol className="at-list at-matches">
              {matches.map((m, i) => {
                const session = m.sessionId ? sessions.get(m.sessionId) : undefined;
                return (
                  <li key={`${m.sessionId}:${m.at}:${i}`}>
                    <time>{clock(m.at)}</time>
                    <span className="at-event-name">{m.name === "user_prompt" ? "prompt" : m.name}</span>
                    <div className="at-match-body">
                      <p className="at-match-snippet"><Highlight text={m.snippet} query={query} /></p>
                      {m.sessionId && (
                        <Link to={`/sessions/${encodeURIComponent(m.sessionId)}`} className="at-feed-session">
                          {session?.parentId && <SubagentTag session={session} />}
                          {session ? sessionTitle(session) : m.sessionId}
                        </Link>
                      )}
                    </div>
                  </li>
                );
              })}
            </ol>
          )}
        </section>
      )}
    </div>
  );
}

/** `text` with each case-insensitive occurrence of `query` marked. */
function Highlight({ text, query }: { text: string; query: string }) {
  const needle = query.trim().toLowerCase();
  if (!needle) return <>{text}</>;
  const parts: React.ReactNode[] = [];
  const lower = text.toLowerCase();
  let from = 0;
  for (let at = lower.indexOf(needle); at >= 0; at = lower.indexOf(needle, at + needle.length)) {
    parts.push(text.slice(from, at), <mark key={at}>{text.slice(at, at + needle.length)}</mark>);
    from = at + needle.length;
  }
  parts.push(text.slice(from));
  return <>{parts}</>;
}
