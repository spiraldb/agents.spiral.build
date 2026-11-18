import { useCallback, useEffect, useId, useState, type CSSProperties } from "react";

import { useNow } from "../data/live.tsx";
import { pollLoop } from "../data/poll.ts";
import { ago, compact, duration } from "../format.ts";
import { ApiError, api } from "../spiral/session.ts";

/** What `/api/replayer` reports. */
interface Replayer {
  running: boolean;
  sessionsPerMinute: number;
  /** Sessions replaying at once once the rate has held for a session's length. */
  activeSessions: number;
  /** How long a replayed session lasts on average, its pauses capped at a minute. */
  sessionMinutes: number;
  /** Increases with every change to the settings. */
  revision: number;
  /** Whether a backend holds the replay and has checked in within the last half minute. */
  active: boolean;
  lastBatch: { batchSeq: number; rows: number; ingestedAt: number } | null;
  rowsPerMinute: number;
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

/**
 * The replayer's status, and for users who can write the live table, a Start/Stop button and a
 * slider for how many sessions replay at once. The backend turns that into a rate of starting
 * sessions, from how long a replayed session lasts; a change applies to sessions that start after
 * it, so the number settles over a session's length.
 */
export function ReplayerControls() {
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

  const state = !replayer.running ? "Stopped" : replayer.active ? "Running" : "Starting";
  const target = draft ?? replayer.activeSessions;
  const stop = nearestStop(target);
  const startsPerMinute = target / replayer.sessionMinutes;
  const last = replayer.lastBatch;
  const fold = replayer.fold;
  return (
    <section className="at-replayer" aria-label="Replayer">
      <div className="at-replayer-status">
        <h2 className="a-section">Replayer</h2>
        <p className="at-section-copy">
          <span className={`app-status ${replayer.running && replayer.active ? "is-live" : "is-idle"}`}>{state}</span>{" "}
          {compact(replayer.rowsPerMinute)} rows ingested in the last minute
          {last && <>, the last batch {ago(last.ingestedAt, now)}</>}.
          {fold && now - fold.measuredAt < FOLD_STALE_MS && (
            <>
              {" "}
              {fold.waitingBatches === 0
                ? "Folds have reached every ingested batch."
                : `Folds trail ingest by ${duration(fold.lagMs)}, ${fold.waitingBatches} ${fold.waitingBatches === 1 ? "batch" : "batches"} waiting.`}
            </>
          )}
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
            <p className="at-rate-note">
              Starts {startsPerMinute < 10 ? startsPerMinute.toFixed(1) : Math.round(startsPerMinute)} sessions a minute; a
              replayed session lasts {Math.round(replayer.sessionMinutes)} min on average.
            </p>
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
          {compact(target)} sessions replaying at once. Only users who can write <span className="at-mono">observations_live</span>{" "}
          can change it.
        </p>
      )}
      {error && <p className="at-error at-replayer-error">{error}</p>}
    </section>
  );
}
