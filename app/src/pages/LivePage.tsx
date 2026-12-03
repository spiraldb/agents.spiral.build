import { Page, Section } from "@spiraldb/appkit";
import { Metric, Trend } from "@spiraldb/react/controls";
import { useCallback, useEffect, useMemo, useState } from "react";
import { useSearchParams } from "react-router-dom";

import { FlowStrip } from "../components/FlowStrip.tsx";
import { SessionPanel } from "../components/SessionPanel.tsx";
import { SessionStates } from "../components/SessionStates.tsx";
import { LiveRibbon, RibbonLegend } from "../components/LiveRibbon.tsx";
import { Fact, Facts } from "../components/Facts.tsx";
import { ReplayerControls } from "../components/ReplayerControls.tsx";
import { DEFAULT_RANGE, TimeControls, rangeByKey, type TimeRange } from "../components/TimeControls.tsx";
import { useLive, useLiveStore, useNow } from "../data/live.tsx";
import { useFollowedSessions } from "../data/followed.ts";
import { KINDS, type Kind } from "../data/kinds.ts";
import { BUCKET_MS, type Bucket, type FeedItem, type Session } from "../data/liveStore.ts";
import { clock, compact, duration, harnessKey } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { isDemoProject } from "../data/projects.ts";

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
  const isDemo = isDemoProject();
  const followed = useFollowedSessions(asOf - range.ms, isDemo);
  const nowLabel = pausedAt === undefined ? "now" : clock(pausedAt);

  return (
    <Page
      layout="workspace"
      title="Live"
      description={
        // Paused, the time controls show the moment the page holds.
        pausedAt === undefined && (
          <>
            {trail > 0 && <p>The page runs a little behind the clock, so events play in at the pace they happened.</p>}
            <Facts className="at-page-facts">
              <Fact label="Showing">{clock(asOf)}</Fact>
              {trail > 0 && <Fact label="Behind the clock">{duration(trail)}</Fact>}
            </Facts>
          </>
        )
      }
      actions={
        <TimeControls
          range={range}
          onRange={chooseRange}
          pausedAt={pausedAt}
          onPause={() => setPausedAt(playheadNow())}
          onResume={() => setPausedAt(undefined)}
        />
      }
    >
      {isDemo && <ReplayerControls active={sessions} activeMs={ACTIVE_MS} readMs={live.readMs} />}

      <section className="at-overview" aria-label="What agents are doing">
        <SessionStates sessions={sessions} subagents={subagents} counts={states} />
        <Rate label="Tool calls per minute" last={minute.toolCalls} values={series.toolCalls} range={range} nowLabel={nowLabel} />
        <Rate label="Tokens per minute" last={minute.tokens} values={series.tokens} range={range} nowLabel={nowLabel} />
      </section>

      <Section
        title="Every event"
        description={
          <>
            <p>Every event in the range, stacked by kind, each column a slice of time. Every event is counted; nothing is sampled.</p>
            <Facts className="at-section-facts">
              <Fact label="Events, last full minute">{compact(minute.events)}</Fact>
            </Facts>
          </>
        }
      >
        <FlowStrip seconds={live.seconds} from={asOf - range.ms} to={asOf} label={`Events per second over the past ${range.span}`} />
      </Section>

      <section className="at-activity" aria-label="Sessions event by event">
        {isDemo && (
        <Section
          title="Newest sessions"
          description={
            <>
              <p>
                The newest sessions still working, every event a tick; each keeps its lane while it works. A subagent runs as a bar
                under the session that started it.
              </p>
              {followed.ids.length > 0 && (
                <Facts className="at-section-facts">
                  <Fact label="Sessions shown">{compact(followed.ids.length)}</Fact>
                </Facts>
              )}
            </>
          }
          actions={<RibbonLegend kinds={new Set(followed.ids.map((id) => harnessKey(live.byId.get(id)?.harness)))} />}
        >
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
        </Section>
        )}
        <Happenings items={live.feed} byId={live.byId} asOf={asOf} onOpen={setPanel} />
      </section>

      <SessionPanel id={panel} onClose={closePanel} />
    </Page>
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
      {shown.length === 0 && <p className="at-note">Starts, prompts, failed tools and endings appear here as they happen.</p>}
      <ol>
        {shown.map((item) => {
          const session = byId.get(item.sessionId);
          return (
            <li key={item.key} className={`is-${item.what}`}>
              <time>{clock(item.at)}</time>
              <button type="button" className="at-happening" onClick={() => onOpen(item.sessionId)}>
                <span className="at-happening-what">
                  {verb[item.what]}
                  {item.what !== "prompted" && item.detail && <span className="at-happening-figure">{item.detail}</span>}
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

/** One rate: the last full minute, and its history over the range. */
function Rate({ label, last, values, range, nowLabel }: {
  label: string;
  last: number;
  values: number[];
  range: TimeRange;
  nowLabel: string;
}) {
  return (
    <Metric label={label} value={compact(last)} change="in the last full minute">
      <Trend
        values={values}
        baseline="zero"
        label={`${label} over the past ${range.span}`}
        startLabel={duration(range.ms)}
        endLabel={nowLabel}
      />
    </Metric>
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
