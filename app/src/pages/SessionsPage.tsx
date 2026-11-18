import { Fragment, useMemo, useState } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { SuccessScore } from "../components/Outcome.tsx";
import { SubagentTag } from "../components/Subagents.tsx";
import { useLive, useNow } from "../data/live.tsx";
import type { Session } from "../data/liveStore.ts";
import { ago, compact, duration, harnessKey, modelName, repoName } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";

const PAGE = 300;
const COLUMNS = 11;
/** The most values a filter offers, most sessions first. */
const MAX_OPTIONS = 100;
/** The agent a session ran in, as the agent filter names it. */
const agentOf = (s: Session) => s.harness ?? "Unknown";

/** Filters that pick one value of a session's field; each keeps its value in the URL as `param`. */
const FACETS = [
  { param: "repo", all: "All repositories", label: "Repository", value: (s: Session) => repoName(s.repo) },
  { param: "user", all: "All users", label: "User", value: (s: Session) => s.user },
  { param: "model", all: "All models", label: "Model", value: (s: Session) => modelName(s.model) },
  { param: "persona", all: "All personas", label: "User persona", value: (s: Session) => s.outcome?.persona },
] as const;

/** What a session came to, as the outcome filter offers it. */
const OUTCOMES: readonly { key: string; label: string; test: (s: Session) => boolean }[] = [
  { key: "", label: "Any outcome", test: () => true },
  { key: "working", label: "Still working", test: (s) => !s.outcome },
  { key: "ended", label: "Ended", test: (s) => s.outcome !== undefined },
  { key: "high", label: "Success 80 or more", test: (s) => (s.outcome?.success ?? -1) >= 80 },
  { key: "low", label: "Success under 50", test: (s) => s.outcome?.success !== undefined && s.outcome.success < 50 },
];

/** A filter's values among `sessions`, most sessions first. */
function optionsOf(sessions: readonly Session[], value: (s: Session) => string | undefined): string[] {
  const counts = new Map<string, number>();
  for (const s of sessions) {
    const v = value(s);
    if (v) counts.set(v, (counts.get(v) ?? 0) + 1);
  }
  return [...counts].sort((a, b) => b[1] - a[1]).slice(0, MAX_OPTIONS).map(([v]) => v);
}

