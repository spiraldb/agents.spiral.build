import { useAuth } from "@spiraldb/react/spiral";
import { NavLink, Navigate, Route, Routes } from "react-router-dom";

import { Icon, type IconName } from "./components/Icon.tsx";
import { Lockup } from "./components/Lockup.tsx";
import { ThemeSwitch } from "./components/ThemeSwitch.tsx";
import { config } from "./config.ts";
import { LiveProvider, useLive, useNow } from "./data/live.tsx";
import type { ReplayPosition } from "./data/liveStore.ts";
import { ago, sourceDate } from "./format.ts";
import { LivePage } from "./pages/LivePage.tsx";
import { SessionPage } from "./pages/SessionPage.tsx";
import { SessionsPage } from "./pages/SessionsPage.tsx";
import { ConnectionProvider, useConnectionValue } from "./spiral/connection.tsx";

const PRODUCT = "Agent Traces";

export function App() {
  const auth = useAuth();
  if (window.location.origin !== config.origin) {
    return (
      <Gate>
        <p>
          Sign-in only works at <a className="app-link" href={`${config.origin}${window.location.pathname}`}>{config.origin}</a>, the origin registered for this app.
        </p>
      </Gate>
    );
  }
  if (auth.status === "restoring") return <Gate><p>Restoring your session…</p></Gate>;
  if (auth.status !== "signed-in") {
    return (
      <Gate>
        <p>Watch coding agents work as their traces arrive in Spiral, and replay any session.</p>
        {auth.status === "error" && <p className="at-error">Sign-in failed: {String(auth.error)}</p>}
        <button type="button" className="btn btn-primary btn-app spiral-ring" onClick={() => void auth.signIn()}>
          <span className="text-box-cap">Sign in with Spiral</span>
        </button>
      </Gate>
    );
  }
  return (
    <ConnectionProvider>
      <LiveProvider>
        <Shell />
      </LiveProvider>
    </ConnectionProvider>
  );
}

function Gate({ children }: { children: React.ReactNode }) {
  return (
    <main className="app at-gate">
      <div className="dot-field at-gate-dots" aria-hidden="true" />
      <div className="at-gate-body">
        <h1 className="at-gate-title"><Lockup product={PRODUCT} /></h1>
        {children}
      </div>
    </main>
  );
}

function Shell() {
  const { signOut } = useAuth();
  return (
    <div className="app app-shell at-shell">
      <header className="app-topbar">
        <div className="app-topbar-brand"><Lockup product={PRODUCT} /></div>
        <div className="app-topbar-end">
          <ThemeSwitch />
          <button type="button" className="btn btn-ghost btn-app" onClick={() => void signOut()}>
            <span className="text-box-cap">Sign out</span>
          </button>
        </div>
      </header>
      <nav className="app-sidebar" aria-label="Main">
        <NavRow to="/live" icon="offline_bolt">Live</NavRow>
        <NavRow to="/sessions" icon="view_list">Sessions</NavRow>
        <IngestStatus />
      </nav>
      <main className="app-main">
        <Routes>
          <Route path="/" element={<Navigate to="/live" replace />} />
          <Route path="/live" element={<LivePage />} />
          <Route path="/sessions" element={<SessionsPage />} />
          <Route path="/sessions/:id" element={<SessionPage />} />
        </Routes>
      </main>
    </div>
  );
}

/** A sidebar row; NavLink marks the current page with `aria-current="page"`, which AppNav styles. */
function NavRow({ to, icon, children }: { to: string; icon: IconName; children: string }) {
  return (
    <NavLink to={to} className="app-nav-row">
      <Icon name={icon} />
      <span>{children}</span>
    </NavLink>
  );
}

function IngestStatus() {
  const live = useLive();
  const { error } = useConnectionValue() as { error?: unknown };
  const now = useNow(1_000);
  // Each table folds about once a minute, so rows arrive in steps that far apart.
  const fresh = live.rowsSeenAt !== undefined && now - live.rowsSeenAt < 75_000;
  let line: string;
  if (error) line = `Cannot reach Spiral: ${String(error)}`;
  else if (live.status === "error") line = `Reading failed: ${live.error}`;
  else if (live.status === "waiting") line = "Waiting for the replayer to create the live tables.";
  else if (live.status === "connecting") line = "Connecting to Spiral…";
  else if (live.rowsSeenAt === undefined) line = "Following main. Waiting for the next fold.";
  else line = `Rows folded ${ago(live.rowsSeenAt, now)}`;
  const failed = Boolean(error) || live.status === "error";
  const tone = failed ? "is-error" : fresh ? "is-live" : "is-idle";
  return (
    <div className="at-ingest">
      <p className={`app-status ${tone}`} role="status">{line}</p>
      {live.replay && <ReplayNote replay={live.replay} />}
      <p className="at-ingest-project"><span>Project</span>{config.projectId}</p>
    </div>
  );
}

/** The live tables are a replay: say how it repeats sessions and where in the source it is. */
function ReplayNote({ replay }: { replay: ReplayPosition }) {
  return (
    <p className="at-ingest-replay">
      A live replay of SWE-chat, in pass {replay.pass}. Each pass starts every recorded session again under a new ID,
      {" "}{replay.sessionsPerMinute} a minute, at its original pace for its first {Math.round(replay.realtimeMs / 60_000)} minutes.
      {" "}This pass is replaying what SWE-chat recorded around {sourceDate(replay.sourceTime)} UTC.
    </p>
  );
}
