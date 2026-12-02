import {
  AppShell,
  LoadingScreen,
  Lockup,
  NavItem,
  NavList,
  SplashScreen,
  ThemeSwitch,
  useAppearancePreference,
  type AppearancePreference,
  type IconName,
} from "@spiraldb/appkit";
import { Button, Callout, Menu, Status } from "@spiraldb/react/controls";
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
        actions={<AccountMenu user={state.user} organization={state.organization} />}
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

const THEMES: Record<AppearancePreference, string> = { system: "System", light: "Light", dark: "Dark" };

/**
 * Who is signed in and to which Organization, the theme, and signing out: the shape of appkit's
 * coming AccountMenu, so the app can move to it when it ships.
 */
function AccountMenu({ user, organization }: { user: string; organization: string }) {
  const appearance = useAppearancePreference();
  return (
    <Menu.Root>
      <Menu.Trigger asChild>
        <button type="button" className="at-account" aria-label={`Account menu for ${user}`}>
          <span aria-hidden="true">{user.trim().charAt(0).toUpperCase()}</span>
        </button>
      </Menu.Trigger>
      <Menu.Content side="bottom" align="end">
        <div className="at-account-header">
          <span className="at-account-name">{user}</span>
          <span className="at-account-organization">{organization}</span>
        </div>
        {appearance && (
          <>
            <Menu.Separator />
            <Menu.Label>Theme</Menu.Label>
            <Menu.RadioGroup value={appearance.preference} onValueChange={(value) => appearance.setPreference(value as AppearancePreference)}>
              {(Object.keys(THEMES) as AppearancePreference[]).map((choice) => (
                <Menu.RadioItem key={choice} value={choice}>{THEMES[choice]}</Menu.RadioItem>
              ))}
            </Menu.RadioGroup>
          </>
        )}
        <Menu.Separator />
        <Menu.Item onSelect={() => void session.signOut()}>Sign out</Menu.Item>
      </Menu.Content>
    </Menu.Root>
  );
}

/** Whether rows are arriving, at the foot of the sidebar. */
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
  return (
    <div className="at-ingest">
      <Status tone={live.status === "error" ? "error" : fresh ? "live" : "idle"} role="status">{line}</Status>
      {live.status === "live" && (
        <p className="at-ingest-note">
          A live replay of SWE-chat. Every session plays a recorded one again under a new ID, its events spread over 30 minutes.
        </p>
      )}
      <p className="at-ingest-project"><span>Project</span>{project}</p>
    </div>
  );
}
