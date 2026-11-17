import { useCallback, useEffect, useState, type FormEvent } from "react";

import { ago, compact } from "../format.ts";
import { ApiError, api } from "../spiral/session.ts";
import { useNow } from "../data/live.tsx";

/** What `/api/replayer` reports. */
interface Replayer {
  running: boolean;
  sessionsPerMinute: number;
  realtimeMinutes: number;
  revision: number;
  /** Whether a backend holds the replay and has checked in within the last half minute. */
  active: boolean;
  lastBatch: { batchSeq: number; rows: number; ingestedAt: number } | null;
  rowsPerMinute: number;
  /** Whether this user may change the settings: they can write `observations_live`. */
  canChange: boolean;
}

const POLL_MS = 5_000;

/**
 * The replayer's status, and for users who can write the live table, its controls. A change
 * applies from the replayer's next batch, within one batch interval.
 */
export function ReplayerControls() {
  const [replayer, setReplayer] = useState<Replayer>();
  const [error, setError] = useState<string>();
  const [rate, setRate] = useState("");
  const [realtime, setRealtime] = useState("");
  const [saving, setSaving] = useState(false);
  const now = useNow(1_000);

  const show = useCallback((next: Replayer) => {
    setReplayer(next);
    setError(undefined);
  }, []);

  useEffect(() => {
    let stopped = false;
    const poll = () =>
      api<Replayer>("/api/replayer").then(
        (next) => !stopped && show(next),
        (e: unknown) => !stopped && setError(e instanceof Error ? e.message : String(e)),
      );
    void poll();
    const timer = setInterval(poll, POLL_MS);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
  }, [show]);

  // Start the inputs from the saved settings, and follow them until the user edits one.
  const savedRate = replayer ? String(replayer.sessionsPerMinute) : "";
  const savedRealtime = replayer ? String(replayer.realtimeMinutes) : "";
  useEffect(() => setRate(savedRate), [savedRate]);
  useEffect(() => setRealtime(savedRealtime), [savedRealtime]);

  const change = async (body: Partial<Pick<Replayer, "running" | "sessionsPerMinute" | "realtimeMinutes">>) => {
    setSaving(true);
    try {
      show(await api<Replayer>("/api/replayer", { method: "PUT", body: JSON.stringify(body) }));
    } catch (e) {
      setError(e instanceof ApiError && e.status === 404 ? "You cannot change the replayer." : String(e));
    } finally {
      setSaving(false);
    }
  };

  const submit = (event: FormEvent) => {
    event.preventDefault();
    void change({ sessionsPerMinute: Number(rate), realtimeMinutes: Number(realtime) });
  };

  if (!replayer) return <p className="at-note">{error ? `Replayer status unavailable: ${error}` : "Reading the replayer's status…"}</p>;

  const state = !replayer.running ? "Stopped" : replayer.active ? "Running" : "Starting";
  const last = replayer.lastBatch;
  const edited = rate !== savedRate || realtime !== savedRealtime;
  return (
    <section className="at-section at-replayer" aria-label="Replayer">
      <div className="at-section-head">
        <div>
          <h2 className="a-section">Replayer</h2>
          <p className="at-section-copy">
            <span className={`app-status ${replayer.running && replayer.active ? "is-live" : "is-idle"}`}>{state}</span>
            {" "}{compact(replayer.rowsPerMinute)} rows ingested in the last minute
            {last && <>; batch {last.batchSeq} ({compact(last.rows)} rows) ingested {ago(last.ingestedAt, now)}</>}.
          </p>
        </div>
        {replayer.canChange && (
          <button
            type="button"
            className={`btn btn-app ${replayer.running ? "btn-ghost" : "btn-primary"}`}
            disabled={saving}
            onClick={() => void change({ running: !replayer.running })}
          >
            <span className="text-box-cap">{replayer.running ? "Stop" : "Start"}</span>
          </button>
        )}
      </div>
      {replayer.canChange ? (
        <form className="at-replayer-form" onSubmit={submit}>
          <label>
            Sessions per minute
            <input type="number" min="0.1" max="600" step="any" value={rate} onChange={(e) => setRate(e.target.value)} />
          </label>
          <label>
            Original pace for the first (minutes)
            <input type="number" min="0" max="1440" step="any" value={realtime} onChange={(e) => setRealtime(e.target.value)} />
          </label>
          <button type="submit" className="btn btn-app btn-ghost" disabled={saving || !edited}>
            <span className="text-box-cap">Apply</span>
          </button>
        </form>
      ) : (
        <p className="at-note">
          {replayer.sessionsPerMinute} sessions a minute, each at its original pace for its first {replayer.realtimeMinutes} minutes.
          Only users who can write <span className="at-mono">observations_live</span> can change the replayer.
        </p>
      )}
      {error && <p className="at-error">{error}</p>}
    </section>
  );
}
