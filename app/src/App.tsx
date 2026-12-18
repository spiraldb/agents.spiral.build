import { FrameNavigation, NavItem, NavList, SignInRequired, SpiralApp, useSpiralApp, type IconName } from "@spiraldb/appkit";
import { useEffect, type ReactNode } from "react";
import { Link, Navigate, Outlet, Route, Routes, useLocation, useMatch, useNavigate, useParams } from "react-router-dom";

import { trackPageview } from "./analytics.ts";
import { homePath, ProjectsFromSession, useProjects } from "./data/projects.ts";
import { AdminPage } from "./pages/AdminPage.tsx";
import { ConversationPage } from "./pages/ConversationPage.tsx";
import { ConversationsPage } from "./pages/ConversationsPage.tsx";
import { DatasetsPage } from "./pages/DatasetsPage.tsx";
import { ExposurePage } from "./pages/ExposurePage.tsx";
import { SetupPage } from "./pages/SetupPage.tsx";
import { UsagePage } from "./pages/UsagePage.tsx";
import { setUnauthorizedHandler } from "./spiral/api.ts";
import { STORAGE_KEY } from "./storage.ts";

const LEDE = "See what a team's coding agents do and cost, from the OpenTelemetry logs they send to Spiral.";
const NOTE = "An owner of your Organization approves Agents and chooses the Projects it reads.";

/**
 * The app: `SpiralApp` owns the session, its screens, the frame, the Project switcher and the
 * account menu; the app adds its pages and their navigation. Addresses name no Project: the
 * switcher picks the one the pages read, and a session's page shows the Project it belongs to.
 */
export function App() {
  const navigate = useNavigate();
  const { pathname } = useLocation();
  return (
    <SpiralApp
      name="Agents"
      storageKey={STORAGE_KEY}
      lede={LEDE}
      note={NOTE}
      demoHref="/sessions"
      navigate={navigate}
      // A session belongs to one Project: choosing another leaves it for that Project's list.
      onProjectChange={() => {
        if (pathname.startsWith("/sessions/")) navigate("/sessions");
      }}
    >
      <ProjectsFromSession />
      <SessionHooks />
      <Routes>
        <Route index element={<Home />} />
        <Route element={<Pages />}>
          <Route path="sessions" element={<ConversationsPage />} />
          <Route path="usage" element={<UsagePage />} />
          <Route path="exposure" element={<ExposurePage />} />
          <Route path="datasets" element={<DatasetsPage />} />
          <Route path="setup" element={<SetupPage />} />
          <Route path="admin" element={<AdminOnly />} />
        </Route>
        {/* A session's page reads the session first, then shows its Project. */}
        <Route element={<Pages awaitProject={false} />}>
          <Route path="sessions/:id" element={<ConversationPage />} />
        </Route>
        {/* Earlier addresses, which links and bookmarks still hold. */}
        <Route path="projects/:project/*" element={<FromProjectAddress />} />
        {["overview", "models", "tools", "calls"].map((path) => (
          <Route key={path} path={path} element={<MovedTo path="/usage" />} />
        ))}
        <Route path="conversations" element={<MovedTo path="/sessions" />} />
        <Route path="conversations/:id" element={<MovedSession />} />
        <Route path="connect" element={<MovedTo path="/setup" />} />
        <Route path="*" element={<Navigate to="/" replace />} />
      </Routes>
    </SpiralApp>
  );
}

/** What the app does with the session outside its pages: page views, and a 401 from the API. */
function SessionHooks() {
  const { session, refreshSession } = useSpiralApp();
  const { pathname } = useLocation();
  useEffect(() => setUnauthorizedHandler(() => void refreshSession()), [refreshSession]);
  useEffect(() => void trackPageview(pathname), [pathname, session.status]);
  return null;
}

/** `/`: the splash for a visitor, else the Project's first page. */
function Home() {
  const { session } = useSpiralApp();
  const { status, current } = useProjects();
  if (session.status !== "signed-in") return <SignInRequired />;
  return (
    <>
      {status === "ready" && current && <Navigate to={homePath(current)} replace />}
    </>
  );
}

/** The pages' frame: the sidebar, and the page once the Project it reads is known. */
function Pages({ awaitProject = true }: { awaitProject?: boolean }) {
  const { status, isAdmin } = useProjects();
  return (
    <>
      <FrameNavigation>
        <NavList aria-label="Main">
          <NavRow to="/sessions" icon="list-ordered">Sessions</NavRow>
          <NavRow to="/usage" icon="chart-column">Usage</NavRow>
          <NavRow to="/exposure" icon="access">Exposure</NavRow>
          <NavRow to="/datasets" icon="table">Datasets</NavRow>
          <NavRow to="/setup" icon="settings">Setup</NavRow>
          {isAdmin && <NavRow to="/admin" icon="lock">Admin</NavRow>}
        </NavList>
      </FrameNavigation>
      {(!awaitProject || status === "ready") && <Outlet />}
    </>
  );
}

function AdminOnly() {
  const { isAdmin } = useProjects();
  return isAdmin ? <AdminPage /> : <Navigate to="/" replace />;
}

/** A sidebar item, current on its page and the pages under it, such as a session under Sessions. */
function NavRow({ to, icon, children }: { to: string; icon: IconName; children: ReactNode }) {
  const current = useMatch({ path: to, end: false }) !== null;
  return (
    <NavItem icon={icon} current={current} asChild>
      <Link to={to}>{children}</Link>
    </NavItem>
  );
}

/** `/projects/<project>/<page>`, from when addresses named their Project: the page, in that Project when the viewer can open it. */
function FromProjectAddress() {
  const { project = "", "*": rest = "" } = useParams();
  const { session, selectProject } = useSpiralApp();
  const { search } = useLocation();
  // The demo had its own segment name.
  const named = project === "sample-data" ? session.projects.find((p) => p.isDemo) : session.projects.find((p) => p.id === project);
  useEffect(() => {
    if (named) selectProject(named.id);
  }, [named, selectProject]);
  return <Navigate to={{ pathname: `/${rest}`, search }} replace />;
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
