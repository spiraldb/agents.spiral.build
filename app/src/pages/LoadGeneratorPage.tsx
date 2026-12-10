import { Page } from "@spiraldb/appkit";
import { Button, Callout, Field, Skeleton, Slider, Status } from "@spiraldb/react/controls";
import { useCallback, useEffect, useState } from "react";
import { Link } from "react-router-dom";

import { pollLoop } from "../data/poll.ts";
import { demoApi, projectPath, useProjects } from "../data/projects.ts";
import { compact } from "../format.ts";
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
  lastRound: { round: number; records: number; recordedAt: number } | null;
  /** Records the OTLP endpoint accepted per second, over the last minute and the last 15 minutes. */
  recordsPerSecond: { lastMinute: number; last15Minutes: number };
  /** Whether this user may change the settings: they can write `events`. */
  canChange: boolean;
}

/** The numbers of sessions replaying at once the slider stops at: close together where a step matters. */
const TARGETS = [25, 50, 100, 200, 300, 500, 750, 1000, 2000, 3000, 5000, 10_000, 20_000, 30_000, 50_000, 100_000];
/** The replayer records a round every 10 seconds. */
const READ_EVERY_MS = 5_000;

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** The index of the stop nearest `target`, comparing ratios, as the stops grow geometrically. */
function nearestStop(target: number): number {
  const distance = (i: number) => Math.abs(Math.log(TARGETS[i] / Math.max(1, target)));
  let best = 0;
  for (let i = 1; i < TARGETS.length; i++) if (distance(i) < distance(best)) best = i;
  return best;
}

/** A rate per second, with a decimal while it is small. */
const perSecond = (rate: number) => (rate < 10 ? rate.toFixed(1) : compact(Math.round(rate)));

/**
 * The demo's load generator, for the app's administrators: how many replayed sessions export to
 * the demo at once, and the log records the OTLP endpoint accepted from them. Those who can write
 * the demo's `events` also get a slider for the number of sessions, which applies at once (more
 * sessions join part way through, fewer end those that joined last), and a Start/Pause button.
 */
export function LoadGeneratorPage() {
  const demo = useProjects().projects.find((p) => p.isDemo);
  const [replayer, setReplayer] = useState<Replayer>();
  const [error, setError] = useState<string>();
  /** The number the slider is on while it is dragged or saved. */
  const [draft, setDraft] = useState<number>();
  const [saving, setSaving] = useState(false);

  // A status read that started before a change can return after it; keep the newer settings.
  const show = useCallback((next: Replayer) => {
    setReplayer((prev) => (prev && next.revision < prev.revision ? prev : next));
    setError(undefined);
  }, []);

  useEffect(
    () =>
      pollLoop(
        async () => {
          try {
            show(await api<Replayer>(demoApi("/replayer")));
          } catch (e) {
            setError(message(e));
            throw e;
          }
        },
        { minIntervalMs: READ_EVERY_MS },
      ),
    [show],
  );

  const change = useCallback(
    async (body: Partial<Pick<Replayer, "running" | "activeSessions">>) => {
      setSaving(true);
      try {
        show(await api<Replayer>(demoApi("/replayer"), { method: "PUT", body: JSON.stringify(body) }));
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

  const description =
    "Sessions from the public SWE-chat dataset, replayed as Claude Code and Codex sending their OpenTelemetry logs to Sample data, as connected agents do.";
  if (!replayer) {
    return (
      <Page layout="document" title="Load generator" description={description}>
        {error ? (
          <Callout tone="error" title="The load generator is unavailable">{error}</Callout>
        ) : (
          <dl className="at-scoreboard" aria-busy="true">
            {["Concurrent sessions", "Log records, last minute", "Log records, 15 minutes"].map((term) => (
              <div key={term}>
                <dt>{term}</dt>
                <dd><Skeleton width="64px" className="at-skeleton-figure" /></dd>
              </div>
            ))}
          </dl>
        )}
      </Page>
    );
  }

  const state = !replayer.running ? "Paused" : replayer.active ? "Sending" : "Starting";
  const target = draft ?? replayer.activeSessions;
  const stop = nearestStop(target);
  return (
    <Page
      layout="document"
      title="Load generator"
      description={description}
      actions={<Status tone={replayer.running && replayer.active ? "live" : "idle"}>{state}</Status>}
    >
      <dl className="at-scoreboard">
        <div>
          <dt>Concurrent sessions</dt>
          <dd>{compact(replayer.activeSessions)}</dd>
        </div>
        <div>
          <dt>Log records, last minute</dt>
          <dd>
            {perSecond(replayer.recordsPerSecond.lastMinute)} <small>per second</small>
          </dd>
        </div>
        <div>
          <dt>Log records, 15 minutes</dt>
          <dd>
            {perSecond(replayer.recordsPerSecond.last15Minutes)} <small>per second</small>
          </dd>
        </div>
      </dl>
      <p className="at-note">
        The replay writes to Sample data, not to the Project this page opened in
        {demo && (
          <>
            : <Link to={projectPath("/sessions", demo.id)}>open its sessions</Link>
          </>
        )}
        . A deploy or restart pauses it until it is started again.
      </p>
      {replayer.canChange && (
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
      )}
      {error && <p className="at-error">{error}</p>}
    </Page>
  );
}
