import { useCallback, useEffect, useMemo, useState } from "react";
import { useSearchParams } from "react-router-dom";

import { FlowStrip } from "../components/FlowStrip.tsx";
import { SessionPanel } from "../components/SessionPanel.tsx";
import { SessionStates } from "../components/SessionStates.tsx";
import { LiveRibbon, RibbonLegend } from "../components/LiveRibbon.tsx";
import { ReplayerControls } from "../components/ReplayerControls.tsx";
import { Sparkline } from "../components/Sparkline.tsx";
import { DEFAULT_RANGE, TimeControls, rangeByKey, type TimeRange } from "../components/TimeControls.tsx";
import { useLive, useLiveStore, useNow } from "../data/live.tsx";
import { useFollowedSessions } from "../data/followed.ts";
import { KINDS, type Kind } from "../data/kinds.ts";
import { BUCKET_MS, type Bucket, type FeedItem, type Session } from "../data/liveStore.ts";
import { clock, compact, duration, harnessKey } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";

/** Points in each throughput line, whatever the range. */
const SERIES_POINTS = 30;
const ACTIVE_MS = 2 * 60_000;
/** The most happenings the list beside the lanes holds; it shows as many as fit. */
const HAPPENINGS = 14;

export function LivePage() {
  const live = useLive();
  const store = useLiveStore();
  const playhead = store?.playhead;
  const now = useNow(1_000);
  const [params, setParams] = useSearchParams();
  const range = rangeByKey(params.get("range"));
  const [pausedAt, setPausedAt] = useState<number>();
  const [panel, setPanel] = useState<string>();
  const closePanel = useCallback(() => setPanel(undefined), []);

  // A fold brings a minute of rows at once; the page shows the playhead's time, which trails the
  // clock so that each fold's rows play in at the times they happened. It keeps moving while the
  // page is paused, so resuming returns to it.
  const following = playhead?.timeAt(now) ?? now;
  const asOf = pausedAt ?? following;
  const playheadNow = useCallback(() => pausedAt ?? playhead?.timeAt(Date.now()) ?? Date.now(), [playhead, pausedAt]);
  const trail = Math.round((playhead?.trailMs ?? 0) / 5_000) * 5_000;

  useEffect(() => store?.retain(range.ms), [store, range]);
  useEffect(() => {
    store?.hold(pausedAt);
    return () => store?.hold(undefined);
  }, [store, pausedAt]);

  const chooseRange = (next: TimeRange) =>
    setParams(next === DEFAULT_RANGE ? {} : { range: next.key }, { replace: true });

  const series = useMemo(() => rates(live.buckets, asOf, range.ms), [live.buckets, asOf, range.ms]);
  const minute = useMemo(() => lastFullMinute(live.buckets, asOf), [live.buckets, asOf]);
  const active = live.sessions.filter((s) => s.firstSeen <= asOf && s.lastSeen >= asOf - ACTIVE_MS && !s.outcome);
  const subagents = active.filter((s) => s.parentId).length;
  const sessions = active.length - subagents;
  const states = countStates(active);
  const followed = useFollowedSessions(asOf - range.ms);
  const nowLabel = pausedAt === undefined ? "now" : clock(pausedAt);

  return (
    <div className="at-page">
      <header className="at-page-head at-live-head">
        <div>
          <h1 className="a-title">Live</h1>
          <p className="app-title-meta">
            {pausedAt !== undefined
              ? `Paused at ${clock(pausedAt)}.`
              : trail > 0
                ? `Showing ${clock(asOf)}, ${duration(trail)} behind the clock, so each fold plays in as it happened.`
                : `Showing ${clock(asOf)}.`}
          </p>
        </div>
        <TimeControls
          range={range}
          onRange={chooseRange}
          pausedAt={pausedAt}
          onPause={() => setPausedAt(playheadNow())}
          onResume={() => setPausedAt(undefined)}
        />
      </header>

      <ReplayerControls active={sessions} activeMs={ACTIVE_MS} readMs={live.readMs} />

      <section className="at-overview" aria-label="What agents are doing">
        <SessionStates sessions={sessions} subagents={subagents} counts={states} />
        <Rate label="Tool calls per minute" last={minute.toolCalls} values={series.toolCalls} range={range} nowLabel={nowLabel} />
        <Rate label="Tokens per minute" last={minute.tokens} values={series.tokens} range={range} nowLabel={nowLabel} />
      </section>

      <section className="at-section">
        <div className="at-section-head">
          <div>
            <h2 className="a-section">Every event</h2>
            <p className="at-section-copy">
              All {compact(minute.events)} events of the last full minute and the rest of the past {range.span}, stacked by kind,
              each column a slice of time. Counted after every fold, so nothing is sampled.
            </p>
          </div>
        </div>
        <FlowStrip seconds={live.seconds} from={asOf - range.ms} to={asOf} label={`Events per second over the past ${range.span}`} />
      </section>

      <section className="at-activity" aria-label="Sessions event by event">
        <div className="at-section">
          <div className="at-section-head">
            <div>
              <h2 className="a-section">Newest sessions</h2>
              <p className="at-section-copy">
                The {followed.ids.length > 0 && `${followed.ids.length} `}newest sessions still working, every event a tick; each keeps
                its lane while it works. A subagent runs as a bar under the session that started it.
              </p>
            </div>
            <RibbonLegend kinds={new Set(followed.ids.map((id) => harnessKey(live.byId.get(id)?.harness)))} />
          </div>
          {followed.isReady ? (
            <LiveRibbon
              events={followed.events}
              byId={live.byId}
              now={asOf}
              clock={playheadNow}
              windowMs={range.ms}
              span={range.span}
              nowLabel={nowLabel}
              onOpen={setPanel}
            />
          ) : (
            <p className="at-note at-ribbon-pending">Picking the newest sessions…</p>
          )}
        </div>
        <Happenings items={live.feed} byId={live.byId} asOf={asOf} onOpen={setPanel} />
      </section>

      {panel && <SessionPanel id={panel} onClose={closePanel} />}
    </div>
  );
}

