import { useSpiralApp } from "@spiraldb/appkit";
import { useCallback, useEffect, useSyncExternalStore } from "react";
import { useNavigate } from "react-router-dom";

import { api } from "../spiral/api.ts";

/**
 * The Projects the pages can show and the one they show, as `SpiralApp` reports them. Addresses
 * name no Project: `SpiralApp`'s switcher chooses it, and a session's page reports its own. The
 * data modules read the Project from here, outside React.
 */
export interface ProjectChoice {
  id: string;
  name?: string;
  isDemo: boolean;
  /** When the Project's keys last delivered an export, in milliseconds; undefined if never. */
  lastExportAt?: number;
}

/** Which of the Organization's Projects Agents reaches, and where the Organization changes that. */
export interface ProjectAccess {
  /** Every Project, including ones created later; otherwise only the ones the Organization picked. */
  allProjects: boolean;
  /** Scopes that the installation lacks for setup and ingest. */
  missingScopes?: string[];
  /** The Spiral page for this app and Organization, when Spiral names one. */
  configurationUrl?: string;
}

export interface ProjectsState {
  /** `ready` once the Project on screen and its summary are known. */
  status: "loading" | "ready";
  /** The viewer's own Projects, then the demos. */
  projects: ProjectChoice[];
  /** The Project on screen. */
  current?: ProjectChoice;
  /** What a signed-in viewer may do: their installation's access, and whether they administer the app. */
  access?: ProjectAccess;
  isAdmin: boolean;
}

let state: ProjectsState = { status: "loading", projects: [], isAdmin: false };
const listeners = new Set<() => void>();
let refreshSession: () => Promise<void> = async () => {};

function publish(next: ProjectsState) {
  state = next;
  for (const listener of listeners) listener();
}

export function useProjects(): ProjectsState {
  return useSyncExternalStore(
    (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    () => state,
  );
}

/** Reads the Projects again: the session's list, the viewer's access and the summary of the one on screen. */
export async function loadProjects(): Promise<void> {
  await refreshSession();
  await Promise.all([loadViewer(), state.current ? loadSummary(state.current) : undefined]);
}

async function loadViewer(): Promise<void> {
  const viewer = await api<{ isAdmin: boolean; access: ProjectAccess }>("/api/viewer").catch(() => undefined);
  publish({ ...state, isAdmin: viewer?.isAdmin ?? false, access: viewer?.access });
}

const summaries = new Map<string, number | undefined>();

async function loadSummary(project: ProjectChoice): Promise<void> {
  const summary = await api<{ lastExportAt: number | null }>(projectApi("/summary", project.id)).catch(() => undefined);
  const lastExportAt = summary?.lastExportAt ?? undefined;
  summaries.set(project.id, lastExportAt);
  if (state.current?.id !== project.id) return;
  const current = { ...project, lastExportAt };
  publish({ ...state, status: "ready", current, projects: state.projects.map((p) => (p.id === current.id ? current : p)) });
}

/**
 * Keeps the store in step with `SpiralApp`: its session's Projects, the Project on screen and, for
 * a signed-in viewer, what they may do. Render it once, inside `SpiralApp`.
 */
export function ProjectsFromSession() {
  const app = useSpiralApp();
  const { session, project } = app;
  refreshSession = app.refreshSession;
  const signedIn = session.status === "signed-in";
  useEffect(() => {
    const projects = session.projects.map((p): ProjectChoice => ({ ...p, lastExportAt: summaries.get(p.id) }));
    const current = projects.find((p) => p.id === project?.id);
    const known = current && summaries.has(current.id);
    publish({ ...state, projects, current, status: known ? "ready" : "loading" });
    if (current && !known) void loadSummary(current);
  }, [session, project]);
  useEffect(() => {
    if (signedIn) void loadViewer();
    else publish({ ...state, isAdmin: false, access: undefined });
  }, [signedIn]);
  return null;
}

/** The pages' addresses name no Project, so a page's path is its address. */
export function projectPath(path: string): string {
  return path;
}

/** Opens `path` in Project `id`, as choosing it in the switcher does. */
export function useOpenProject(): (id: string, path: string) => void {
  const { selectProject } = useSpiralApp();
  const navigate = useNavigate();
  return useCallback((id: string, path: string) => {
    selectProject(id);
    navigate(path);
  }, [selectProject, navigate]);
}

/** `path` in a Project's API, by default the one on screen: `/activity` becomes `/api/projects/<project>/activity`. */
export function projectApi(path: string, id = state.current?.id): string {
  if (!id) throw new Error("No project is selected.");
  return `/api/projects/${encodeURIComponent(id)}${path}`;
}

/** How the pages name a Project. */
export function projectName(project: ProjectChoice): string {
  return project.name ?? project.id;
}

/** The page a Project opens on: its sessions once it has had events, else its setup. A demo always has sessions. */
export function homePath(project: ProjectChoice): string {
  return project.isDemo || project.lastExportAt !== undefined ? "/sessions" : "/setup";
}
