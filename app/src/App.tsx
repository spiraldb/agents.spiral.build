import { NavLink, Navigate, Route, Routes } from "react-router-dom";

import { Icon, type IconName } from "./components/Icon.tsx";
import { Lockup } from "./components/Lockup.tsx";
import { ThemeSwitch } from "./components/ThemeSwitch.tsx";
import { LiveProvider, useLive, useNow } from "./data/live.tsx";
import { ago } from "./format.ts";
import { InsightsPage } from "./pages/InsightsPage.tsx";
import { LivePage } from "./pages/LivePage.tsx";
import { SearchPage } from "./pages/SearchPage.tsx";
import { SessionPage } from "./pages/SessionPage.tsx";
import { SessionsPage } from "./pages/SessionsPage.tsx";
import { session, useSession } from "./spiral/session.ts";

const PRODUCT = "Agent Traces";

export function App() {
  const state = useSession();
  if (state.status === "restoring") return <Gate><p>Restoring your session…</p></Gate>;
  if (state.status !== "signed-in") {
    return (
      <Gate>
        <p>Watch coding agents work as their traces arrive in Spiral, and replay any session.</p>
        {state.error && <p className="at-error">Sign-in failed: {state.error}</p>}
        <button type="button" className="btn btn-primary btn-app spiral-ring" onClick={() => session.signIn()}>
          <span className="text-box-cap">Sign in with Spiral</span>
        </button>
      </Gate>
    );
  }
  return (
    <LiveProvider>
      <Shell project={state.project} />
    </LiveProvider>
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

function Shell({ project }: { project: string }) {
  return (
    <div className="app app-shell at-shell">
      <header className="app-topbar">
        <div className="app-topbar-brand"><Lockup product={PRODUCT} /></div>
        <div className="app-topbar-end">
          <ThemeSwitch />
          <button type="button" className="btn btn-ghost btn-app" onClick={() => void session.signOut()}>
            <span className="text-box-cap">Sign out</span>
          </button>
        </div>
      </header>
      <nav className="app-sidebar" aria-label="Main">
        <NavRow to="/live" icon="offline_bolt">Live</NavRow>
        <NavRow to="/sessions" icon="view_list">Sessions</NavRow>
        <NavRow to="/insights" icon="bar_chart">Insights</NavRow>
        <NavRow to="/search" icon="search">Search</NavRow>
        <IngestStatus project={project} />
      </nav>
      <main className="app-main">
        <Routes>
          <Route path="/" element={<Navigate to="/live" replace />} />
          <Route path="/live" element={<LivePage />} />
          <Route path="/sessions" element={<SessionsPage />} />
          <Route path="/sessions/:id" element={<SessionPage />} />
          <Route path="/insights" element={<InsightsPage />} />
          <Route path="/search" element={<SearchPage />} />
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

function IngestStatus({ project }: { project: string }) {
  const live = useLive();
  const now = useNow(1_000);
  // Each table folds about once a minute, so rows arrive in steps that far apart.
  const fresh = live.rowsSeenAt !== undefined && now - live.rowsSeenAt < 75_000;
  let line: string;
  if (live.status === "error") line = `Reading failed: ${live.error}`;
  else if (live.status === "connecting") line = "Connecting to Spiral…";
  else if (live.rowsSeenAt === undefined) line = "Following main. Waiting for the next fold.";
  else line = `Rows folded ${ago(live.rowsSeenAt, now)}`;
  const failed = live.status === "error";
  const tone = failed ? "is-error" : fresh ? "is-live" : "is-idle";
  return (
    <div className="at-ingest">
      <p className={`app-status ${tone}`} role="status">{line}</p>
      {live.replayPass !== undefined && <ReplayNote pass={live.replayPass} />}
      <p className="at-ingest-project"><span>Project</span>{project}</p>
    </div>
  );
}

/** The live table is a replay: say how it repeats sessions. */
function ReplayNote({ pass }: { pass: number }) {
  return (
    <p className="at-ingest-replay">
      A live replay of SWE-chat, in pass {pass}. Each pass starts every recorded session again under a new ID.
    </p>
  );
}
