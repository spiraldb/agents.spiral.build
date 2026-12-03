import { useSyncExternalStore } from "react";

import { api } from "../spiral/session.ts";

/** A Project the pages can show: the replayed demo, or one of the viewer's own. */
export interface ProjectChoice {
  id: string;
  isDemo: boolean;
}

export interface ProjectsState {
  status: "loading" | "ready" | "error";
  projects: ProjectChoice[];
  current?: ProjectChoice;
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

/** Reads the Projects the viewer can pick and keeps the one picked last, else the demo. */
export async function loadProjects(): Promise<void> {
  try {
    const got = await api<{ projects: ProjectChoice[] }>("/api/projects");
    const current = got.projects.find((p) => p.id === saved()) ?? got.projects.find((p) => p.isDemo) ?? got.projects[0];
    publish({ status: "ready", projects: got.projects, current });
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

/** Whether the current Project is the replayed demo. */
export function isDemoProject(): boolean {
  return state.current?.isDemo ?? false;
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