export function SessionsPage() {
  const live = useLive();
  const now = useNow(5_000);
  const navigate = useNavigate();
  // Filters live in the URL, so a filtered list can be shared and survives a reload.
  const [params, setParams] = useSearchParams();
  const param = (name: string) => params.get(name) ?? "";
  const setParam = (name: string, value: string) =>
    setParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (value) next.set(name, value);
        else next.delete(name);
        return next;
      },
      { replace: true },
    );
  const query = param("q");
  const agent = param("agent");
  const outcome = OUTCOMES.find((o) => o.key === param("outcome")) ?? OUTCOMES[0];
  const withSubagents = param("subagents") === "1";
  const filtering = [...params.keys()].some((name) => name !== "q");

  const [opened, setOpened] = useState<ReadonlySet<string>>(new Set());
  const open = (id: string) => navigate(`/sessions/${encodeURIComponent(id)}`);
  const toggle = (id: string) =>
    setOpened((ids) => {
      const next = new Set(ids);
      if (!next.delete(id)) next.add(id);
      return next;
    });

  const roots = useMemo(() => live.sessions.filter((s) => !s.parentId), [live.sessions]);
  const agents = useMemo(() => optionsOf(roots, agentOf), [roots]);
  const facets = useMemo(() => FACETS.map((facet) => ({ ...facet, options: optionsOf(roots, facet.value) })), [roots]);

  // Subagents list under the session that started them. A search that matches a subagent shows
  // its parent, opened.
  const matching = useMemo(() => {
    const q = query.trim().toLowerCase();
    const matches = (s: Session) => [sessionTitle(s), s.repo, s.model, s.id, s.agentType, s.user].some((v) => v?.toLowerCase().includes(q));
    const chosen = FACETS.map((facet) => [facet.value, params.get(facet.param)] as const).filter(([, v]) => v);
    const rows: { session: Session; subagents: readonly Session[]; isOpen: boolean }[] = [];
    for (const s of roots) {
      if (agent && agentOf(s) !== agent) continue;
      if (!chosen.every(([value, wanted]) => value(s) === wanted) || !outcome.test(s)) continue;
      const subagents = live.subagents.get(s.id) ?? [];
      if (withSubagents && subagents.length === 0) continue;
      const subagentMatches = q !== "" && subagents.some(matches);
      if (q && !matches(s) && !subagentMatches) continue;
      rows.push({ session: s, subagents, isOpen: subagentMatches || opened.has(s.id) });
    }
    return rows;
  }, [roots, live.subagents, query, agent, params, outcome, withSubagents, opened]);
  const subagentCount = live.sessions.length - roots.length;

  return (
    <div className="at-page">
      <header className="at-page-head">
        <h1 className="a-title">Sessions</h1>
        <p className="app-title-meta">
          {compact(roots.length)} sessions so far, newest activity first, with {compact(subagentCount)} subagents listed under the
          sessions that started them. A session's replay number says which pass of SWE-chat started it. Each pass repeats every
          session under a new ID.
        </p>
      </header>

      <div className="at-filters">
        <div className="app-toolbar">
          <label className="app-search at-search">
            <Icon name="search" className="app-icon-sm" />
            <input
              type="search"
              placeholder="Search titles, repositories, users, models, subagent types"
              value={query}
              onChange={(e) => setParam("q", e.target.value)}
              aria-label="Search sessions"
            />
          </label>
          <div className="at-pills" role="radiogroup" aria-label="Agent">
            {["", ...agents].map((h) => (
              <button
                key={h}
                type="button"
                role="radio"
                aria-checked={agent === h}
                className={`pill pill-sm${agent === h ? " pill--active" : ""}`}
                onClick={() => setParam("agent", h)}
              >
                <span className="text-box-cap">{h || "All agents"}</span>
              </button>
            ))}
          </div>
        </div>
        <div className="at-filter-row" role="group" aria-label="Filters">
          {facets.map((facet) => (
            <label key={facet.param} className="app-select at-filter">
              <span className="sr-only">{facet.label}</span>
              <select className="app-input" value={param(facet.param)} onChange={(e) => setParam(facet.param, e.target.value)}>
                <option value="">{facet.all}</option>
                {facet.options.map((option) => (
                  <option key={option} value={option}>{option}</option>
                ))}
              </select>
              <Icon name="expand_more" className="app-icon-sm" />
            </label>
          ))}
          <label className="app-select at-filter">
            <span className="sr-only">Outcome</span>
            <select className="app-input" value={outcome.key} onChange={(e) => setParam("outcome", e.target.value)}>
              {OUTCOMES.map((o) => (
                <option key={o.key} value={o.key}>{o.label}</option>
              ))}
            </select>
            <Icon name="expand_more" className="app-icon-sm" />
          </label>
          <label className="app-check at-check">
            <input type="checkbox" className="sr-only" checked={withSubagents} onChange={(e) => setParam("subagents", e.target.checked ? "1" : "")} />
            <span className="app-box" aria-hidden="true"><Icon name="done" className="app-icon-sm" /></span>
            Uses subagents
          </label>
          {filtering && (
            <button
              type="button"
              className="btn btn-ghost btn-app btn-sm"
              onClick={() => setParams(query ? { q: query } : {}, { replace: true })}
            >
              <span className="text-box-cap">Clear filters</span>
            </button>
          )}
          <p className="at-note at-filter-count">{matching.length === roots.length ? "" : `${compact(matching.length)} of ${compact(roots.length)} sessions`}</p>
        </div>
      </div>

      <div className="at-table-scroll">
        <table className="app-table at-sessions">
          <thead>
            <tr>
              <th>Session</th>
              <th>Agent</th>
              <th>Model</th>
              <th>Repository</th>
              <th className="is-num" title="SWE-chat's success score, once the session has ended">Success</th>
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
                  Clear the search or the filters.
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
      <td className="is-mono" title={s.model}><Value text={modelName(s.model)} /></td>
      <td className="is-mono at-repo"><Value text={repoName(s.repo)} /></td>
      <td className="is-num">{s.outcome?.success !== undefined ? <SuccessScore score={s.outcome.success} /> : <span className="at-empty">—</span>}</td>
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
