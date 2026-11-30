import { useCallback, useEffect, useId, useState, type CSSProperties } from "react";

import { useNow } from "../data/live.tsx";
import { pollLoop } from "../data/poll.ts";
import { ago, compact, duration } from "../format.ts";
import { ApiError, api } from "../spiral/session.ts";

/** What `/api/replayer` reports. */
interface Replayer {
  running: boolean;
  /** How many sessions the replay plays at once. */
  activeSessions: number;
  /** Increases with every change to the settings. */
  revision: number;
  /** Whether a backend holds the replay and has checked in within the last half minute. */
  active: boolean;
  lastBatch: { batchSeq: number; rows: number; ingestedAt: number } | null;
  /** Rows ingested per second, over the last minute and the last 15 minutes. */
  rowsPerSecond: { lastMinute: number; last15Minutes: number };
  /** How far folds had reached when the replay took its last batch. */
  fold: { batch: number | null; waitingBatches: number; lagMs: number; measuredAt: number } | null;
  /** Whether this user may change the settings: they can write `observations_live`. */
  canChange: boolean;
}

/** The numbers of sessions replaying at once the slider stops at: close together where a step matters. */
const TARGETS = [25, 50, 100, 200, 300, 500, 750, 1000, 2000, 3000, 5000, 10_000, 20_000, 30_000, 50_000, 100_000];
/** A fold measurement older than this says nothing about now. */
const FOLD_STALE_MS = 60_000;
/** How long the slider rests on a number before it is saved. */
const SETTLE_MS = 350;

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** The index of the stop nearest `target`, comparing ratios, as the stops grow geometrically. */
function nearestStop(target: number): number {
  const distance = (i: number) => Math.abs(Math.log(TARGETS[i] / Math.max(1, target)));
  let best = 0;
  for (let i = 1; i < TARGETS.length; i++) if (distance(i) < distance(best)) best = i;
  return best;
}

/** A rate of rows per second, with a decimal while it is small. */
const perSecond = (rate: number) => (rate < 10 ? rate.toFixed(1) : compact(Math.round(rate)));

/**
 * The scoreboard of the system under test: sessions replaying and how many of them sent an event
 * lately, rows ingested a second, how far folds trail ingest, and how long this page's own read
 * takes. For users who can write the live table, a Start/Stop button and a slider for how many
 * sessions replay at once; a change applies at once: more sessions join part way through, and
 * fewer end those that joined last.
 *
 * Every replaying session is always partway through, but one between events (a person thinking,
 * a long tool run) sends nothing, so `active` (top-level sessions with an event in the `activeMs`
 * before the page's time) runs below the number replaying.
 */
