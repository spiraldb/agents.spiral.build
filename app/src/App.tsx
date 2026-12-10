import {
  AccountMenu,
  AppShell,
  LoadingScreen,
  Lockup,
  NavItem,
  NavLabel,
  NavList,
  ScopeSwitcher,
  signIn,
  SplashScreen,
  ThemeSwitch,
  type IconName,
} from "@spiraldb/appkit";
import { Button, Callout, Skeleton } from "@spiraldb/react/controls";
import { useEffect } from "react";
import { Link, Navigate, Route, Routes, useLocation, useMatch, useNavigate, useParams } from "react-router-dom";

import { homePath, loadProjects, projectName, selectProject, useProjects } from "./data/projects.ts";
import { ConversationPage } from "./pages/ConversationPage.tsx";
import { ConversationsPage } from "./pages/ConversationsPage.tsx";
import { ExposurePage } from "./pages/ExposurePage.tsx";
import { DatasetsPage } from "./pages/DatasetsPage.tsx";
import { LoadGeneratorPage } from "./pages/LoadGeneratorPage.tsx";
import { SetupPage } from "./pages/SetupPage.tsx";
import { UsagePage } from "./pages/UsagePage.tsx";
import { session, useSession, type SessionState } from "./spiral/session.ts";

const PRODUCT = "Agents";
const SIDEBAR_STORAGE_KEY = "agent-traces.sidebar";
const LEDE = "See what a team's coding agents do and cost, from the OpenTelemetry logs they send to Spiral.";

export function App() {
  const state = useSession();
  if (state.status === "restoring") return <LoadingScreen label="Restoring your session…" />;
  if (state.status !== "signed-in") {
    return (
      <SplashScreen
        title={<Lockup product={PRODUCT} size={24} />}
        lede={LEDE}
        notices={state.error ? <Callout tone="error" title="Sign-in failed">{state.error}</Callout> : undefined}
        action={<Button variant="primary" onClick={() => signIn()}>Sign in with Spiral</Button>}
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
  // The frame draws at once; until the Projects are read, the switcher is a placeholder and the
  // page is empty, since which page `/` opens depends on the Project.
  const current = projects.current;
  return (
    <AppShell
      key={current?.id ?? ""}
      product={PRODUCT}
      homeHref="/"
      storageKey={SIDEBAR_STORAGE_KEY}
      topbar={current ? <ProjectSwitcher /> : <Skeleton width="180px" className="at-switcher-skeleton" aria-label="Reading your projects" />}
      actions={
        <AccountMenu
          name={account.name ?? account.email ?? "Signed in"}
          details={account.name && account.email ? <span>{account.email}</span> : undefined}
          userId={account.user}
          picture={account.picture}
          organization={{ id: account.organization, name: account.organizationName, avatarUrl: account.organizationAvatarUrl }}
          onSignOut={() => void session.signOut()}
        />
      }
      navigation={
        <>
          <NavList aria-label="Main">
            <NavRow to="/sessions" icon="list-ordered">Sessions</NavRow>
            <NavRow to="/usage" icon="chart-column">Usage</NavRow>
            <NavRow to="/exposure" icon="access">Exposure</NavRow>
            <NavRow to="/datasets" icon="table">Datasets</NavRow>
            <NavRow to="/setup" icon="settings">Setup</NavRow>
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
      {current && (
      <Routes>
        <Route path="/" element={<Navigate to={homePath(current)} replace />} />
        <Route path="/sessions" element={<ConversationsPage />} />
        <Route path="/sessions/:id" element={<ConversationPage />} />
        <Route path="/usage" element={<UsagePage />} />
        <Route path="/exposure" element={<ExposurePage />} />
        <Route path="/datasets" element={<DatasetsPage />} />
        <Route path="/setup" element={<SetupPage />} />
        {isAdmin && <Route path="/admin/load-generator" element={<LoadGeneratorPage />} />}
        {/* Earlier pages' addresses, which links and bookmarks still hold, and where Studio returns
            new-Project requests proposed with /connect as their return address. */}
        {["/overview", "/models", "/tools", "/calls"].map((path) => (
          <Route key={path} path={path} element={<MovedTo path="/usage" />} />
        ))}
        <Route path="/conversations" element={<MovedTo path="/sessions" />} />
        <Route path="/conversations/:id" element={<MovedSession />} />
        <Route path="/connect" element={<MovedTo path="/setup" />} />
        <Route path="*" element={<Navigate to="/" replace />} />
      </Routes>
      )}
    </AppShell>
  );
}

/** An earlier page's address: the page that took its place, with the same query. */
function MovedTo({ path }: { path: string }) {
  return <Navigate to={{ pathname: path, search: useLocation().search }} replace />;
}

/** An earlier session address, `/conversations/:id`, with its query, such as the call it opens. */
function MovedSession() {
  const { id = "" } = useParams();
  return <MovedTo path={`/sessions/${encodeURIComponent(id)}`} />;
}

/** The Project the pages show: one of the viewer's own, or the replayed sample data. */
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
      choices={projects.map((p) => ({ id: p.id, name: projectName(p), detail: p.isDemo ? "Replayed sessions, read-only" : undefined }))}
      currentId={current.id}
      onSelect={(id) => {
        selectProject(id);
        navigate("/");
      }}
      actions={[{ label: "Set up agents…", icon: "settings", onSelect: () => navigate("/setup") }]}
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
