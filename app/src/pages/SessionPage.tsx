import { useEffect, useMemo, useRef, useState } from "react";
import { Link, useParams } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { SubagentTag, SubagentTimeline, subagentWork } from "../components/Subagents.tsx";
import { useLive, useNow } from "../data/live.tsx";
import type { Session } from "../data/liveStore.ts";
import { isConversation, loadSessionEvents, subagentOf, type TraceEvent } from "../data/sessionEvents.ts";
import { ago, compact, duration, harnessKey, repoName } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";

type Loaded = { events: TraceEvent[]; through: number | undefined; firstReadMs: number };

export function SessionPage() {
  const { id = "" } = useParams();
  const live = useLive();
  const now = useNow(5_000);
  const session = live.byId.get(id);
  const [loaded, setLoaded] = useState<Loaded>();
  const [error, setError] = useState<string>();
  const [showAll, setShowAll] = useState(false);
  const tailing = useRef(false);
  const known = session !== undefined;

  // The first read finds the session by its ID alone.
  useEffect(() => {
    setLoaded(undefined);
    setError(undefined);
    if (!session) return;
    const controller = new AbortController();
    const started = performance.now();
    loadSessionEvents(id, undefined, controller.signal).then(
      ({ events, through }) => setLoaded({ events: bySeq(events), through, firstReadMs: performance.now() - started }),
      (e: unknown) => !controller.signal.aborted && setError(String(e)),
    );
    return () => controller.abort();
    // Only a different session restarts the read; growth is handled below.
  }, [id, known]);

  // A live session grows: once a fold appends rows of it that the live view has seen, read only
  // the session's rows after the last read.
  const newestRow = live.newestEventRow.get(id);
  useEffect(() => {
    if (!loaded || newestRow === undefined || tailing.current) return;
    if (loaded.through !== undefined && newestRow <= loaded.through) return;
    tailing.current = true;
    loadSessionEvents(id, loaded.through)
      .then(({ events: added, through }) =>
        setLoaded((prev) => prev && { ...prev, events: bySeq(prev.events.concat(added)), through: through ?? prev.through }),
      )
      .catch((e: unknown) => setError(String(e)))
      .finally(() => (tailing.current = false));
  }, [id, newestRow, loaded]);

  const shown = useMemo(() => (loaded ? (showAll ? loaded.events : loaded.events.filter(isConversation)) : []), [loaded, showAll]);
  const parent = session?.parentId ? live.byId.get(session.parentId) : undefined;
  const subagents = live.subagents.get(id) ?? [];
  const origin = useMemo(() => loaded?.events.reduce<number | undefined>((min, e) => (e.at !== undefined && (min === undefined || e.at < min) ? e.at : min), undefined), [loaded]);

  if (!session) {
    return (
      <div className="at-page">
        <header className="at-page-head">
          <Link to="/sessions" className="at-back">← All sessions</Link>
          <p className="at-note">{live.status === "live" ? "This session has not been replayed yet." : "Loading sessions…"}</p>
        </header>
      </div>
    );
  }

  return (
    <div className="at-page">
      <header className="at-page-head">
        <Link to="/sessions" className="at-back">← All sessions</Link>
        <h1 className="a-title at-session-title">{sessionTitle(session)}</h1>
        <dl className="at-facts">
          {session.parentId && (
            <div>
              <dt>Subagent of</dt>
              <dd>
                <Link to={`/sessions/${encodeURIComponent(session.parentId)}`} className="at-parent-link">
                  {parent ? sessionTitle(parent) : "its parent session"}
                </Link>
              </dd>
            </div>
          )}
          {session.parentId && <div><dt>Type</dt><dd><SubagentTag session={session} /></dd></div>}
          <div><dt>Replay</dt><dd title={session.sourceSessionId}>Pass {session.replayPass} of SWE-chat session <span className="at-mono">{shortId(session.sourceSessionId)}</span></dd></div>
          <div><dt>Agent</dt><dd><span className={`at-agent at-harness-${harnessKey(session.harness)}`}><span className="at-swatch" aria-hidden="true" />{session.harness ?? "Unknown"}</span></dd></div>
          {session.repo && <div><dt>Repository</dt><dd className="at-mono">{repoName(session.repo)}</dd></div>}
          {session.model && <div><dt>Model</dt><dd className="at-mono">{session.model}</dd></div>}
          <div><dt>Last activity</dt><dd>{ago(session.lastSeen, now)}</dd></div>
          <div><dt>Duration</dt><dd>{duration(session.lastSeen - session.firstSeen)}</dd></div>
          <div><dt>Events</dt><dd>{compact(session.events)}</dd></div>
          <div><dt>Tool calls</dt><dd>{compact(session.toolCalls)}</dd></div>
        </dl>
      </header>

      {subagents.length > 0 && <SubagentTimeline parent={session} subagents={subagents} />}

      {error && <p className="at-error">Cannot read this session: {error}</p>}
      {!loaded && !error && (
        <p className="at-note at-loading">
          <span className="app-spinner" aria-hidden="true" />
          Reading {compact(session.events)} events…
        </p>
      )}
      {loaded && (
        <section className="at-section">
          <div className="at-transcript-bar">
            <p className="at-note">
              First read: {compact(loaded.events.length)} events in {(loaded.firstReadMs / 1000).toFixed(1)} s, found by
              session ID in <span className="at-mono">observations_live</span>.
            </p>
            <label className="app-check at-check">
              <input type="checkbox" className="sr-only" checked={showAll} onChange={(e) => setShowAll(e.target.checked)} />
              <span className="app-box" aria-hidden="true"><Icon name="done" className="app-icon-sm" /></span>
              Show harness events
            </label>
          </div>
          <ol className="at-list">
            {shown.map((e) => {
              const child = subagentOf(id, e);
              return <TranscriptRow key={e.seq} event={e} origin={origin} subagent={child ? live.byId.get(child) : undefined} />;
            })}
          </ol>
        </section>
      )}
    </div>
  );
}

