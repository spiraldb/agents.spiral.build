import { Fragment, useMemo, useState } from "react";
import { useNavigate } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { SubagentTag } from "../components/Subagents.tsx";
import { useLive, useNow } from "../data/live.tsx";
import type { Session } from "../data/liveStore.ts";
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
  const [opened, setOpened] = useState<ReadonlySet<string>>(new Set());
  const open = (id: string) => navigate(`/sessions/${encodeURIComponent(id)}`);
  const toggle = (id: string) =>
    setOpened((ids) => {
      const next = new Set(ids);
      if (!next.delete(id)) next.add(id);
      return next;
    });

  // Subagents list under the session that started them. A search that matches a subagent shows
  // its parent, opened.
  const matching = useMemo(() => {
    const q = query.trim().toLowerCase();
    const matches = (s: Session) => [sessionTitle(s), s.repo, s.model, s.id, s.agentType].some((v) => v?.toLowerCase().includes(q));
    const rows: { session: Session; subagents: readonly Session[]; isOpen: boolean }[] = [];
    for (const s of live.sessions) {
      if (s.parentId || (harness !== "all" && s.harness !== harness)) continue;
      const subagents = live.subagents.get(s.id) ?? [];
      const subagentMatches = q !== "" && subagents.some(matches);
      if (q && !matches(s) && !subagentMatches) continue;
      rows.push({ session: s, subagents, isOpen: subagentMatches || opened.has(s.id) });
    }
    return rows;
  }, [live.sessions, live.subagents, query, harness, opened]);
  const subagentCount = live.sessions.length - live.sessions.filter((s) => !s.parentId).length;

  return (
    <div className="at-page">
      <header className="at-page-head">
        <h1 className="a-title">Sessions</h1>
        <p className="app-title-meta">
          {compact(live.sessions.length - subagentCount)} sessions so far, newest activity first, with {compact(subagentCount)}{" "}
          subagents listed under the sessions that started them. A session's replay number says which pass of SWE-chat started
          it. Each pass repeats every session under a new ID.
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
            {matching.slice(0, PAGE).map(({ session: s, subagents, isOpen }) => (
              <Fragment key={s.id}>
                <tr tabIndex={0} onClick={() => open(s.id)} onKeyDown={(e) => e.key === "Enter" && open(s.id)}>
                  <td className="is-name">
                    <div className="at-title-line">
                      {subagents.length > 0 ? (
                        <button
                          type="button"
                          className="at-subagent-toggle"
                          aria-expanded={isOpen}
                          aria-label={`${isOpen ? "Hide" : "Show"} ${subagents.length === 1 ? "its subagent" : `its ${subagents.length} subagents`}`}
                          title={subagents.length === 1 ? "1 subagent" : `${subagents.length} subagents`}
                          onClick={(e) => {
                            e.stopPropagation();
                            toggle(s.id);
                          }}
                          onKeyDown={(e) => e.stopPropagation()}
                        >
                          <Icon name="expand_more" className="app-icon-sm" />
                          {subagents.length}
                        </button>
                      ) : (
                        <span className="at-subagent-toggle is-empty" aria-hidden="true" />
                      )}
                      <span className="at-title-text">{sessionTitle(s)}</span>
                      <span className="app-count">replay {s.replayPass}</span>
                    </div>
                  </td>
                  <SessionCells session={s} now={now} />
                </tr>
                {isOpen &&
                  subagents.map((child) => (
                    <tr key={child.id} className="at-subagent-row" tabIndex={0} onClick={() => open(child.id)}
                      onKeyDown={(e) => e.key === "Enter" && open(child.id)}>
                      <td className="is-name">
                        <div className="at-title-line">
                          <SubagentTag session={child} />
                          <span className="at-title-text">{sessionTitle(child)}</span>
                        </div>
                      </td>
                      <SessionCells session={child} now={now} />
                    </tr>
                  ))}
              </Fragment>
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

/** Every cell of a session's row after its title. */
function SessionCells({ session: s, now }: { session: Session; now: number }) {
  return (
    <>
      <td><span className={`at-agent at-harness-${harnessKey(s.harness)}`}><span className="at-swatch" aria-hidden="true" />{s.harness ?? "Unknown"}</span></td>
      <td className="is-mono at-repo"><Value text={repoName(s.repo)} /></td>
      <td className="is-num is-muted">{ago(s.lastSeen, now)}</td>
      <td className="is-num">{duration(s.lastSeen - s.firstSeen)}</td>
      <td className="is-num">{compact(s.events)}</td>
      <td className="is-num">{compact(s.toolCalls)}</td>
      <td className="is-num">{compact(s.llmTurns)}</td>
      <td className="is-num"><Value text={s.tokensIn + s.tokensOut ? compact(s.tokensIn + s.tokensOut) : undefined} /></td>
    </>
  );
}

/** A cell's value, or the design system's em dash for an empty one. */
function Value({ text }: { text: string | undefined }) {
  return text ? <>{text}</> : <span className="at-empty">—</span>;
}
