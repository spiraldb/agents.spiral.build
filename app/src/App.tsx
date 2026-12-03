import {
  AccountMenu,
  AppShell,
  LoadingScreen,
  Lockup,
  NavItem,
  NavList,
  SplashScreen,
  ThemeSwitch,
  useShellLayout,
  type IconName,
} from "@spiraldb/appkit";
import { Button, Callout, Status } from "@spiraldb/react/controls";
import { Link, Navigate, Route, Routes, useMatch } from "react-router-dom";

import { LiveProvider, useLive, useNow } from "./data/live.tsx";
import { ago } from "./format.ts";
import { InsightsPage } from "./pages/InsightsPage.tsx";
import { LivePage } from "./pages/LivePage.tsx";
import { SearchPage } from "./pages/SearchPage.tsx";
import { SessionPage } from "./pages/SessionPage.tsx";
import { SessionsPage } from "./pages/SessionsPage.tsx";
import { session, useSession } from "./spiral/session.ts";

const PRODUCT = "Agents";
const SIDEBAR_STORAGE_KEY = "agent-traces.sidebar";

export function App() {
  const state = useSession();
  if (state.status === "restoring") return <LoadingScreen label="Restoring your session…" />;
  if (state.status !== "signed-in") {
    return (
      <SplashScreen
        title={<Lockup product={PRODUCT} size={24} />}
        lede="Watch coding agents work as their traces arrive in Spiral, and replay any session."
        notices={state.error ? <Callout tone="error" title="Sign-in failed">{state.error}</Callout> : undefined}
        action={<Button variant="primary" onClick={() => session.signIn()}>Sign in with Spiral</Button>}
        footer={<ThemeSwitch includeSystem />}
      />
    );
  }
  return (
    <LiveProvider>
      <AppShell
        product={PRODUCT}
        homeHref="/"
        storageKey={SIDEBAR_STORAGE_KEY}
        actions={
          <AccountMenu
            name={state.userName ?? "Signed in with Spiral"}
            details={state.organizationName ? <span>{state.organizationName}</span> : undefined}
            onSignOut={() => void session.signOut()}
          />
        }
        navigation={
          <>
            <NavList aria-label="Main">
              <NavRow to="/live" icon="signal">Live</NavRow>
              <NavRow to="/sessions" icon="list-ordered">Sessions</NavRow>
              <NavRow to="/insights" icon="chart-column">Insights</NavRow>
              <NavRow to="/search" icon="search">Search</NavRow>
            </NavList>
            <IngestStatus project={state.project} />
          </>
        }
      >
        <Routes>
          <Route path="/" element={<Navigate to="/live" replace />} />
          <Route path="/live" element={<LivePage />} />
          <Route path="/sessions" element={<SessionsPage />} />
          <Route path="/sessions/:id" element={<SessionPage />} />
          <Route path="/insights" element={<InsightsPage />} />
          <Route path="/search" element={<SearchPage />} />
        </Routes>
      </AppShell>
    </LiveProvider>
  );
}

/** A sidebar item, current on its page and the pages under it, such as a session under Sessions. */
function NavRow({ to, icon, children }: { to: string; icon: IconName; children: string }) {
  const current = useMatch({ path: to, end: false }) !== null;
  return (
    <NavItem icon={icon} current={current} asChild>
      <Link to={to}>{children}</Link>
    </NavItem>
  );
}

/** Whether rows are arriving, at the foot of the full sidebar; a rail has no room for it. */
function IngestStatus({ project }: { project: string }) {
  if (useShellLayout() === "rail") return null;
  return <IngestStatusPanel project={project} />;
}

function IngestStatusPanel({ project }: { project: string }) {
  const live = useLive();
  const now = useNow(1_000);
  // Each table folds about once a minute, so rows arrive in steps that far apart.
  const fresh = live.rowsSeenAt !== undefined && now - live.rowsSeenAt < 75_000;
  let line: string;
  if (live.status === "error") line = `Reading failed: ${live.error}`;
  else if (live.status === "connecting") line = "Connecting to Spiral…";
  else if (live.rowsSeenAt === undefined) line = "Following main. Waiting for the next fold.";
  else line = fresh ? "Rows arriving" : "No new rows";
  return (
    <div className="at-ingest">
      <Status tone={live.status === "error" ? "error" : fresh ? "live" : "idle"} role="status">{line}</Status>
      {live.rowsSeenAt !== undefined && live.status !== "error" && (
        <p className="at-ingest-project"><span>Last fold</span>{ago(live.rowsSeenAt, now)}</p>
      )}
      {live.status === "live" && (
        <p className="at-ingest-note">
          A live replay of SWE-chat. Every session plays a recorded one again under a new ID, its events spread over 30 minutes.
        </p>
      )}
      <p className="at-ingest-project"><span>Project</span>{project}</p>
    </div>
  );
}