/** How many of `sessions` are in each state; a session no event has placed yet counts as working. */
function countStates(sessions: readonly Session[]): Record<Kind, number> {
  const counts = Object.fromEntries(KINDS.map((kind) => [kind, 0])) as Record<Kind, number>;
  for (const s of sessions) counts[s.state ?? "other"]++;
  return counts;
}

/** What sessions did lately across all of them: starts, prompts, failed tools and endings. */
function Happenings({ items, byId, asOf, onOpen }: {
  items: readonly FeedItem[];
  byId: ReadonlyMap<string, Session>;
  asOf: number;
  onOpen: (id: string) => void;
}) {
  const shown = items.filter((item) => item.at <= asOf).slice(0, HAPPENINGS);
  const verb = { started: "Started", prompted: "Prompted", failed: "A tool failed", ended: "Ended" } as const;
  return (
    <div className="at-happenings">
      <h3 className="at-happenings-title">Across all sessions</h3>
      {shown.length === 0 && <p className="at-note">Starts, prompts, failed tools and endings appear here as folds land.</p>}
      <ol>
        {shown.map((item) => {
          const session = byId.get(item.sessionId);
          return (
            <li key={item.key} className={`is-${item.what}`}>
              <time>{clock(item.at)}</time>
              <button type="button" className="at-happening" onClick={() => onOpen(item.sessionId)}>
                <span className="at-happening-what">
                  {verb[item.what]}
                  {item.what !== "prompted" && item.detail ? `, ${item.detail}` : ""}
                </span>
                <span className="at-happening-session">
                  {item.what === "prompted" && item.detail ? item.detail : session ? sessionTitle(session) : item.sessionId}
                </span>
              </button>
            </li>
          );
        })}
      </ol>
    </div>
  );
}

/** One rate as the design system's MetricCard: the last full minute, and its history over the range. */
function Rate({ label, last, values, range, nowLabel }: {
  label: string;
  last: number;
  values: number[];
  range: TimeRange;
  nowLabel: string;
}) {
  return (
    <figure className="app-metric">
      <figcaption className="app-metric-label">{label}</figcaption>
      <p className="app-metric-figure">{compact(last)}</p>
      <span className="app-metric-delta">
        <span>in the last full minute</span>
      </span>
      <Sparkline values={values} label={`${label} over the past ${range.span}`} />
      <div className="app-metric-trend-foot" aria-hidden="true">
        <span>{duration(range.ms)}</span>
        <span>{nowLabel}</span>
      </div>
    </figure>
  );
}

type Rates = { events: number[]; toolCalls: number[]; tokens: number[] };

/**
 * Per-minute rates over the `rangeMs` before `asOf`, in SERIES_POINTS steps aligned to multiples
 * of the step, so a line keeps its shape as time passes. Only buckets that end by `asOf` count;
 * the newest step, which they cover in part, is scaled to the part they cover.
 */
function rates(buckets: readonly Bucket[], asOf: number, rangeMs: number): Rates {
  const step = rangeMs / SERIES_POINTS;
  const end = Math.floor(asOf / BUCKET_MS) * BUCKET_MS;
  const newest = Math.floor((end - 1) / step) * step;
  const oldest = newest - (SERIES_POINTS - 1) * step;
  const zeros = () => Array<number>(SERIES_POINTS).fill(0);
  const sums: Rates = { events: zeros(), toolCalls: zeros(), tokens: zeros() };
  for (const b of buckets) {
    if (b.start < oldest || b.start >= end) continue;
    const i = Math.floor((b.start - oldest) / step);
    sums.events[i] += b.events;
    sums.toolCalls[i] += b.toolCalls;
    sums.tokens[i] += b.tokens;
  }
  const perMinute = (values: number[]) => values.map((v, i) => (v * 60_000) / (i === SERIES_POINTS - 1 ? end - newest : step));
  return { events: perMinute(sums.events), toolCalls: perMinute(sums.toolCalls), tokens: perMinute(sums.tokens) };
}

/** Throughput in the last whole clock minute before `asOf`. */
function lastFullMinute(buckets: readonly Bucket[], asOf: number): Omit<Bucket, "start"> {
  const end = Math.floor(asOf / 60_000) * 60_000;
  const total = { events: 0, toolCalls: 0, tokens: 0 };
  for (const b of buckets) {
    if (b.start < end - 60_000 || b.start >= end) continue;
    total.events += b.events;
    total.toolCalls += b.toolCalls;
    total.tokens += b.tokens;
  }
  return total;
}
