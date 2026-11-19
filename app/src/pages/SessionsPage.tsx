import { Fragment, useEffect, useState } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { SuccessScore } from "../components/Outcome.tsx";
import { SubagentTag } from "../components/Subagents.tsx";
import { RANGES } from "../components/TimeControls.tsx";
import { useNow } from "../data/live.tsx";
import { fromWire, type Session, type WireSession } from "../data/liveStore.ts";
import { pollLoop } from "../data/poll.ts";
import { ago, compact, duration, harnessKey, modelName, repoName } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { api } from "../spiral/session.ts";

const COLUMNS = 11;
/** How often the list reads again while it is open. */
const REFRESH_MS = 10_000;
/** How long the search waits for typing to pause before it reads. */
const TYPING_MS = 300;
/** The windows the list covers; an hour unless the URL asks for another. */
const WINDOWS = RANGES;
const DEFAULT_WINDOW = WINDOWS[WINDOWS.length - 1];

/** Filters that pick one value of a session's field; each keeps its value in the URL as `param`. */
const FACETS = [
  { param: "repo", all: "All repositories", label: "Repository", show: repoName },
  { param: "user", all: "All users", label: "User", show: (v: string) => v },
  { param: "model", all: "All models", label: "Model", show: modelName },
  { param: "persona", all: "All personas", label: "User persona", show: (v: string) => v },
] as const;

/** What a session came to, as the outcome filter offers it. */
const OUTCOMES = [
  { key: "", label: "Any outcome" },
  { key: "working", label: "Still working" },
  { key: "ended", label: "Ended" },
  { key: "high", label: "Success 80 or more" },
  { key: "low", label: "Success under 50" },
] as const;

/** What `/api/sessions` returns: one page of the matching sessions, and each filter's values. */
interface SessionList {
  sessions: number;
  subagents: number;
  matching: number;
  offset: number;
  page: number;
  rows: { session: WireSession; subagents: WireSession[]; isOpen: boolean }[];
  /** Each filter's values among the window's sessions, as `[value, sessions]`, most first. */
  facets: Record<string, [string, number][]>;
}

type Row = { session: Session; subagents: Session[]; isOpen: boolean };

export function SessionsPage() {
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
        if (name !== "offset") next.delete("offset");
        return next;
      },
      { replace: true },
    );
  const query = param("q");
  const agent = param("agent");
  const outcome = param("outcome");
  const withSubagents = param("subagents") === "1";
  const reach = WINDOWS.find((w) => w.key === param("window")) ?? DEFAULT_WINDOW;
  const filtering = [...params.keys()].some((name) => !["q", "window", "offset"].includes(name));

  const [list, setList] = useState<{ rows: Row[]; body: SessionList }>();
  const [error, setError] = useState<string>();
  const [opened, setOpened] = useState<ReadonlySet<string>>(new Set());
  const open = (id: string) => navigate(`/sessions/${encodeURIComponent(id)}`);
  const toggle = (id: string) =>
    setOpened((ids) => {
      const next = new Set(ids);
      if (!next.delete(id)) next.add(id);
      return next;
    });

  // The server filters, sorts and pages the window's sessions; the list reads its page again
  // every REFRESH_MS, and at once, after typing pauses, when a filter changes.
  const request = new URLSearchParams(params);
  request.delete("window");
  const requestKey = `${request}|${reach.ms}`;
  useEffect(() => {
    let cancelled = false;
    let stop: (() => void) | undefined;
    const timer = setTimeout(() => {
      stop = pollLoop(
        async () => {
          const search = new URLSearchParams(requestKey.split("|")[0]);
          search.set("since_ms", String(Date.now() - reach.ms));
          try {
            const body = await api<SessionList>(`/api/sessions?${search}`);
            if (cancelled) return;
            setError(undefined);
            setList({
              body,
              rows: body.rows.map((r) => ({ session: fromWire(r.session), subagents: r.subagents.map(fromWire), isOpen: r.isOpen })),
            });
          } catch (e) {
            if (!cancelled) setError(e instanceof Error ? e.message : String(e));
            throw e;
          }
        },
        { minIntervalMs: REFRESH_MS },
      );
    }, TYPING_MS);
    return () => {
      cancelled = true;
      clearTimeout(timer);
      stop?.();
    };
  }, [requestKey]); // eslint-disable-line react-hooks/exhaustive-deps

  const body = list?.body;
  const rows = list?.rows ?? [];
  const agents = body?.facets.agent ?? [];
  const shownTo = body ? Math.min(body.matching, body.offset + body.rows.length) : 0;

  return (
    <div className="at-page">
      <header className="at-page-head">
        <h1 className="a-title">Sessions</h1>
        <p className="app-title-meta">
          {body
            ? `${compact(body.sessions)} sessions active in the past ${reach.span}, newest activity first, with ${compact(body.subagents)} subagents listed under the sessions that started them. Each replays a recorded SWE-chat session under a new ID.`
            : `Reading the sessions of the past ${reach.span}…`}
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
            {["", ...agents.map(([value]) => value)].map((h) => (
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
          <label className="app-select at-filter">
            <span className="sr-only">Window</span>
            <select className="app-input" value={reach.key} onChange={(e) => setParam("window", e.target.value === DEFAULT_WINDOW.key ? "" : e.target.value)}>
              {WINDOWS.map((w) => (
                <option key={w.key} value={w.key}>{w.label}</option>
              ))}
            </select>
            <Icon name="expand_more" className="app-icon-sm" />
          </label>
          {FACETS.map((facet) => (
            <label key={facet.param} className="app-select at-filter">
              <span className="sr-only">{facet.label}</span>
              <select className="app-input" value={param(facet.param)} onChange={(e) => setParam(facet.param, e.target.value)}>
                <option value="">{facet.all}</option>
                {(body?.facets[facet.param] ?? []).map(([value, count]) => (
                  <option key={value} value={value}>{`${facet.show(value) ?? value} (${compact(count)})`}</option>
                ))}
              </select>
              <Icon name="expand_more" className="app-icon-sm" />
            </label>
          ))}
          <label className="app-select at-filter">
            <span className="sr-only">Outcome</span>
            <select className="app-input" value={outcome} onChange={(e) => setParam("outcome", e.target.value)}>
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
          <p className="at-note at-filter-count">
            {body && body.matching !== body.sessions ? `${compact(body.matching)} of ${compact(body.sessions)} sessions` : ""}
          </p>
        </div>
      </div>
      {error && <p className="at-error">Reading the sessions failed: {error}</p>}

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
            {rows.map(({ session: s, subagents, isOpen: matched }) => {
              const isOpen = matched || opened.has(s.id);
              return (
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
              );
            })}
            {body && body.matching === 0 && (
              <tr>
                <td className="app-table-empty" colSpan={COLUMNS}>
                  <strong>No session matches.</strong>
                  Clear the search or the filters, or widen the window.
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
      {body && body.matching > body.page && (
        <div className="app-table-foot at-pager">
          <span>
            Showing {compact(body.offset + 1)} to {compact(shownTo)} of {compact(body.matching)}
          </span>
          <button
            type="button"
            className="btn btn-ghost btn-app btn-sm"
            disabled={body.offset === 0}
            onClick={() => setParam("offset", String(Math.max(0, body.offset - body.page)))}
          >
            <span className="text-box-cap">Newer</span>
          </button>
          <button
            type="button"
            className="btn btn-ghost btn-app btn-sm"
            disabled={shownTo >= body.matching}
            onClick={() => setParam("offset", String(body.offset + body.page))}
          >
            <span className="text-box-cap">Older</span>
          </button>
        </div>
      )}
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
