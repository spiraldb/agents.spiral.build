import { useCallback, useEffect, useMemo, useState } from "react";
import { useSearchParams } from "react-router-dom";

import { LiveFeed } from "../components/LiveFeed.tsx";
import { SessionPanel } from "../components/SessionPanel.tsx";
import { LiveRibbon, RibbonLegend } from "../components/LiveRibbon.tsx";
import { ReplayerControls } from "../components/ReplayerControls.tsx";
import { Sparkline } from "../components/Sparkline.tsx";
import { DEFAULT_RANGE, TimeControls, rangeByKey, type TimeRange } from "../components/TimeControls.tsx";
import { useLive, useLiveStore, useNow } from "../data/live.tsx";
import { BUCKET_MS, type Bucket } from "../data/liveStore.ts";
import { clock, compact, duration, harnessKey } from "../format.ts";

/** Points in each throughput line, whatever the range. */
const SERIES_POINTS = 30;
const ACTIVE_MS = 2 * 60_000;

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
  const active = live.sessions.filter((s) => s.firstSeen <= asOf && s.lastSeen >= asOf - ACTIVE_MS);
  const subagents = active.filter((s) => s.parentId).length;
  const sessions = active.length - subagents;
  const nowLabel = pausedAt === undefined ? "now" : clock(pausedAt);
  const one = active.length === 1;

  return (
    <div className="at-page">
      <header className="at-page-head at-live-head">
        <div>
          <h1 className="a-title">Live</h1>
          <p className="app-title-meta">
            At {clock(asOf)}, {sessions === 1 ? "1 agent session" : `${sessions} agent sessions`}
            {subagents > 0 && (subagents === 1 ? " and 1 subagent" : ` and ${subagents} subagents`)}{" "}
            {pausedAt === undefined ? (one ? "is" : "are") : one ? "was" : "were"} working, with {compact(minute.events)} events
            and {compact(minute.toolCalls)} tool calls in the last full minute.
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

      <ReplayerControls />

      <div className="at-metrics" role="group" aria-label={`Throughput per minute, past ${range.span}`}>
        <Rate label="Events per minute" last={minute.events} values={series.events} range={range} nowLabel={nowLabel} />
        <Rate label="Tool calls per minute" last={minute.toolCalls} values={series.toolCalls} range={range} nowLabel={nowLabel} />
        <Rate label="Tokens per minute" last={minute.tokens} values={series.tokens} range={range} nowLabel={nowLabel} />
      </div>

      <section className="at-section">
        <div className="at-section-head">
          <div>
            <h2 className="a-section">Session activity</h2>
            <p className="at-section-copy">
              Sessions active in the past {range.span}. A session keeps its row until it has been quiet for a minute, and the
              subagents it starts run as bars under its ticks. Each fold's rows play in at the times they happened
              {trail > 0 && <>, {duration(trail)} behind the clock</>}.
            </p>
          </div>
          <RibbonLegend kinds={new Set(active.map((s) => harnessKey(s.harness)))} />
        </div>
        <LiveRibbon
          events={live.events}
          byId={live.byId}
          now={asOf}
          clock={playheadNow}
          windowMs={range.ms}
          span={range.span}
          nowLabel={nowLabel}
          onOpen={setPanel}
        />
      </section>

      <LiveFeed events={live.events} byId={live.byId} asOf={asOf} clock={playheadNow} onOpen={setPanel} />
      {panel && <SessionPanel id={panel} onClose={closePanel} />}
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
