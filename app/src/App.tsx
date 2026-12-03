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
import { BuiltOnSpiralPage } from "./pages/BuiltOnSpiralPage.tsx";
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
        lede="Watch coding agents work as their traces stream into Spiral, and play back any session."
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
            name={state.user}
            details={<span>{state.organization}</span>}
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
              <NavRow to="/built-on-spiral" icon="spiral-logo">Built on Spiral</NavRow>
            </NavList>
            <StreamStatus />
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
          <Route path="/built-on-spiral" element={<BuiltOnSpiralPage />} />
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

/** Whether events are arriving, at the foot of the full sidebar; a rail has no room for it. */
function StreamStatus() {
  if (useShellLayout() === "rail") return null;
  return <StreamStatusPanel />;
}

function StreamStatusPanel() {
  const live = useLive();
  const now = useNow(1_000);
  // Events become readable in steps up to a minute apart, so a quiet minute is still live.
  const fresh = live.rowsSeenAt !== undefined && now - live.rowsSeenAt < 75_000;
  let line: string;
  if (live.status === "error") line = `Reading failed: ${live.error}`;
  else if (live.status === "connecting") line = "Connecting to Spiral…";
  else if (live.rowsSeenAt === undefined) line = "Waiting for the first events…";
  else line = fresh ? "Events streaming" : "No new events";
  return (
    <div className="at-ingest">
      <Status tone={live.status === "error" ? "error" : fresh ? "live" : "idle"} role="status">{line}</Status>
      {live.rowsSeenAt !== undefined && live.status !== "error" && (
        <p className="at-ingest-project"><span>Last update</span>{ago(live.rowsSeenAt, now)}</p>
      )}
      {live.status === "live" && (
        <p className="at-ingest-note">Real coding-agent sessions from the public SWE-chat dataset, streamed live.</p>
      )}
    </div>
  );
}
