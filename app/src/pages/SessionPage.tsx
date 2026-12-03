import { Icon, Page, Section } from "@spiraldb/appkit";
import { Button, Checkbox, IconButton, NativeSelect, Slider, Spinner } from "@spiraldb/react/controls";
import { useEffect, useMemo, useRef, useState, type ReactNode, type Ref } from "react";
import { Link, useNavigate, useParams } from "react-router-dom";

import { Fact, Facts } from "../components/Facts.tsx";
import { SubagentTag, SubagentTimeline, subagentWork } from "../components/Subagents.tsx";
import { useLive, useNow } from "../data/live.tsx";
import { fromWire, type Session, type WireSession } from "../data/liveStore.ts";
import { pollLoop } from "../data/poll.ts";
import {
  isConversation,
  isFailure,
  markerText,
  loadSessionEvents,
  steps,
  subagentOf,
  type SessionOutcome,
  type Step,
  type TraceEvent,
} from "../data/sessionEvents.ts";
import { OutcomeCard } from "../components/Outcome.tsx";
import { similarSessions, type SimilarSession } from "../data/insights.ts";
import { agentName, ago, compact, duration, harnessKey, repoName } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { api } from "../spiral/session.ts";
import { projectApi } from "../data/projects.ts";
import { isDemoProject } from "../data/projects.ts";

/** How often an open session reads the rows it gained. */
const TAIL_MS = 3_000;
/** How often an open session reads its summary again. */
const SUMMARY_MS = 5_000;

type Summary = { session?: Session; parent?: Session; subagents: Session[] };

/** A session, its parent and its subagents, as the rollups add them up, read every SUMMARY_MS. */
function useSummary(id: string): Summary | undefined {
  const [summary, setSummary] = useState<Summary>();
  useEffect(() => {
    setSummary(undefined);
    let cancelled = false;
    const stop = pollLoop(
      async () => {
        const got = await api<{ session: WireSession | null; parent: WireSession | null; subagents: WireSession[] }>(
    projectApi(`/sessions/${encodeURIComponent(id)}/summary`),
        );
        if (cancelled) return;
        setSummary({
          session: got.session ? fromWire(got.session) : undefined,
          parent: got.parent ? fromWire(got.parent) : undefined,
          subagents: got.subagents.map(fromWire),
        });
      },
      { minIntervalMs: SUMMARY_MS },
    );
    return () => {
      cancelled = true;
      stop();
    };
  }, [id]);
  return summary;
}

type Loaded = { events: TraceEvent[]; through: number | undefined; firstReadMs: number; outcome?: SessionOutcome };

export function SessionPage() {
  const { id = "" } = useParams();
  return <SessionView id={id} />;
}

/**
 * A session: its facts, outcome, subagents and transcript, kept current while it runs. A panel
 * beside the Live page shows it without the way back to the list.
 */