export function ReplayerControls({ active, activeMs, readMs }: { active?: number; activeMs: number; readMs?: number }) {
  const [replayer, setReplayer] = useState<Replayer>();
  const [error, setError] = useState<string>();
  /** A number the slider rests on that is not saved yet. */
  const [draft, setDraft] = useState<number>();
  const [saving, setSaving] = useState(false);
  const now = useNow(1_000);
  const sliderId = useId();

  // A status read that started before a change can return after it; keep the newer settings.
  const show = useCallback((next: Replayer) => {
    setReplayer((prev) => (prev && next.revision < prev.revision ? prev : next));
    setError(undefined);
  }, []);

  useEffect(
    () =>
      pollLoop(async () => {
        try {
          show(await api<Replayer>("/api/replayer"));
        } catch (e) {
          setError(message(e));
          throw e;
        }
      }),
    [show],
  );

  const change = useCallback(
    async (body: Partial<Pick<Replayer, "running" | "activeSessions">>) => {
      setSaving(true);
      try {
        show(await api<Replayer>("/api/replayer", { method: "PUT", body: JSON.stringify(body) }));
      } catch (e) {
        setError(e instanceof ApiError && e.status === 404 ? "You cannot change the replayer." : message(e));
      } finally {
        setSaving(false);
      }
    },
    [show],
  );

  // Save the rate once the slider rests on it; a later move replaces the pending save.
  useEffect(() => {
    if (draft === undefined) return;
    const timer = setTimeout(() => {
      void change({ activeSessions: draft }).then(() => setDraft((d) => (d === draft ? undefined : d)));
    }, SETTLE_MS);
    return () => clearTimeout(timer);
  }, [draft, change]);

  if (!replayer) {
    return (
      <section className="at-replayer" aria-label="Replayer">
        <p className="at-note">{error ? `Replayer status unavailable: ${error}` : "Reading the replayer's status…"}</p>
      </section>
    );
  }

  const state = !replayer.running ? "Replayer stopped" : replayer.active ? "Replayer running" : "Replayer starting";
  const target = draft ?? replayer.activeSessions;
  const stop = nearestStop(target);
  const last = replayer.lastBatch;
  const fold = replayer.fold;
  return (
    <section className="at-replayer" aria-label="Spiral under load">
      <div className="at-replayer-status">
        <h2 className="a-section">Spiral under load</h2>
        <p className="at-section-copy">
          <span className={`app-status ${replayer.running && replayer.active ? "is-live" : "is-idle"}`}>{state}</span>
          {last && <> The last batch was ingested {ago(last.ingestedAt, now)}.</>}
        </p>
      </div>
      {replayer.canChange ? (
        <>
          <div className="at-rate">
            <label htmlFor={sliderId}>Sessions replaying at once</label>
            <input
              id={sliderId}
              type="range"
              min={0}
              max={TARGETS.length - 1}
              step={1}
              value={stop}
              aria-valuetext={`${target} sessions at once`}
              style={{ "--fill": `${(stop / (TARGETS.length - 1)) * 100}%` } as CSSProperties}
              onChange={(e) => setDraft(TARGETS[Number(e.target.value)])}
            />
            <output htmlFor={sliderId} className={draft !== undefined ? "is-pending" : undefined}>{compact(target)}</output>
            <p className="at-rate-note">Applies at once: more sessions join part way through, fewer end the newest.</p>
          </div>
          <button
            type="button"
            className={`btn btn-app at-replayer-toggle ${replayer.running ? "btn-ghost" : "btn-primary"}`}
            disabled={saving}
            onClick={() => void change({ running: !replayer.running })}
          >
            <span className="text-box-cap">{replayer.running ? "Stop" : "Start"}</span>
          </button>
        </>
      ) : (
        <p className="at-note at-rate-readonly">
          {compact(target)} sessions replaying at once. Only users who can write <span className="at-mono">observations_live_v2</span>{" "}
          can change it.
        </p>
      )}
      <dl className="at-scoreboard">
        <div>
          <dt>Sessions</dt>
          <dd>
            {active === undefined ? "–" : compact(active)}{" "}
            <small>
              of {compact(replayer.activeSessions)} replaying sent an event in the last {duration(activeMs)}
            </small>
          </dd>
        </div>
        <div>
          <dt>Ingest</dt>
          <dd>
            {perSecond(replayer.rowsPerSecond.lastMinute)} <small>rows/s, last minute</small>
          </dd>
        </div>
        <div>
          <dt>Ingest, 15 minutes</dt>
          <dd>
            {perSecond(replayer.rowsPerSecond.last15Minutes)} <small>rows/s</small>
          </dd>
        </div>
        <div>
          <dt>Freshness</dt>
          <dd>
            {fold && now - fold.measuredAt < FOLD_STALE_MS ? (
              fold.waitingBatches === 0 ? (
                "Caught up"
              ) : (
                <>
                  {duration(fold.lagMs)} <small>folds trail ingest</small>
                </>
              )
            ) : (
              "–"
            )}
          </dd>
        </div>
        <div>
          <dt>This page's read</dt>
          <dd>{readMs === undefined ? "–" : readMs < 1_000 ? `${Math.round(readMs)} ms` : `${(readMs / 1_000).toFixed(1)} s`}</dd>
        </div>
      </dl>
      {error && <p className="at-error at-replayer-error">{error}</p>}
    </section>
  );
}
