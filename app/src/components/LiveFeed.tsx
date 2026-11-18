import { useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type RefObject } from "react";
import { Link } from "react-router-dom";

import { countThrough, type LiveEvent, type Session } from "../data/liveStore.ts";
import { clock as clockTime, compact, harnessKey } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { SuccessScore } from "./Outcome.tsx";
import { SubagentTag } from "./Subagents.tsx";
import { useWidth } from "./useWidth.ts";

/** Rows the list shows. */
const ROWS = 14;
/** Events up to this far past the shown time wait above the list, so that those the playhead
    reaches between renders, which come once a second, can slide in. */
const LOOKAHEAD_MS = 3_000;
/** The time constant of a row's glide into place. */
const GLIDE_MS = 160;
/** At most one event in each slot this long joins the list, so a busy table scrolls it at a
    readable pace. */
const SLOT_MS = 250;

/** How much an event says about the work: a session's end most, then a prompt, then a tool call,
    which names what the agent did, then a model turn. Harness bookkeeping is not shown. */
function interest(e: LiveEvent): number {
  if (e.type === "SPAN" && e.name === "session") return 4;
  if (e.name === "user_prompt") return 3;
  if (e.type === "TOOL") return 2;
  return e.name === "assistant_response" ? 1 : 0;
}

/** The most telling event of each SLOT_MS slot of `events`, in time order. */
function sample(events: readonly LiveEvent[]): LiveEvent[] {
  const shown: LiveEvent[] = [];
  let slot = Number.NaN;
  for (const e of events) {
    const value = interest(e);
    if (value === 0) continue;
    const s = Math.floor(e.at / SLOT_MS);
    if (s !== slot) {
      shown.push(e);
      slot = s;
    } else if (value > interest(shown[shown.length - 1])) {
      shown[shown.length - 1] = e;
    }
  }
  return shown;
}

/**
 * The newest prompts, model turns and tool calls, newest on top, at most one per SLOT_MS. Each
 * event slides in from the top when `clock`, the playhead read each frame, reaches its time, and
 * the rows below glide down to make room. The list holds still while the pointer or the focus is
 * on it, so a row can be clicked.
 */