export function SessionView({ id, isPanel = false }: { id: string; isPanel?: boolean }) {
  const live = useLive();
  const now = useNow(5_000);
  const summary = useSummary(id);
  const session = summary?.session ?? live.byId.get(id);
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
      ({ events, through, outcome }) => setLoaded({ events: bySeq(events), through, firstReadMs: performance.now() - started, outcome }),
      (e: unknown) => !controller.signal.aborted && setError(String(e)),
    );
    return () => controller.abort();
    // Only a different session restarts the read; growth is handled below.
  }, [id, known]);

  // A live session grows: every TAIL_MS, read only the session's rows after the last read, unless
  // it has ended.
  const ended = session?.outcome !== undefined;
  useEffect(() => {
    if (!loaded || ended) return;
    const timer = setInterval(() => {
      if (tailing.current) return;
      tailing.current = true;
      loadSessionEvents(id, loaded.through)
        .then(({ events: added, through, outcome }) =>
          setLoaded(
            (prev) =>
              prev && { ...prev, events: bySeq(prev.events.concat(added)), through: through ?? prev.through, outcome: outcome ?? prev.outcome },
          ),
        )
        .catch((e: unknown) => setError(String(e)))
        .finally(() => (tailing.current = false));
    }, TAIL_MS);
    return () => clearInterval(timer);
  }, [id, loaded, ended]);

  const shown = useMemo(() => (loaded ? steps(loaded.events, showAll ? () => true : isConversation) : []), [loaded, showAll]);
  const parent = summary?.parent ?? (session?.parentId ? live.byId.get(session.parentId) : undefined);
  const subagents = summary?.subagents ?? live.subagents.get(id) ?? [];
  const subagentById = useMemo(() => new Map(subagents.map((s) => [s.id, s])), [subagents]);
  const origin = useMemo(() => loaded?.events.reduce<number | undefined>((min, e) => (e.at !== undefined && (min === undefined || e.at < min) ? e.at : min), undefined), [loaded]);
  const end = useMemo(() => loaded?.events.reduce((max, e) => (e.at !== undefined && e.at > max ? e.at : max), origin ?? 0) ?? 0, [loaded, origin]);
  const replay = useReplay(origin === undefined ? 0 : end - origin);
  // While replaying, the transcript holds the steps up to the replay's position.
  const visible = replay.at === undefined || origin === undefined ? shown : shown.filter((step) => step.event.at !== undefined && step.event.at - origin <= replay.at!);
  const last = useRef<HTMLLIElement>(null);
  useEffect(() => {
    if (replay.isPlaying) last.current?.scrollIntoView({ block: "nearest" });
  }, [visible.length, replay.isPlaying]);

  if (!session) {
    return (
      <SessionFrame isPanel={isPanel}>
        <p className="at-note">{summary ? "This session has no events yet." : "Loading the session…"}</p>
      </SessionFrame>
    );
  }

  return (
    <SessionFrame isPanel={isPanel} title={sessionTitle(session)}>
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
        <div><dt>Agent</dt><dd><span className={`at-agent at-harness-${harnessKey(session.harness)}`}><span className="at-swatch" aria-hidden="true" />{agentName(session.harness)}</span></dd></div>
        {session.repo && <div><dt>Repository</dt><dd className="at-mono">{repoName(session.repo)}</dd></div>}
        {session.model && <div><dt>Model</dt><dd className="at-mono">{session.model}</dd></div>}
        <div><dt>Last activity</dt><dd>{ago(session.lastSeen, now)}</dd></div>
        <div><dt>Duration</dt><dd>{duration(session.lastSeen - session.firstSeen)}</dd></div>
        <div><dt>Events</dt><dd>{compact(session.events)}</dd></div>
        <div><dt>Tool calls</dt><dd>{compact(session.toolCalls)}</dd></div>
      </dl>

      {loaded?.outcome && <OutcomeCard outcome={loaded.outcome} />}

      {subagents.length > 0 && <SubagentTimeline parent={session} subagents={subagents} />}

      {!isPanel && !session.parentId && isDemoProject() && <SimilarSessions id={session.id} />}

      {error && <p className="at-error">Cannot read this session: {error}</p>}
      {!loaded && !error && (
        <p className="at-note at-loading">
          <Spinner size="sm" />
          Reading the session's events…
        </p>
      )}
      {loaded && (
        <Section
          title="Transcript"
          description={
            <>
              <p>Every event of the session, read from Spiral by its session ID.</p>
              <Facts className="at-section-facts">
                <Fact label="Events">{compact(loaded.events.length)}</Fact>
                <Fact label="Query time">{(loaded.firstReadMs / 1000).toFixed(1)} s</Fact>
              </Facts>
            </>
          }
          actions={
            <>
              {replay.at === undefined && origin !== undefined && end > origin && (
                <Button variant="ghost" size="sm" onClick={replay.start}>
                  <Icon name="play" size={14} />
                  Replay
                </Button>
              )}
              <Checkbox label="Show harness events" checked={showAll} onCheckedChange={(checked) => setShowAll(checked === true)} />
            </>
          }
        >
          {replay.at !== undefined && <ReplayBar replay={replay} span={end - (origin ?? end)} steps={visible.length} />}
          <ol className="at-list">
            {visible.map((step, i) => {
              const child = subagentOf(id, step.event);
              return (
                <TranscriptRow
                  key={step.event.seq}
                  step={step}
                  origin={origin}
                  subagent={child ? (subagentById.get(child) ?? live.byId.get(child)) : undefined}
                  rowRef={i === visible.length - 1 ? last : undefined}
                />
              );
            })}
          </ol>
        </Section>
      )}
    </SessionFrame>
  );
}

/** A session's own page, with the way back to the list, or its body in the Live page's drawer. */
function SessionFrame({ isPanel, title, children }: { isPanel: boolean; title?: string; children: ReactNode }) {
  const navigate = useNavigate();
  if (isPanel) {
    return (
      <div className="at-panel-session">
        {title && <h2 className="at-panel-title">{title}</h2>}
        {children}
      </div>
    );
  }
  return (
    <Page layout="workspace" title={title} back={{ label: "All sessions", onClick: () => navigate("/sessions") }}>
      {children}
    </Page>
  );
}

