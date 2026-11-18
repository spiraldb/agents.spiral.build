import { useCallback, useEffect, useId, useState, type CSSProperties } from "react";

import { useNow } from "../data/live.tsx";
import { pollLoop } from "../data/poll.ts";
import { ago, compact } from "../format.ts";
import { ApiError, api } from "../spiral/session.ts";

/** What `/api/replayer` reports. */
interface Replayer {
  running: boolean;
  sessionsPerMinute: number;
  /** Increases with every change to the settings. */
  revision: number;
  /** Whether a backend holds the replay and has checked in within the last half minute. */
  active: boolean;
  lastBatch: { batchSeq: number; rows: number; ingestedAt: number } | null;
  rowsPerMinute: number;
  /** Whether this user may change the settings: they can write `observations_live`. */
  canChange: boolean;
}

/** The rates the slider stops at, in new sessions a minute: close together where a step matters. */
const RATES = [1, 2, 3, 5, 8, 10, 15, 20, 30, 45, 60, 90, 120];
/** How long the slider rests on a rate before it is saved. */
const SETTLE_MS = 350;

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** The index of the stop nearest `rate`, comparing ratios, as the stops grow geometrically. */
function nearestStop(rate: number): number {
  const distance = (i: number) => Math.abs(Math.log(RATES[i] / rate));
  let best = 0;
  for (let i = 1; i < RATES.length; i++) if (distance(i) < distance(best)) best = i;
  return best;
}

/**
 * The replayer's status, and for users who can write the live table, a Start/Stop button and a
 * slider for how many sessions it starts a minute. A change applies from the replayer's next batch.
 */
export function ReplayerControls() {
  const [replayer, setReplayer] = useState<Replayer>();
  const [error, setError] = useState<string>();
  /** A rate the slider rests on that is not saved yet. */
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
    async (body: Partial<Pick<Replayer, "running" | "sessionsPerMinute">>) => {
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
      void change({ sessionsPerMinute: draft }).then(() => setDraft((d) => (d === draft ? undefined : d)));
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
  const rate = draft ?? replayer.sessionsPerMinute;
  const stop = nearestStop(rate);
  const last = replayer.lastBatch;
  return (
    <section className="at-replayer" aria-label="Replayer">
      <div className="at-replayer-status">
        <h2 className="a-section">Replayer</h2>
        <p className="at-section-copy">
          <span className={`app-status ${replayer.running && replayer.active ? "is-live" : "is-idle"}`}>{state}</span>{" "}
          {compact(replayer.rowsPerMinute)} rows ingested in the last minute
          {last && <>, the last batch {ago(last.ingestedAt, now)}</>}.
        </p>
      </div>
      {replayer.canChange ? (
        <>
          <div className="at-rate">
            <label htmlFor={sliderId}>New sessions a minute</label>
            <input
              id={sliderId}
              type="range"
              min={0}
              max={RATES.length - 1}
              step={1}
              value={stop}
              aria-valuetext={`${rate} sessions a minute`}
              style={{ "--fill": `${(stop / (RATES.length - 1)) * 100}%` } as CSSProperties}
              onChange={(e) => setDraft(RATES[Number(e.target.value)])}
            />
            <output htmlFor={sliderId} className={draft !== undefined ? "is-pending" : undefined}>{rate}</output>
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
          {rate} new sessions a minute. Only users who can write <span className="at-mono">observations_live</span> can change it.
        </p>
      )}
      {error && <p className="at-error at-replayer-error">{error}</p>}
    </section>
  );
}
