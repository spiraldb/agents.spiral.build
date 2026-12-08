import {
  AccountMenu,
  AppShell,
  LoadingScreen,
  Lockup,
  NavItem,
  NavList,
  ScopeSwitcher,
  SplashScreen,
  ThemeSwitch,
  useShellLayout,
  type IconName,
} from "@spiraldb/appkit";
import { Button, Callout, Status } from "@spiraldb/react/controls";
import { useEffect } from "react";
import { Link, Navigate, Route, Routes, useMatch, useNavigate } from "react-router-dom";

import { LiveProvider, useLive, useNow } from "./data/live.tsx";
import { isDemoProject, loadProjects, projectName, selectProject, useProjects } from "./data/projects.ts";
import { ConnectPage } from "./pages/ConnectPage.tsx";
import { ago } from "./format.ts";
import { BuiltOnSpiralPage } from "./pages/BuiltOnSpiralPage.tsx";
import { CallsPage } from "./pages/CallsPage.tsx";
import { ConversationPage } from "./pages/ConversationPage.tsx";
import { ConversationsPage } from "./pages/ConversationsPage.tsx";
import { InsightsPage } from "./pages/InsightsPage.tsx";
import { LivePage } from "./pages/LivePage.tsx";
import { ModelsPage } from "./pages/ModelsPage.tsx";
import { OverviewPage } from "./pages/OverviewPage.tsx";
import { SearchPage } from "./pages/SearchPage.tsx";
import { SessionPage } from "./pages/SessionPage.tsx";
import { SessionsPage } from "./pages/SessionsPage.tsx";
import { ToolsPage } from "./pages/ToolsPage.tsx";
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
  return <SignedIn user={state.user} organization={state.organization} />;
}

/** The app for a signed-in viewer, once it knows which Projects they can pick. */
function SignedIn({ user, organization }: { user: string; organization: string }) {
  const projects = useProjects();
  useEffect(() => {
    void loadProjects();
  }, []);
  if (projects.status === "error") {
    return (
      <SplashScreen
        title={<Lockup product={PRODUCT} size={24} />}
        lede="Watch coding agents work as their traces stream into Spiral, and play back any session."
        notices={<Callout tone="error" title="Could not read your projects">{projects.error}</Callout>}
        action={<Button variant="primary" onClick={() => void loadProjects()}>Try again</Button>}
        footer={<ThemeSwitch includeSystem />}
      />
    );
  }
  const current = projects.current;
  if (!current) return <LoadingScreen label="Reading your projects…" />;
  return (
    <LiveProvider key={current.id}>
      <AppShell
        product={PRODUCT}
        homeHref="/"
        storageKey={SIDEBAR_STORAGE_KEY}
        topbar={<ProjectSwitcher />}
        actions={
          <AccountMenu
            name={user}
            details={<span>{organization}</span>}
            onSignOut={() => void session.signOut()}
          />
        }
        navigation={
          <>
            <NavList aria-label="Main">
              <NavRow to="/overview" icon="chart-column">Overview</NavRow>
              <NavRow to="/conversations" icon="list-ordered">Conversations</NavRow>
              <NavRow to="/models" icon="compute">Models</NavRow>
              <NavRow to="/tools" icon="queue">Tools</NavRow>
              <NavRow to="/calls" icon="table">Calls</NavRow>
              <NavRow to="/live" icon="signal">Live</NavRow>
              <NavRow to="/search" icon="search">Search</NavRow>
              <NavRow to="/connect" icon="link">Connect an agent</NavRow>
              <NavRow to="/built-on-spiral" icon="spiral-logo">Built on Spiral</NavRow>
            </NavList>
            <StreamStatus />
          </>
        }
      >
        <Routes>
          <Route path="/" element={<Navigate to="/overview" replace />} />
          <Route path="/overview" element={<OverviewPage />} />
          <Route path="/conversations" element={<ConversationsPage />} />
          <Route path="/conversations/:id" element={<ConversationPage />} />
          <Route path="/models" element={<ModelsPage />} />
          <Route path="/tools" element={<ToolsPage />} />
          <Route path="/calls" element={<CallsPage />} />
          <Route path="/live" element={<LivePage />} />
          <Route path="/sessions" element={<SessionsPage />} />
          <Route path="/sessions/:id" element={<SessionPage />} />
          <Route path="/insights" element={<InsightsPage />} />
          <Route path="/search" element={<SearchPage />} />
          <Route path="/connect" element={<ConnectPage />} />
          <Route path="/built-on-spiral" element={<BuiltOnSpiralPage />} />
        </Routes>
      </AppShell>
    </LiveProvider>
  );
}

/** The Project the pages show: the replayed demo or one of the viewer's own. */
function ProjectSwitcher() {
  const { projects, current } = useProjects();
  const navigate = useNavigate();
  if (!current) return null;
  return (
    <ScopeSwitcher
      label="Project"
      icon="project"
      name={projectName(current)}
      choicesLabel="Projects"
      choices={projects.map((p) => ({ id: p.id, name: projectName(p), detail: p.isDemo ? "Read-only" : undefined }))}
      currentId={current.id}
      onSelect={(id) => {
        selectProject(id);
        navigate("/overview");
      }}
      actions={[{ label: "Connect an agent…", icon: "link", onSelect: () => navigate("/connect") }]}
    />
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
      {live.status === "live" && isDemoProject() && (
        <p className="at-ingest-note">Real coding-agent sessions from the public SWE-chat dataset, streamed live.</p>
      )}
    </div>
  );
}