/**
 * One row of a transcript. A tool call shows its input and its result, how long the tool took and
 * whether it failed; a `Task` call also shows the subagent it started, and can list its steps.
 * Prompts and model turns start open, except in a subagent's steps, which list under its `Task`
 * call.
 */
function TranscriptRow({ step: { event, result }, origin, subagent, isNested = false, rowRef }: {
  step: Step;
  origin: number | undefined;
  subagent?: Session;
  isNested?: boolean;
  rowRef?: Ref<HTMLLIElement>;
}) {
  const body = event.toolInput ?? event.prompt ?? event.response;
  const marker = markerText(event);
  if (marker) {
    return (
      <li ref={rowRef} className="at-t-row is-marker">
        <time>{event.at !== undefined && origin !== undefined ? offset(event.at - origin) : ""}</time>
        <span className="at-event-name">{marker.label}</span>
        <p className="at-marker-text">{marker.text}</p>
      </li>
    );
  }
  const kind = event.kind === "tool_call" ? "tool" : event.kind === "prompt" ? "prompt" : event.kind === "response" ? "turn" : "other";
  const output = result?.toolOutput;
  const failed = isFailure(result);
  const took = result?.at !== undefined && event.at !== undefined ? result.at - event.at : undefined;
  return (
    <li ref={rowRef} className={`at-t-row is-${kind}${failed ? " is-failed" : ""}`}>
      <time>{event.at !== undefined && origin !== undefined ? offset(event.at - origin) : ""}</time>
      <span className="at-event-name">{event.kind === "tool_call" ? event.toolName : (event.eventName ?? event.kind).replace(/_/g, " ")}</span>
      <div className="at-t-body">
        {(body || output) && (
          <details open={!isNested && (kind === "prompt" || kind === "turn")}>
            <summary>
              <Icon name="chevron-down" size={14} className="at-disclosure" />
              <span className="at-preview">{preview(body ?? output ?? "")}</span>
              {kind === "tool" && (
                <span className="at-tool-meta">
                  {failed && <span className="at-failed">Failed</span>}
                  {result ? took !== undefined && <span>{seconds(took)}</span> : <span>no result yet</span>}
                </span>
              )}
            </summary>
            {kind === "tool" ? (
              <div className="at-io">
                <p className="at-io-label">Input</p>
                <pre>{body ?? ""}</pre>
                {output !== undefined && (
                  <>
                    <p className="at-io-label">{failed ? "Error" : "Result"}</p>
                    <pre>{output}</pre>
                  </>
                )}
              </div>
            ) : (
              <pre>{body}</pre>
            )}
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
        <Button variant="ghost" size="sm" aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? "Hide its steps" : "Show its steps"}
        </Button>
      </p>
      {open && <SubagentSteps session={session} origin={origin} />}
    </div>
  );
}

/** A subagent's prompt and tool calls, read when first shown, timed from the parent's start. */
function SubagentSteps({ session, origin }: { session: Session; origin: number | undefined }) {
  const [rows, setRows] = useState<Step[]>();
  const [error, setError] = useState<string>();
  useEffect(() => {
    const controller = new AbortController();
    loadSessionEvents(session.id, undefined, controller.signal).then(
      ({ events }) => setRows(steps(bySeq(events), isConversation)),
      (e: unknown) => !controller.signal.aborted && setError(String(e)),
    );
    return () => controller.abort();
  }, [session.id]);
  if (error) return <p className="at-error">Cannot read this subagent: {error}</p>;
  if (!rows) {
    return (
      <p className="at-note at-loading">
        <Spinner size="sm" />
        Reading the subagent's events…
      </p>
    );
  }
  return (
    <ol className="at-list at-nested">
      {rows.map((step) => (
        <TranscriptRow key={step.event.seq} step={step} origin={origin} isNested />
      ))}
    </ol>
  );
}

/** How fast a replay plays a session's time. */
const SPEEDS = [10, 60] as const;
const TICK_MS = 250;

interface Replay {
  /** The position, as time since the session's start; undefined shows the whole session. */
  at: number | undefined;
  isPlaying: boolean;
  speed: number;
  start: () => void;
  stop: () => void;
  seek: (at: number) => void;
  toggle: () => void;
  setSpeed: (speed: number) => void;
}

/** A replay of a session that lasted `span`: a position that plays forward at `speed` times. */
function useReplay(span: number): Replay {
  const [at, setAt] = useState<number>();
  const [isPlaying, setPlaying] = useState(false);
  const [speed, setSpeed] = useState<number>(SPEEDS[0]);
  useEffect(() => {
    if (!isPlaying) return;
    const timer = setInterval(() => {
      setAt((position) => {
        const next = (position ?? 0) + speed * TICK_MS;
        if (next >= span) setPlaying(false);
        return Math.min(next, span);
      });
    }, TICK_MS);
    return () => clearInterval(timer);
  }, [isPlaying, speed, span]);
  return {
    at,
    isPlaying,
    speed,
    start: () => {
      setAt(0);
      setPlaying(true);
    },
    stop: () => {
      setAt(undefined);
      setPlaying(false);
    },
    seek: (position) => setAt(Math.max(0, Math.min(span, position))),
    toggle: () => {
      if (!isPlaying && (at ?? 0) >= span) setAt(0);
      setPlaying(!isPlaying);
    },
    setSpeed,
  };
}

/** The replay's controls: play or pause, the position on the session's timeline, and the speed. */
function ReplayBar({ replay, span, steps }: { replay: Replay; span: number; steps: number }) {
  return (
    <div className="at-replay" role="group" aria-label="Replay">
      <IconButton size="sm" label={replay.isPlaying ? "Pause" : "Play"} icon={<Icon name={replay.isPlaying ? "pause" : "play"} size={14} />} onClick={replay.toggle} />
      <Slider
        min={0}
        max={Math.max(1, span)}
        step={1000}
        value={replay.at ?? 0}
        aria-label="Position in the session"
        format={offset}
        onValueChange={replay.seek}
      />
      <span className="at-replay-time">
        {offset(replay.at ?? 0)} / {offset(span)}
      </span>
      <span className="at-replay-time">
        {compact(steps)} {steps === 1 ? "step" : "steps"}
      </span>
      <NativeSelect aria-label="Speed" className="at-select" value={replay.speed} onChange={(e) => replay.setSpeed(Number(e.target.value))}>
        {SPEEDS.map((speed) => (
          <option key={speed} value={speed}>{speed}× speed</option>
        ))}
      </NativeSelect>
      <Button variant="ghost" size="sm" onClick={replay.stop}>Show the whole session</Button>
    </div>
  );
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

/** How long a tool took: tenths of a second under ten seconds. */
function seconds(ms: number): string {
  const s = Math.max(0, ms) / 1000;
  return s < 10 ? `${s.toFixed(1)} s` : duration(ms);
}

function preview(body: string): string {
  const line = body.replace(/\s+/g, " ").trim();
  return line.length > 160 ? `${line.slice(0, 159)}…` : line;
}

/** The sessions closest to this one in what was asked, each recorded conversation once. */
function SimilarSessions({ id }: { id: string }) {
  const [similar, setSimilar] = useState<{ sessions: SimilarSession[]; indexed: boolean }>();
  const [error, setError] = useState<string>();
  useEffect(() => {
    const controller = new AbortController();
    setSimilar(undefined);
    setError(undefined);
    similarSessions(id, controller.signal).then(setSimilar, (e: unknown) => {
      if (!controller.signal.aborted) setError(e instanceof Error ? e.message : String(e));
    });
    return () => controller.abort();
  }, [id]);
  return (
    <Section title="Similar sessions" description={<p>Sessions of the last hour closest to this one in what the user asked, ranked by Spiral's vector search.</p>}>
      {error ? (
        <p className="at-error">Cannot find similar sessions: {error}</p>
      ) : !similar ? (
        <p className="at-note at-loading">
          <Spinner size="sm" />
          Finding similar sessions…
        </p>
      ) : !similar.indexed ? (
        <p className="at-note">This session's first request is not indexed yet.</p>
      ) : similar.sessions.length === 0 ? (
        <p className="at-note">No similar session in the last hour.</p>
      ) : (
        <ol className="at-list at-matches at-similar">
          {similar.sessions.map((s) => (
            <li key={s.sessionId}>
              <span className="at-similarity" title="How close in meaning, from 0 to 100">{Math.round(s.score * 100)}</span>
              <div className="at-match-body">
                <Link to={`/sessions/${encodeURIComponent(s.sessionId)}`} className="at-feed-session">
                  {s.session ? sessionTitle(s.session) : (s.title ?? s.sessionId)}
                </Link>
                <p className="at-note">{s.snippet}</p>
              </div>
            </li>
          ))}
        </ol>
      )}
    </Section>
  );
}
