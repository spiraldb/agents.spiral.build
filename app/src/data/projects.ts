import { useSyncExternalStore } from "react";

import { api } from "../spiral/session.ts";

/** A Project the pages can show: the replayed demo, or one of the viewer's own. */
export interface ProjectChoice {
  id: string;
  isDemo: boolean;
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
  projects: ProjectChoice[];
  current?: ProjectChoice;
  access?: ProjectAccess;
  error?: string;
}

const STORAGE_KEY = "agents.project";

let state: ProjectsState = { status: "loading", projects: [] };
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
 * else the one picked last, else the demo.
 */
export async function loadProjects(): Promise<void> {
  try {
    const got = await api<{ projects: ProjectChoice[]; access: ProjectAccess }>("/api/projects");
    const find = (id: string | undefined) => got.projects.find((p) => p.id === id);
    const current = find(state.current?.id) ?? find(saved()) ?? got.projects.find((p) => p.isDemo) ?? got.projects[0];
    publish({ status: "ready", projects: got.projects, current, access: got.access });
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
  publish({ ...state, current });
}

/** `path` in the current Project's API: `/live` becomes `/api/projects/<project>/live`. */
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
  return project.isDemo ? "Demo: replayed SWE-chat agents" : project.id;
}