/**
 * One event of a transcript; a `Task` call also shows the subagent it started, and can list its
 * steps. Prompts and model turns start open, except in a subagent's steps, which list under its
 * `Task` call.
 */
function TranscriptRow({ event, origin, subagent, isNested = false }: {
  event: TraceEvent;
  origin: number | undefined;
  subagent?: Session;
  isNested?: boolean;
}) {
  const body = event.input ?? event.output;
  const kind = event.type === "TOOL" ? "tool" : event.name === "user_prompt" ? "prompt" : event.name === "assistant_response" ? "turn" : "other";
  return (
    <li className={`at-t-row is-${kind}`}>
      <time>{event.at !== undefined && origin !== undefined ? offset(event.at - origin) : ""}</time>
      <span className="at-event-name">{event.type === "TOOL" ? event.name : event.name.replace(/_/g, " ")}</span>
      <div className="at-t-body">
        {body && (
          <details open={!isNested && (kind === "prompt" || kind === "turn")}>
            <summary>
              <Icon name="expand_more" className="app-icon-sm at-disclosure" />
              <span className="at-preview">{preview(body)}</span>
            </summary>
            <pre>{body}</pre>
          </details>
        )}
        {subagent && <SubagentRun session={subagent} origin={origin} />}
      </div>
    </li>
  );
}

/** The subagent a `Task` call started: what it is, a link to it, and its steps on request. */
function SubagentRun({ session, origin }: { session: Session; origin: number | undefined }) {
  const [open, setOpen] = useState(false);
  return (
    <div className="at-subagent-run">
      <p>
        <SubagentTag session={session} />
        <Link to={`/sessions/${encodeURIComponent(session.id)}`}>{sessionTitle(session)}</Link>
        <span className="at-note">{subagentWork(session)}</span>
        <button type="button" className="btn btn-ghost btn-app btn-sm" aria-expanded={open} onClick={() => setOpen(!open)}>
          <span className="text-box-cap">{open ? "Hide its steps" : "Show its steps"}</span>
        </button>
      </p>
      {open && <SubagentSteps session={session} origin={origin} />}
    </div>
  );
}

/** A subagent's prompt and tool calls, read when first shown, timed from the parent's start. */
function SubagentSteps({ session, origin }: { session: Session; origin: number | undefined }) {
  const [events, setEvents] = useState<TraceEvent[]>();
  const [error, setError] = useState<string>();
  useEffect(() => {
    const controller = new AbortController();
    loadSessionEvents(session.id, undefined, controller.signal).then(
      ({ events }) => setEvents(bySeq(events).filter(isConversation)),
      (e: unknown) => !controller.signal.aborted && setError(String(e)),
    );
    return () => controller.abort();
  }, [session.id]);
  if (error) return <p className="at-error">Cannot read this subagent: {error}</p>;
  if (!events) {
    return (
      <p className="at-note at-loading">
        <span className="app-spinner" aria-hidden="true" />
        Reading {compact(session.events)} events…
      </p>
    );
  }
  return (
    <ol className="at-list at-nested">
      {events.map((e) => (
        <TranscriptRow key={e.seq} event={e} origin={origin} isNested />
      ))}
    </ol>
  );
}

/** The first block of the UUID in a SWE-chat session ID; some IDs start with a date. */
function shortId(id: string | undefined): string {
  if (!id) return "unknown";
  return /[0-9a-f]{8}(?=-[0-9a-f]{4}-)/i.exec(id)?.[0] ?? id.slice(0, 8);
}

function bySeq(events: TraceEvent[]): TraceEvent[] {
  return [...events].sort((a, b) => a.seq - b.seq);
}

/** Time since the session's first event, as `+m:ss` or `+h:mm:ss`. */
function offset(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = String(s % 60).padStart(2, "0");
  return h ? `+${h}:${String(m).padStart(2, "0")}:${sec}` : `+${m}:${sec}`;
}

function preview(body: string): string {
  const line = body.replace(/\s+/g, " ").trim();
  return line.length > 160 ? `${line.slice(0, 159)}…` : line;
}
