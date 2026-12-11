import { useSyncExternalStore } from "react";

/**
 * Whether this tab's reads may use rollups. An administrator can turn them off to compare a
 * page's reads of `events` with its reads of rollups; the backend ignores the switch for anyone
 * else. It lasts for the tab, so two tabs can show a page both ways.
 */
const STORAGE_KEY = "agents.rollups";

let allowRollups = stored();
const listeners = new Set<() => void>();

function stored(): boolean {
  try {
    return sessionStorage.getItem(STORAGE_KEY) !== "off";
  } catch {
    return true;
  }
}

export function setAllowRollups(allow: boolean): void {
  allowRollups = allow;
  try {
    if (allow) sessionStorage.removeItem(STORAGE_KEY);
    else sessionStorage.setItem(STORAGE_KEY, "off");
  } catch {
    // Without storage the switch lasts until the page reloads.
  }
  for (const listener of listeners) listener();
}

export function useAllowRollups(): boolean {
  return useSyncExternalStore(
    (listener) => {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    () => allowRollups,
  );
}

/** `params` of a read that may use rollups, with `rollups=off` while the switch is off. */
export function withRollupSwitch(params: URLSearchParams): URLSearchParams {
  if (!allowRollups) params.set("rollups", "off");
  return params;
}
