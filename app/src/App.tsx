import {
  AccountMenu,
  AppShell,
  LoadingScreen,
  Lockup,
  NavItem,
  NavList,
  ScopeSwitcher,
  signIn,
  SplashScreen,
  ThemeSwitch,
  type IconName,
} from "@spiraldb/appkit";
import { Button, Callout, Skeleton } from "@spiraldb/react/controls";
import { useEffect, type ReactNode } from "react";
import { Link, Navigate, Route, Routes, useLocation, useMatch, useNavigate, useParams } from "react-router-dom";

import { trackPageview } from "./analytics.ts";
import { homePath, loadProjects, projectAt, projectName, projectPath, projectSegment, selectProject, useProjects, type ProjectChoice } from "./data/projects.ts";
import { AdminPage } from "./pages/AdminPage.tsx";
import { ConversationPage } from "./pages/ConversationPage.tsx";
import { ConversationsPage } from "./pages/ConversationsPage.tsx";
import { ExposurePage } from "./pages/ExposurePage.tsx";
import { DatasetsPage } from "./pages/DatasetsPage.tsx";
import { SetupPage } from "./pages/SetupPage.tsx";
import { UsagePage } from "./pages/UsagePage.tsx";
import { session, useSession, type SessionState } from "./spiral/session.ts";

const PRODUCT = "Agents";
const SIDEBAR_STORAGE_KEY = "agent-traces.sidebar";
const LEDE = "See what a team's coding agents do and cost, from the OpenTelemetry logs they send to Spiral.";

export function App() {
  const state = useSession();
  const { pathname } = useLocation();
  useEffect(() => {
    if (state.status === "signed-out") void trackPageview("/");
    if (state.status === "signed-in" && pathname !== "/") void trackPageview(pathname);
  }, [pathname, state.status]);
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

type Account = Extract<SessionState, { status: "signed-in" }>;

/**
 * The app for a signed-in viewer, once it knows which Projects they can pick. Every page is under
 * its Project, `/projects/<project>/...`; an address without one opens the default Project.
 */
function SignedIn({ account }: { account: Account }) {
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
  return (
    <Routes>
      <Route path="/projects/:project/*" element={<ProjectScope account={account} />} />
      <Route path="*" element={<InDefaultProject account={account} />} />
    </Routes>
  );
}

/** An address without a Project, such as `/`, a bookmark from before addresses named one, or
 * Studio's return to `/connect`: the same page in the default Project, once the Projects are read. */
function InDefaultProject({ account }: { account: Account }) {
  const { current } = useProjects();
  const { pathname, search } = useLocation();
  if (!current) return <Shell account={account} />;
  return <Navigate to={{ pathname: projectPath(pathname === "/" ? "" : pathname, current.id), search }} replace />;
}

/** The pages of the Project the URL names. They read whichever Project the store holds, so they
 * draw only once it holds this one; a Project the viewer cannot pick goes to the default. */
function ProjectScope({ account }: { account: Account }) {
  const { status, projects, current } = useProjects();
  const { project: segment = "" } = useParams();
  const { pathname, search } = useLocation();
  const named = projectAt(projects, segment);
  useEffect(() => {
    if (named) selectProject(named.id);
  }, [named]);
  if (status === "ready" && !named) return <Navigate to="/" replace />;
  // The demo by its Project ID, as links from before it had its own segment name it.
  if (named && segment !== projectSegment(named)) {
    const page = pathname.slice(`/projects/${segment}`.length);
    return <Navigate to={{ pathname: projectPath(page, named.id), search }} replace />;
  }
  if (!named || current !== named) return <Shell account={account} />;
  const { isAdmin } = account;
  return (
    <Shell account={account} project={named}>
      <Routes>
        <Route index element={<Navigate to={projectPath(homePath(named))} replace />} />
        <Route path="sessions" element={<ConversationsPage />} />
        <Route path="sessions/:id" element={<ConversationPage />} />
        <Route path="usage" element={<UsagePage />} />
        <Route path="exposure" element={<ExposurePage />} />
        <Route path="datasets" element={<DatasetsPage />} />
        <Route path="setup" element={<SetupPage />} />
        {isAdmin && <Route path="admin" element={<AdminPage />} />}
        {/* Earlier pages' addresses, which links and bookmarks still hold, and where Studio returns
            new-Project requests proposed with /connect as their return address. */}
        {["overview", "models", "tools", "calls"].map((path) => (
          <Route key={path} path={path} element={<MovedTo path="/usage" />} />
        ))}
        <Route path="conversations" element={<MovedTo path="/sessions" />} />
        <Route path="conversations/:id" element={<MovedSession />} />
        <Route path="connect" element={<MovedTo path="/setup" />} />
        <Route path="*" element={<Navigate to={projectPath("")} replace />} />
      </Routes>
    </Shell>
  );
}

/** The frame around the pages: it draws at once, with a placeholder switcher and no page until
 * the Project is known. Its administrators, members of the Organization that publishes it, also
 * get the Admin pages. */
function Shell({ account, project, children }: { account: Account; project?: ProjectChoice; children?: ReactNode }) {
  const nav = (path: string) => (project ? projectPath(path, project.id) : path);
  return (
    <AppShell
      key={project?.id ?? ""}
      product={PRODUCT}
      homeHref="/"
      storageKey={SIDEBAR_STORAGE_KEY}
      topbar={project ? <ProjectSwitcher /> : <Skeleton width="180px" className="at-switcher-skeleton" aria-label="Reading your projects" />}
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
            <NavRow to={nav("/sessions")} icon="list-ordered">Sessions</NavRow>
            <NavRow to={nav("/usage")} icon="chart-column">Usage</NavRow>
            <NavRow to={nav("/exposure")} icon="access">Exposure</NavRow>
            <NavRow to={nav("/datasets")} icon="table">Datasets</NavRow>
            <NavRow to={nav("/setup")} icon="settings">Setup</NavRow>
            {account.isAdmin && <NavRow to={nav("/admin")} icon="lock">Admin</NavRow>}
          </NavList>
        </>
      }
    >
      {children}
    </AppShell>
  );
}

/** An earlier page's address: the page that took its place in the same Project, with the same query. */
function MovedTo({ path }: { path: string }) {
  return <Navigate to={{ pathname: projectPath(path), search: useLocation().search }} replace />;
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
  const inSetup = useMatch("/projects/:project/setup");
  if (!current) return null;
  return (
    <ScopeSwitcher
      label="Project"
      icon="project"
      name={projectName(current)}
      choicesLabel="Projects"
      choices={projects.map((p) => ({ id: p.id, name: projectName(p), detail: p.isDemo ? "Replayed sessions, read-only" : undefined }))}
      currentId={current.id}
      onSelect={(id) => navigate(projectPath("", id))}
      actions={inSetup ? [] : [{ label: "Set up agents…", icon: "settings", onSelect: () => navigate(projectPath("/setup")) }]}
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
