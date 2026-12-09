import {
  AccountMenu,
  AppShell,
  LoadingScreen,
  Lockup,
  NavItem,
  NavLabel,
  NavList,
  ScopeSwitcher,
  SplashScreen,
  ThemeSwitch,
  type IconName,
} from "@spiraldb/appkit";
import { Button, Callout } from "@spiraldb/react/controls";
import { useEffect } from "react";
import { Link, Navigate, Route, Routes, useMatch, useNavigate } from "react-router-dom";

import { loadProjects, projectName, selectProject, useProjects } from "./data/projects.ts";
import { ConnectPage } from "./pages/ConnectPage.tsx";
import { BuiltOnSpiralPage } from "./pages/BuiltOnSpiralPage.tsx";
import { CallsPage } from "./pages/CallsPage.tsx";
import { ConversationPage } from "./pages/ConversationPage.tsx";
import { ConversationsPage } from "./pages/ConversationsPage.tsx";
import { LoadGeneratorPage } from "./pages/LoadGeneratorPage.tsx";
import { ModelsPage } from "./pages/ModelsPage.tsx";
import { OverviewPage } from "./pages/OverviewPage.tsx";
import { ToolsPage } from "./pages/ToolsPage.tsx";
import { session, useSession, type SessionState } from "./spiral/session.ts";

const PRODUCT = "Agents";
const SIDEBAR_STORAGE_KEY = "agent-traces.sidebar";
const LEDE = "See what your coding agents do, from the OpenTelemetry logs they send to Spiral.";

export function App() {
  const state = useSession();
  if (state.status === "restoring") return <LoadingScreen label="Restoring your session…" />;
  if (state.status !== "signed-in") {
    return (
      <SplashScreen
        title={<Lockup product={PRODUCT} size={24} />}
        lede={LEDE}
        notices={state.error ? <Callout tone="error" title="Sign-in failed">{state.error}</Callout> : undefined}
        action={<Button variant="primary" onClick={() => session.signIn()}>Sign in with Spiral</Button>}
        footer={<ThemeSwitch includeSystem />}
      />
    );
  }
  return <SignedIn account={state} />;
}

/**
 * The app for a signed-in viewer, once it knows which Projects they can pick. Its administrators,
 * members of the Organization that publishes it, also get the Admin pages.
 */
function SignedIn({ account }: { account: Extract<SessionState, { status: "signed-in" }> }) {
  const { isAdmin } = account;
  const projects = useProjects();
  useEffect(() => {
    void loadProjects();
  }, []);
  if (projects.status === "error") {
    return (
      <SplashScreen
        title={<Lockup product={PRODUCT} size={24} />}
        lede={LEDE}
        notices={<Callout tone="error" title="Could not read your projects">{projects.error}</Callout>}
        action={<Button variant="primary" onClick={() => void loadProjects()}>Try again</Button>}
        footer={<ThemeSwitch includeSystem />}
      />
    );
  }
  const current = projects.current;
  if (!current) return <LoadingScreen label="Reading your projects…" />;
  return (
    <AppShell
      key={current.id}
      product={PRODUCT}
      homeHref="/"
      storageKey={SIDEBAR_STORAGE_KEY}
      topbar={<ProjectSwitcher />}
      actions={
        <AccountMenu
          name={account.name ?? account.email ?? "Signed in"}
          details={account.name && account.email ? <span>{account.email}</span> : undefined}
          userId={account.user}
          picture={account.picture}
          organization={{ id: account.organization, name: account.organizationName, avatarUrl: account.organizationAvatarUrl }}
          onSwitchOrganization={() => session.signIn(window.location.pathname, "select_account")}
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
            <NavRow to="/connect" icon="link">Connect an agent</NavRow>
            <NavRow to="/built-on-spiral" icon="spiral-logo">Built on Spiral</NavRow>
          </NavList>
          {isAdmin && (
            <>
              <NavLabel>Admin</NavLabel>
              <NavList aria-label="Admin">
                <NavRow to="/admin/load-generator" icon="workload">Load generator</NavRow>
              </NavList>
            </>
          )}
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
        <Route path="/connect" element={<ConnectPage />} />
        <Route path="/built-on-spiral" element={<BuiltOnSpiralPage />} />
        {isAdmin && <Route path="/admin/load-generator" element={<LoadGeneratorPage />} />}
        <Route path="*" element={<Navigate to="/overview" replace />} />
      </Routes>
    </AppShell>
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

/** A sidebar item, current on its page and the pages under it, such as a conversation under Conversations. */
function NavRow({ to, icon, children }: { to: string; icon: IconName; children: string }) {
  const current = useMatch({ path: to, end: false }) !== null;
  return (
    <NavItem icon={icon} current={current} asChild>
      <Link to={to}>{children}</Link>
    </NavItem>
  );
}
