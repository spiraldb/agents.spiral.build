import { useSyncExternalStore } from "react";

import { api } from "../spiral/session.ts";

/** A Project the pages can show: the replayed demo, or one of the viewer's own. */
export interface ProjectChoice {
  id: string;
  isDemo: boolean;
  /** When the Project's keys last delivered an export, in milliseconds; undefined if never. */
  lastExportAt?: number;
}

/** Which of the Organization's Projects Agents reaches, and where the Organization changes that. */
export interface ProjectAccess {
  /** Every Project, including ones created later; otherwise only the ones the Organization picked. */
  allProjects: boolean;
  /** The Spiral page for this app and Organization, when Spiral names one. */
  configurationUrl?: string;
}

export interface ProjectsState {
  status: "loading" | "ready" | "error";
  /** The viewer's own Projects, then the demo. */
  projects: ProjectChoice[];
  current?: ProjectChoice;
  /** Whether the viewer picked `current` themselves, rather than it being the default. */
  isPicked: boolean;
  access?: ProjectAccess;
  error?: string;
}

const STORAGE_KEY = "agents.project";

let state: ProjectsState = { status: "loading", projects: [], isPicked: false };
const listeners = new Set<() => void>();

function publish(next: ProjectsState) {
  state = next;
  for (const listener of listeners) listener();
}

function saved(): string | undefined {
  try {
    return localStorage.getItem(STORAGE_KEY) ?? undefined;
  } catch {
    return undefined;
  }
}

/**
 * Reads the Projects the viewer can pick. Keeps the current choice while it is still listed,
 * else the one picked last, else the viewer's first own Project, else the demo.
 */
export async function loadProjects(): Promise<void> {
  try {
    const got = await api<{ projects: (ProjectChoice & { lastExportAt: number | null })[]; access: ProjectAccess }>("/api/projects");
    const projects = got.projects.map((p): ProjectChoice => ({ id: p.id, isDemo: p.isDemo, lastExportAt: p.lastExportAt ?? undefined }));
    const find = (id: string | undefined) => projects.find((p) => p.id === id);
    const picked = find(saved());
    const current = find(state.current?.id) ?? picked ?? projects.find((p) => !p.isDemo) ?? projects[0];
    publish({ status: "ready", projects, current, isPicked: current !== undefined && current === picked, access: got.access });
  } catch (e) {
    publish({ ...state, status: "error", error: e instanceof Error ? e.message : String(e) });
  }
}

export function selectProject(id: string): void {
  const current = state.projects.find((p) => p.id === id);
  if (!current) return;
  try {
    localStorage.setItem(STORAGE_KEY, id);
  } catch {
    // The choice lasts for this page only.
  }
  publish({ ...state, current, isPicked: true });
}

/** `path` in the current Project's API: `/activity` becomes `/api/projects/<project>/activity`. */
export function projectApi(path: string): string {
  const id = state.current?.id;
  if (!id) throw new Error("No project is selected.");
  return `/api/projects/${encodeURIComponent(id)}${path}`;
}

/** `path` in the demo's API, whichever Project the pages show. */
export function demoApi(path: string): string {
  const demo = state.projects.find((p) => p.isDemo);
  if (!demo) throw new Error("The demo is not listed.");
  return `/api/projects/${encodeURIComponent(demo.id)}${path}`;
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

/** How the dropdown names a Project. */
export function projectName(project: ProjectChoice): string {
  return project.isDemo ? "Sample data" : project.id;
}

/** Where `/` takes the viewer: the sessions of a Project that has had events, else its setup.
 * The demo always has sessions. */
export function homePath(project: ProjectChoice): string {
  return project.isDemo || project.lastExportAt !== undefined ? "/sessions" : "/setup";
}
