import { Button, Field, Slider, Status } from "@spiraldb/react/controls";
import { useCallback, useEffect, useState } from "react";

import { useNow } from "../data/live.tsx";
import { pollLoop } from "../data/poll.ts";
import { compact, duration } from "../format.ts";
import { ApiError, api } from "../spiral/session.ts";
import { projectApi } from "../data/projects.ts";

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
  /** Whether this user may change the settings: they can write `events`. */
  canChange: boolean;
}

/** The numbers of sessions replaying at once the slider stops at: close together where a step matters. */
const TARGETS = [25, 50, 100, 200, 300, 500, 750, 1000, 2000, 3000, 5000, 10_000, 20_000, 30_000, 50_000, 100_000];
/** A fold measurement older than this says nothing about now. */
const FOLD_STALE_MS = 60_000;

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
 * The load Spiral is under, in a customer's terms: concurrent sessions and how many of them sent an
 * event lately, events a second, how far readable data trails the newest events, and how long this
 * page's own query takes. Users who can write the live table also get the load generator, folded
 * away so a demo's screen shows only the numbers: a slider for how many sessions replay at once,
 * which applies at once (more sessions join part way through, fewer end those that joined last),
 * and a Start/Pause button.
 *
 * Every replaying session is always partway through, but one between events (a person thinking,
 * a long tool run) sends nothing, so `active` (top-level sessions with an event in the `activeMs`
 * before the page's time) runs below the number replaying.
 */
export function ReplayerControls({ active, activeMs, readMs }: { active?: number; activeMs: number; readMs?: number }) {
  const [replayer, setReplayer] = useState<Replayer>();
  const [error, setError] = useState<string>();
  /** The number the slider is on while it is dragged or saved. */
  const [draft, setDraft] = useState<number>();
  const [saving, setSaving] = useState(false);
  const now = useNow(1_000);

  // A status read that started before a change can return after it; keep the newer settings.
  const show = useCallback((next: Replayer) => {
    setReplayer((prev) => (prev && next.revision < prev.revision ? prev : next));
    setError(undefined);
  }, []);

  useEffect(
    () =>
      pollLoop(async () => {
        try {
          show(await api<Replayer>(projectApi("/replayer")));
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
        show(await api<Replayer>(projectApi("/replayer"), { method: "PUT", body: JSON.stringify(body) }));
      } catch (e) {
        setError(e instanceof ApiError && e.status === 404 ? "You cannot change the load generator." : message(e));
      } finally {
        setSaving(false);
      }
    },
    [show],
  );

  // Save once a drag or key press ends. Saves can overlap; `show` keeps the newest revision.
  const save = useCallback(
    (activeSessions: number) => {
      setDraft(activeSessions);
      void change({ activeSessions }).then(() => setDraft((d) => (d === activeSessions ? undefined : d)));
    },
    [change],
  );

  if (!replayer) {
    return (
      <section className="at-replayer" aria-label="Spiral at scale">
        <p className="at-note">{error ? `Live load unavailable: ${error}` : "Reading the live load…"}</p>
      </section>
    );
  }

  const state = !replayer.running ? "Paused" : replayer.active ? "Streaming" : "Starting";
  const target = draft ?? replayer.activeSessions;
  const stop = nearestStop(target);
  const fold = replayer.fold;
  return (
    <section className="at-replayer" aria-label="Spiral at scale">
      <div className="at-replayer-status">
        <h2 className="at-replayer-title">Spiral at scale</h2>
        <p className="at-note">
          <Status tone={replayer.running && replayer.active ? "live" : "idle"}>{state}</Status>
        </p>
      </div>
      {replayer.canChange && (
        <details className="at-load-generator">
          <summary>Load generator</summary>
          <div className="at-load-generator-controls">
            <Field className="at-rate" label="Concurrent sessions" hint="Changes apply at once.">
              <div className="at-rate-control">
                <Slider
                  min={0}
                  max={TARGETS.length - 1}
                  value={stop}
                  format={(i) => `${TARGETS[i]} concurrent sessions`}
                  // A drag that ends where it started commits nothing, so back on the saved stop there is no draft.
                  onValueChange={(i) => setDraft(i === nearestStop(replayer.activeSessions) ? undefined : TARGETS[i])}
                  onValueCommit={(i) => save(TARGETS[i])}
                />
                <output aria-hidden="true" className={draft !== undefined ? "is-pending" : undefined}>{compact(target)}</output>
              </div>
            </Field>
            <Button
              className="at-replayer-toggle"
              variant={replayer.running ? "secondary" : "primary"}
              disabled={saving}
              onClick={() => void change({ running: !replayer.running })}
            >
              {replayer.running ? "Pause" : "Start"}
            </Button>
          </div>
        </details>
      )}
      <dl className="at-scoreboard">
        <div>
          <dt>Concurrent sessions</dt>
          <dd>{compact(replayer.activeSessions)}</dd>
        </div>
        <div>
          <dt>Sent an event, last {duration(activeMs)}</dt>
          <dd>{active === undefined ? "–" : compact(active)}</dd>
        </div>
        <div>
          <dt>Events, last minute</dt>
          <dd>
            {perSecond(replayer.rowsPerSecond.lastMinute)} <small>per second</small>
          </dd>
        </div>
        <div>
          <dt>Events, 15 minutes</dt>
          <dd>
            {perSecond(replayer.rowsPerSecond.last15Minutes)} <small>per second</small>
          </dd>
        </div>
        <div>
          <dt>Freshness</dt>
          <dd>
            {fold && now - fold.measuredAt < FOLD_STALE_MS
              ? fold.waitingBatches === 0
                ? "Up to date"
                : <>{duration(fold.lagMs)} <small>behind</small></>
              : "–"}
          </dd>
        </div>
        <div>
          <dt>This page's query</dt>
          <dd>{readMs === undefined ? "–" : readMs < 1_000 ? `${Math.round(readMs)} ms` : `${(readMs / 1_000).toFixed(1)} s`}</dd>
        </div>
      </dl>
      {error && <p className="at-error at-replayer-error">{error}</p>}
    </section>
  );
}
