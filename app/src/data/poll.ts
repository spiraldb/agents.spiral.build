/**
 * Calls `read` back to back, starting each call at least `minIntervalMs` after the previous one
 * started: a read slower than that is followed at once. After a failed read it waits
 * `errorDelayMs`. While the page is hidden it reads nothing, and it resumes when the page shows
 * again. Returns a function that stops it.
 */
export function pollLoop(
  read: () => Promise<void>,
  { minIntervalMs = 1_000, errorDelayMs = 3_000 }: { minIntervalMs?: number; errorDelayMs?: number } = {},
): () => void {
  let stopped = false;
  let inFlight = false;
  let timer: ReturnType<typeof setTimeout> | undefined;

  const run = async () => {
    timer = undefined;
    if (stopped || inFlight || document.hidden) return;
    inFlight = true;
    const started = performance.now();
    let failed = false;
    try {
      await read();
    } catch {
      failed = true;
    } finally {
      inFlight = false;
    }
    if (stopped) return;
    const wait = failed ? errorDelayMs : started + minIntervalMs - performance.now();
    timer = setTimeout(() => void run(), Math.max(0, wait));
  };

  // A timer that fired while the page was hidden scheduled nothing; start again on return.
  const resume = () => {
    if (!document.hidden && !inFlight && timer === undefined) void run();
  };
  document.addEventListener("visibilitychange", resume);
  void run();

  return () => {
    stopped = true;
    clearTimeout(timer);
    document.removeEventListener("visibilitychange", resume);
  };
}
