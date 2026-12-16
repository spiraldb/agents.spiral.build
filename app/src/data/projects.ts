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
  /** Scopes that the installation lacks for setup and ingest. */
  missingScopes?: string[];
  /** The Spiral page for this app and Organization, when Spiral names one. */
  configurationUrl?: string;
}

export interface ProjectsState {
  status: "loading" | "ready" | "error";
  /** The viewer's own Projects, then the demo. */
  projects: ProjectChoice[];
  /** The Project the URL names, or before one does, the one `/` opens. */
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
 * else the one opened last, else the viewer's first own Project, else the demo.
 */
export async function loadProjects(): Promise<void> {
  try {
    const got = await api<{ projects: (ProjectChoice & { lastExportAt: number | null })[]; access: ProjectAccess }>("/api/projects");
    const projects = got.projects.map((p): ProjectChoice => ({ id: p.id, isDemo: p.isDemo, lastExportAt: p.lastExportAt ?? undefined }));
    const find = (id: string | undefined) => projects.find((p) => p.id === id);
    const current = find(state.current?.id) ?? find(saved()) ?? projects.find((p) => !p.isDemo) ?? projects[0];
    publish({ status: "ready", projects, current, access: got.access });
  } catch (e) {
    publish({ ...state, status: "error", error: e instanceof Error ? e.message : String(e) });
  }
}

/** Makes `id` the Project the pages read, as its URL names it, and remembers it for `/`. Only
 * the URL's Project scope calls this: elsewhere, navigate to `projectPath`. */
export function selectProject(id: string): void {
  const current = state.projects.find((p) => p.id === id);
  if (!current || current === state.current) return;
  try {
    localStorage.setItem(STORAGE_KEY, id);
  } catch {
    // The choice lasts for this page only.
  }
  publish({ ...state, current });
}

/** The demo's part of the app's addresses, in place of its Project ID. Spiral ends every Project
 * ID it generates with six characters after a dash, so this names no Project. */
const DEMO_SEGMENT = "sample-data";

/** The part of the app's addresses that names `project`. */
export function projectSegment(project: ProjectChoice): string {
  return project.isDemo ? DEMO_SEGMENT : encodeURIComponent(project.id);
}

/** The Project among `projects` that the address part `segment` names. */
export function projectAt(projects: ProjectChoice[], segment: string): ProjectChoice | undefined {
  return projects.find((p) => (segment === DEMO_SEGMENT ? p.isDemo : p.id === segment));
}

/** The app's page `path` in Project `id`, by default the current one: `/sessions` becomes
 * `/projects/<project>/sessions`, and the demo's `/projects/sample-data/sessions`. */
export function projectPath(path: string, id = state.current?.id): string {
  if (!id) throw new Error("No project is selected.");
  const project = state.projects.find((p) => p.id === id);
  return `/projects/${project ? projectSegment(project) : encodeURIComponent(id)}${path}`;
}

/** `path` in the current Project's API: `/activity` becomes `/api/projects/<project>/activity`. */
export function projectApi(path: string): string {
  const id = state.current?.id;
  if (!id) throw new Error("No project is selected.");
  return `/api/projects/${encodeURIComponent(id)}${path}`;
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

/** The page a Project opens on, under `projectPath`: its sessions once it has had events, else its
 * setup. The demo always has sessions. */
export function homePath(project: ProjectChoice): string {
  return project.isDemo || project.lastExportAt !== undefined ? "/sessions" : "/setup";
}
