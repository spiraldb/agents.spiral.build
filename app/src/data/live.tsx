import { createContext, useContext, useEffect, useState, useSyncExternalStore, type ReactNode } from "react";

import { EMPTY, LiveStore, type LiveSnapshot } from "./liveStore.ts";
import type { Playhead } from "./playhead.ts";

const LiveContext = createContext<LiveStore | undefined>(undefined);

const noSubscription = () => () => {};
const emptySnapshot = () => EMPTY;

/** Starts one LiveStore for every page below it. */
export function LiveProvider({ children }: { children: ReactNode }) {
  const [store, setStore] = useState<LiveStore>();
  useEffect(() => {
    const live = new LiveStore();
    live.start();
    setStore(live);
    return () => live.stop();
  }, []);
  return <LiveContext.Provider value={store}>{children}</LiveContext.Provider>;
}

/** The store itself, for views that set what it keeps; undefined until it starts. */
export function useLiveStore(): LiveStore | undefined {
  return useContext(LiveContext);
}

/** The time the Live page shows; undefined until the store starts. */
export function usePlayhead(): Playhead | undefined {
  return useContext(LiveContext)?.playhead;
}

export function useLive(): LiveSnapshot {
  const store = useContext(LiveContext);
  return useSyncExternalStore(store?.subscribe ?? noSubscription, store?.getSnapshot ?? emptySnapshot);
}

/** The wall clock, re-read every `intervalMs`, for views that drift with time. */
export function useNow(intervalMs = 1_000): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), intervalMs);
    return () => clearInterval(timer);
  }, [intervalMs]);
  return now;
}
