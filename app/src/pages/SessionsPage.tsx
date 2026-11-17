import { useMemo, useState } from "react";
import { useNavigate } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { useLive, useNow } from "../data/live.tsx";
import { ago, compact, duration, harnessKey, repoName } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";

const PAGE = 300;
const COLUMNS = 9;
type Harness = "all" | "Claude Code" | "Codex";

export function SessionsPage() {
  const live = useLive();
  const now = useNow(5_000);
  const navigate = useNavigate();
  const [query, setQuery] = useState("");
  const [harness, setHarness] = useState<Harness>("all");

  const matching = useMemo(() => {
    const q = query.trim().toLowerCase();
    return live.sessions.filter((s) => {
      if (harness !== "all" && s.harness !== harness) return false;
      if (!q) return true;
      return [sessionTitle(s), s.repo, s.model, s.id].some((v) => v?.toLowerCase().includes(q));
    });
  }, [live.sessions, query, harness]);

  return (
    <div className="at-page">
      <header className="at-page-head">
        <h1 className="a-title">Sessions</h1>
        <p className="app-title-meta">
          {compact(live.sessions.length)} sessions so far, newest activity first. A session's replay number says which pass of
          SWE-chat started it. Each pass repeats every session under a new ID.
        </p>
      </header>

      <div className="app-toolbar">
        <label className="app-search at-search">
          <Icon name="search" className="app-icon-sm" />
          <input
            type="search"
            placeholder="Search titles, repositories, models"
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            aria-label="Search sessions"
          />
        </label>
        <div className="at-pills" role="radiogroup" aria-label="Agent">
          {(["all", "Claude Code", "Codex"] as const).map((h) => (
            <button
              key={h}
              type="button"
              role="radio"
              aria-checked={harness === h}
              className={`pill pill-sm${harness === h ? " pill--active" : ""}`}
              onClick={() => setHarness(h)}
            >
              <span className="text-box-cap">{h === "all" ? "All agents" : h}</span>
            </button>
          ))}
        </div>
      </div>

      <div className="at-table-scroll">
        <table className="app-table at-sessions">
          <thead>
            <tr>
              <th>Session</th>
              <th>Agent</th>
              <th>Repository</th>
              <th className="is-num">Last activity</th>
              <th className="is-num">Duration</th>
              <th className="is-num">Events</th>
              <th className="is-num">Tool calls</th>
              <th className="is-num">Turns</th>
              <th className="is-num">Tokens</th>
            </tr>
          </thead>
          <tbody>
            {matching.slice(0, PAGE).map((s) => (
              <tr key={s.id} tabIndex={0} onClick={() => navigate(`/sessions/${encodeURIComponent(s.id)}`)}
                onKeyDown={(e) => e.key === "Enter" && navigate(`/sessions/${encodeURIComponent(s.id)}`)}>
                <td className="is-name">
                  <div className="at-title-line">
                    <span className="at-title-text">{sessionTitle(s)}</span>
                    <span className="app-count">replay {s.replayPass}</span>
                    {s.parentId && <span className="app-count">subagent</span>}
                  </div>
                </td>
                <td><span className={`at-agent at-harness-${harnessKey(s.harness)}`}><span className="at-swatch" aria-hidden="true" />{s.harness ?? "Unknown"}</span></td>
                <td className="is-mono at-repo"><Value text={repoName(s.repo)} /></td>
                <td className="is-num is-muted">{ago(s.lastSeen, now)}</td>
                <td className="is-num">{duration(s.lastSeen - s.firstSeen)}</td>
                <td className="is-num">{compact(s.events)}</td>
                <td className="is-num">{compact(s.toolCalls)}</td>
                <td className="is-num">{compact(s.llmTurns)}</td>
                <td className="is-num"><Value text={s.tokensIn + s.tokensOut ? compact(s.tokensIn + s.tokensOut) : undefined} /></td>
              </tr>
            ))}
            {matching.length === 0 && live.status === "live" && (
              <tr>
                <td className="app-table-empty" colSpan={COLUMNS}>
                  <strong>No session matches.</strong>
                  Clear the search or pick another agent.
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
      {matching.length > PAGE && <p className="app-table-foot">Showing {PAGE} of {compact(matching.length)}. Search to narrow the list.</p>}
    </div>
  );
}

/** A cell's value, or the design system's em dash for an empty one. */
function Value({ text }: { text: string | undefined }) {
  return text ? <>{text}</> : <span className="at-empty">—</span>;
}
