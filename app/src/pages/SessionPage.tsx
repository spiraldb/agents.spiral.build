import { useEffect, useMemo, useRef, useState } from "react";
import { Link, useParams } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { TABLES } from "../config.ts";
import { useLive, useNow } from "../data/live.tsx";
import { isConversation, loadSessionEvents, type TraceEvent } from "../data/sessionEvents.ts";
import { ago, compact, duration, harnessKey, repoName } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { useConnectionValue } from "../spiral/connection.tsx";

type Loaded = { events: TraceEvent[]; through: bigint | undefined; firstReadMs: number };

export function SessionPage() {
  const { id = "" } = useParams();
  const live = useLive();
  const now = useNow(5_000);
  const { client } = useConnectionValue();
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
    if (!client || !session) return;
    const controller = new AbortController();
    const started = performance.now();
    loadSessionEvents(client, id, undefined, controller.signal).then(
      ({ events, through }) => setLoaded({ events: bySeq(events), through, firstReadMs: performance.now() - started }),
      (e: unknown) => !controller.signal.aborted && setError(String(e)),
    );
    return () => controller.abort();
    // Only a different session restarts the read; growth is handled below.
  }, [client, id, known]);

  // A live session grows: once a fold appends rows of it that the live view has seen, read only
  // the session's rows after the last read.
  const newestRow = live.newestEventRow.get(id);
  useEffect(() => {
    if (!client || !loaded || newestRow === undefined || tailing.current) return;
    if (loaded.through !== undefined && newestRow <= loaded.through) return;
    tailing.current = true;
    loadSessionEvents(client, id, loaded.through)
      .then(({ events: added, through }) =>
        setLoaded((prev) => prev && { ...prev, events: bySeq(prev.events.concat(added)), through: through ?? prev.through }),
      )
      .catch((e: unknown) => setError(String(e)))
      .finally(() => (tailing.current = false));
  }, [client, id, newestRow, loaded]);

  const shown = useMemo(() => (loaded ? (showAll ? loaded.events : loaded.events.filter(isConversation)) : []), [loaded, showAll]);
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
              session ID in <span className="at-mono">{TABLES.observations}</span>.
            </p>
            <label className="app-check at-check">
              <input type="checkbox" className="sr-only" checked={showAll} onChange={(e) => setShowAll(e.target.checked)} />
              <span className="app-box" aria-hidden="true"><Icon name="done" className="app-icon-sm" /></span>
              Show harness events
            </label>
          </div>
          <ol className="at-list">
            {shown.map((e) => (
              <TranscriptRow key={e.seq} event={e} origin={origin} />
            ))}
          </ol>
        </section>
      )}
    </div>
  );
}

function TranscriptRow({ event, origin }: { event: TraceEvent; origin: number | undefined }) {
  const body = event.input ?? event.output;
  const kind = event.type === "TOOL" ? "tool" : event.name === "user_prompt" ? "prompt" : event.name === "assistant_response" ? "turn" : "other";
  return (
    <li className={`at-t-row is-${kind}`}>
      <time>{event.at !== undefined && origin !== undefined ? offset(event.at - origin) : ""}</time>
      <span className="at-event-name">{event.type === "TOOL" ? event.name : event.name.replace(/_/g, " ")}</span>
      {body && (
        <details open={kind === "prompt" || kind === "turn"}>
          <summary>
            <Icon name="expand_more" className="app-icon-sm at-disclosure" />
            <span className="at-preview">{preview(body)}</span>
          </summary>
          <pre>{body}</pre>
        </details>
      )}
    </li>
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
