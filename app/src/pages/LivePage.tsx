import { useMemo } from "react";
import { Link } from "react-router-dom";

import { LiveRibbon, RibbonLegend } from "../components/LiveRibbon.tsx";
import { ReplayerControls } from "../components/ReplayerControls.tsx";
import { Sparkline } from "../components/Sparkline.tsx";
import { useLive, useNow } from "../data/live.tsx";
import type { LiveEvent, MinuteStats } from "../data/liveStore.ts";
import { clock, compact, harnessKey } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";

const SPARK_MINUTES = 30;
const ACTIVE_MS = 2 * 60_000;

export function LivePage() {
  const live = useLive();
  const now = useNow(1_000);
  // Rows arrive with each fold, so measure from the newest folded event rather than the clock.
  const asOf = Math.min(now, live.foldedThrough ?? now);
  const currentMinute = Math.floor(asOf / 60_000);

  const series = useMemo(() => lastMinutes(live.minutes, currentMinute, SPARK_MINUTES), [live.minutes, currentMinute]);
  const active = live.sessions.filter((s) => asOf - s.lastSeen < ACTIVE_MS);
  const lastMinute = series[series.length - 2] ?? { events: 0, toolCalls: 0, tokens: 0 };
  const latest = useMemo(() => latestMeaningful(live.events, 14), [live.events]);

  return (
    <div className="at-page">
      <header className="at-page-head">
        <h1 className="a-title">Live</h1>
        <p className="app-title-meta">
          As of the latest fold ({clock(asOf)}), {active.length === 1 ? "1 agent session is" : `${active.length} agent sessions are`} working,
          with {compact(lastMinute.events)} events and {compact(lastMinute.toolCalls)} tool calls in the last full minute.
        </p>
      </header>

      <div className="at-metrics" role="group" aria-label="Throughput per minute, last 30 minutes">
        <Rate label="Events per minute" values={series.map((m) => m.events)} />
        <Rate label="Tool calls per minute" values={series.map((m) => m.toolCalls)} />
        <Rate label="Tokens per minute" values={series.map((m) => m.tokens)} />
      </div>

      <ReplayerControls />

      <section className="at-section">
        <div className="at-section-head">
          <div>
            <h2 className="a-section">Session activity</h2>
            <p className="at-section-copy">Sessions that reported events in the last ten minutes, latest first.</p>
          </div>
          <RibbonLegend />
        </div>
        <LiveRibbon events={live.events} byId={live.byId} now={now} />
      </section>

      <section className="at-section">
        <h2 className="a-section">Latest events</h2>
        <ol className="at-list at-feed">
          {latest.map((e) => {
            const session = live.byId.get(e.sessionId);
            return (
              <li key={String(e.rowId)} className={`at-harness-${harnessKey(session?.harness)}${e.type === "TOOL" ? " is-tool" : ""}`}>
                <time>{clock(e.at)}</time>
                <span className="at-event-name">
                  <span className="at-swatch" aria-hidden="true" />
                  {e.type === "TOOL" ? e.name : e.name.replace(/_/g, " ")}
                </span>
                <Link to={`/sessions/${encodeURIComponent(e.sessionId)}`} className="at-feed-session">
                  {session ? sessionTitle(session) : e.sessionId}
                </Link>
              </li>
            );
          })}
        </ol>
      </section>
    </div>
  );
}

/** One rate as the design system's MetricCard: the last full minute, and its recent history. */
function Rate({ label, values }: { label: string; values: number[] }) {
  const last = values[values.length - 2] ?? 0;
  return (
    <figure className="app-metric">
      <figcaption className="app-metric-label">{label}</figcaption>
      <p className="app-metric-figure">{compact(last)}</p>
      <span className="app-metric-delta">
        <span>in the last full minute</span>
      </span>
      <Sparkline values={values} label={`${label} over the last ${SPARK_MINUTES} minutes`} />
      <div className="app-metric-trend-foot" aria-hidden="true">
        <span>{SPARK_MINUTES} min</span>
        <span>now</span>
      </div>
    </figure>
  );
}

/** The newest prompts, model turns and tool calls; harness bookkeeping events are left out. */
function latestMeaningful(events: LiveEvent[], count: number): LiveEvent[] {
  const result: LiveEvent[] = [];
  for (let i = events.length - 1; i >= 0 && result.length < count; i--) {
    const e = events[i];
    if (e.type === "TOOL" || e.name === "user_prompt" || e.name === "assistant_response") result.push(e);
  }
  return result;
}

function lastMinutes(minutes: MinuteStats[], current: number, count: number): MinuteStats[] {
  const byMinute = new Map(minutes.map((m) => [m.minute, m]));
  return Array.from({ length: count }, (_, i) => {
    const minute = current - (count - 1) + i;
    return byMinute.get(minute) ?? { minute, events: 0, toolCalls: 0, tokens: 0 };
  });
}
