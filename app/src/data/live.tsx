import { createContext, useContext, useEffect, useState, useSyncExternalStore, type ReactNode } from "react";

import { useConnectionValue } from "../spiral/connection.tsx";
import { EMPTY, LiveStore, type LiveSnapshot } from "./liveStore.ts";

const LiveContext = createContext<LiveStore | undefined>(undefined);

const noSubscription = () => () => {};
const emptySnapshot = () => EMPTY;

/** Starts one LiveStore per connection, for every page below it. */
export function LiveProvider({ children }: { children: ReactNode }) {
  const { client } = useConnectionValue();
  const [store, setStore] = useState<LiveStore>();
  useEffect(() => {
    if (!client) return;
    const live = new LiveStore(client);
    live.start();
    setStore(live);
    return () => live.stop();
  }, [client]);
  return <LiveContext.Provider value={store}>{children}</LiveContext.Provider>;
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