export function LiveFeed({ events, byId, asOf, clock, onOpen }: {
  events: LiveEvent[];
  byId: ReadonlyMap<string, Session>;
  /** The playhead at this render. */
  asOf: number;
  clock: () => number;
  /** Opens a session beside the list; a modified click still follows the link. */
  onOpen?: (sessionId: string) => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLOListElement>(null);
  const width = useWidth(box);
  const [rowPx, setRowPx] = useState(0);
  const meaningful = useMemo(() => events.filter((e) => interest(e) > 0), [events]);
  const shown = useMemo(() => sample(meaningful), [meaningful]);

  const holding = useRef({ pointer: false, focus: false });
  const [heldAt, setHeldAt] = useState<number>();
  const hold = () => {
    const { pointer, focus } = holding.current;
    setHeldAt((at) => (pointer || focus ? (at ?? clock()) : undefined));
  };

  const shownAt = heldAt ?? asOf;
  const reached = countThrough(shown, shownAt);
  const first = heldAt === undefined ? countThrough(shown, asOf + LOOKAHEAD_MS) : reached;
  const rows = shown.slice(Math.max(0, reached - 2 * ROWS - 2), first).reverse();
  const newer = heldAt === undefined ? 0 : countThrough(meaningful, asOf) - countThrough(meaningful, heldAt);

  useLayoutEffect(() => {
    if (box.current) setRowPx(parseFloat(getComputedStyle(box.current).getPropertyValue("--at-feed-row")) || 0);
  }, [width]);
  useGlide(list, { events: shown, first, rowPx, at: heldAt === undefined ? clock : () => heldAt });

  return (
    <section className="at-section">
      <div className="at-section-head">
        <div>
          <h2 className="a-section">Latest events</h2>
          <p className="at-section-copy">
            Sessions ending, prompts, tool calls and model turns, newest first, at most four a second: when more arrive, it
            shows a sample, in that order of preference. The list holds still while you point at it.
          </p>
        </div>
        {heldAt !== undefined && (
          <p className="at-note" role="status">
            Held, {compact(newer)} newer {newer === 1 ? "event" : "events"}
          </p>
        )}
      </div>
      <div
        ref={box}
        className="at-list at-feed"
        style={{ "--at-feed-rows": ROWS } as CSSProperties}
        onPointerEnter={(e) => {
          if (e.pointerType !== "mouse") return;
          holding.current.pointer = true;
          hold();
        }}
        onPointerLeave={() => {
          holding.current.pointer = false;
          hold();
        }}
        onFocus={() => {
          holding.current.focus = true;
          hold();
        }}
        onBlur={(e) => {
          if (e.currentTarget.contains(e.relatedTarget)) return;
          holding.current.focus = false;
          hold();
        }}
      >
        {reached === 0 && <p className="at-feed-empty">No prompt, model turn or tool call has arrived yet.</p>}
        <ol ref={list}>
          {rows.map((e) => {
            const session = byId.get(e.sessionId);
            return (
              <li key={String(e.rowId)} className={`at-harness-${harnessKey(session?.harness)}${e.type === "TOOL" ? " is-tool" : ""}`}>
                <time>{clockTime(e.at)}</time>
                <span className="at-event-name">
                  <span className="at-swatch" aria-hidden="true" />
                  {e.type === "TOOL" ? e.name : e.type === "SPAN" ? "session ended" : e.name.replace(/_/g, " ")}
                </span>
                <Link
                  to={`/sessions/${encodeURIComponent(e.sessionId)}`}
                  className="at-feed-session"
                  onClick={(click) => {
                    if (!onOpen || click.metaKey || click.ctrlKey || click.shiftKey || click.button !== 0) return;
                    click.preventDefault();
                    onOpen(e.sessionId);
                  }}
                >
                  {session?.parentId && <SubagentTag session={session} />}
                  {e.type === "SPAN" && session?.outcome?.success !== undefined && <SuccessScore score={session.outcome.success} />}
                  {session ? sessionTitle(session) : e.sessionId}
                </Link>
              </li>
            );
          })}
        </ol>
      </div>
    </section>
  );
}

/**
 * Moves the list each frame so that the newest event `at()` has reached sits on top, less the part
 * of a row still gliding in. `first` is the index in `events` of the list's first row, which may
 * be one the playhead has not reached; those rows wait above the box. Events that arrive add to the
 * glide, which decays with GLIDE_MS; after a pause it fast-forwards at most one list's worth.
 */
function useGlide(
  list: RefObject<HTMLOListElement | null>,
  place: { events: LiveEvent[]; first: number; rowPx: number; at: () => number },
) {
  const placed = useRef(place);
  const glide = useRef({ t: Number.NaN, behind: 0, frame: 0 });
  const reduced = useRef(false);
  const apply = (frame: number) => {
    const { events, first, rowPx, at } = placed.current;
    const g = glide.current;
    const t = at();
    if (t > g.t) g.behind = Math.min(ROWS + 1, g.behind + countThrough(events, t) - countThrough(events, g.t));
    g.t = t;
    const elapsed = g.frame > 0 ? frame - g.frame : 0;
    g.frame = frame;
    g.behind = reduced.current || g.behind < 0.002 ? 0 : g.behind * Math.exp(-elapsed / GLIDE_MS);
    const offset = (countThrough(events, t) - first - g.behind) * rowPx;
    if (list.current) list.current.style.transform = `translateY(${offset.toFixed(2)}px)`;
  };
  // Before paint, so rows a render adds never show out of place.
  useLayoutEffect(() => {
    placed.current = place;
    apply(performance.now());
  });
  useEffect(() => {
    reduced.current = window.matchMedia("(prefers-reduced-motion: reduce)").matches;
    let frame = requestAnimationFrame(function step(now) {
      apply(now);
      frame = requestAnimationFrame(step);
    });
    return () => cancelAnimationFrame(frame);
    // `apply` reads the latest placement from the ref.
  }, []);
}
