import { useEffect, useRef, useState } from "react";
import { Color } from "three";

import { KIND_LABELS, KINDS, kindColor, resolvedKindColors, type Kind } from "../data/kinds.ts";
import { useLive, useLiveStore } from "../data/live.tsx";
import type { Session } from "../data/liveStore.ts";
import { ago, compact, modelName, repoName } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { COLORS, SpiralView, type SpiralColors } from "../viz/spiral.ts";
import { useWidth } from "./useWidth.ts";

const HEIGHT = 560;
/** A session quiet this long leaves the spiral, and one that ended leaves after FADE_MS. */
const QUIET_MS = 5 * 60_000;
const FADE_MS = 30_000;
/** The longest a mote flies, in milliseconds, so the ring keeps every mote still in the air. */
const FLIGHT_MS = 2_500;
/** A mote that would start before the view's time starts within this much after it. */
const LATE_SPREAD_MS = 1_000;

const colorIndex = (kind: Kind | undefined) => (kind ? KINDS.indexOf(kind) : COLORS - 1);

/**
 * Every session working now as a seed of the Spiral, colored by what it is doing, and every event
 * as a mote from its session's seed into the core. Seeds keep their place while their session
 * works; a new session takes the innermost free place.
 */
export function SpiralField({ asOf, pausedAt, onOpen }: { asOf: number; pausedAt?: number; onOpen: (id: string) => void }) {
  const live = useLive();
  const store = useLiveStore();
  const box = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const width = useWidth(box);
  const view = useRef<SpiralView>(undefined);
  const field = useRef(new Field());
  const paused = useRef(pausedAt);
  paused.current = pausedAt;
  const shown = useRef(asOf);
  shown.current = asOf;
  const [hover, setHover] = useState<{ slot: number; x: number; y: number }>();

  // The scene, its clock and its colors, for as long as the canvas lives.
  useEffect(() => {
    const element = canvas.current;
    if (!element || !store) return;
    const spiral = new SpiralView(element);
    view.current = spiral;
    field.current.attach(spiral);
    const paint = () => spiral.setColors(themeColors(element));
    paint();
    const themeChanges = new MutationObserver(paint);
    themeChanges.observe(document.documentElement, { attributes: true, attributeFilter: ["class", "data-theme", "style"] });
    const darkMode = window.matchMedia("(prefers-color-scheme: dark)");
    darkMode.addEventListener("change", paint);
    const lessMotion = window.matchMedia("(prefers-reduced-motion: reduce)");
    const move = () => spiral.setMotion(!lessMotion.matches);
    move();
    lessMotion.addEventListener("change", move);

    // For checking the scene from the console while working on it.
    if (import.meta.env.DEV) Object.assign(window, { __spiral: { field: field.current, view: spiral, store } });
    const unsubscribe = store.subscribeDeltas((delta) => field.current.emit(delta, store.playhead.timeAt(Date.now())));
    let frame = 0;
    const draw = () => {
      const at = paused.current ?? store.playhead.timeAt(Date.now());
      field.current.frame(at);
      frame = requestAnimationFrame(draw);
    };
    frame = requestAnimationFrame(draw);
    return () => {
      cancelAnimationFrame(frame);
      unsubscribe();
      themeChanges.disconnect();
      darkMode.removeEventListener("change", paint);
      lessMotion.removeEventListener("change", move);
      field.current.detach();
      spiral.dispose();
      view.current = undefined;
    };
  }, [store]);

  // After the scene effect, so a scene made for a store that arrived later gets its size too.
  useEffect(() => view.current?.resize(width, HEIGHT), [width, store]);
  // Seeds change when a fold brings rows, not as the clock moves.
  useEffect(() => field.current.place(live.sessions, shown.current), [live.sessions]);
  useEffect(() => field.current.rates(live.seconds), [live.seconds]);

  const hovered = hover ? field.current.sessionAt(hover.slot) : undefined;
  const counts = field.current.states;

  return (
    <figure className="at-spiral">
      <div
        ref={box}
        className="at-spiral-plot"
        style={{ height: HEIGHT }}
        onPointerMove={(e) => {
          const bounds = canvas.current?.getBoundingClientRect();
          if (!bounds || !view.current) return;
          const x = e.clientX - bounds.left;
          const y = e.clientY - bounds.top;
          const slot = view.current.pick(x, y, field.current.slots());
          setHover((previous) => (slot === undefined ? undefined : previous?.slot === slot ? previous : { slot, x, y }));
        }}
        onPointerLeave={() => setHover(undefined)}
        onClick={() => hovered && onOpen(hovered.id)}
      >
        <canvas
          ref={canvas}
          style={{ width: "100%", height: HEIGHT, cursor: hovered ? "pointer" : "default" }}
          role="img"
          aria-label={`${compact(field.current.size())} sessions working, each sending its events into the table`}
        />
        {hovered && hover && <SeedTip session={hovered} x={hover.x} y={hover.y} width={width} asOf={asOf} />}
      </div>
      <figcaption className="at-spiral-legend">
        <span className="at-spiral-legend-lead">Seeds are sessions, colored by what each is doing; motes are events flying into the table.</span>
        {KINDS.map((kind) => (
          <span key={kind}>
            <i style={{ background: kindColor(kind) }} aria-hidden="true" />
            {KIND_LABELS[kind].state} <b>{compact(counts[kind] ?? 0)}</b>
          </span>
        ))}
      </figcaption>
    </figure>
  );
}

function SeedTip({ session, x, y, width, asOf }: { session: Session; x: number; y: number; width: number; asOf: number }) {
  const left = Math.min(x + 16, Math.max(0, width - 300));
  return (
    <div className="at-spiral-tip" style={{ left, top: Math.max(8, y - 12) }} role="status">
      <strong>{sessionTitle(session)}</strong>
      <span>
        {session.harness ?? "An agent"}
        {modelName(session.model) ? ` on ${modelName(session.model)}` : ""}
        {repoName(session.repo) ? `, in ${repoName(session.repo)}` : ""}
      </span>
      <span>
        {session.state ? KIND_LABELS[session.state].state : "Starting"}, {compact(session.events)} events, last {ago(session.lastSeen, asOf)}
      </span>
      <span className="at-spiral-tip-hint">Open the session</span>
    </div>
  );
}

/** The seeds' places, and the bookkeeping that turns rows into motes. */
class Field {
  private view: SpiralView | undefined;
  /** The view's clock counts seconds from here, so times stay precise in single floats. */
  private readonly epoch = Date.now();
  private readonly bySession = new Map<string, number>();
  private readonly bySlot = new Map<number, Session>();
  /** Free places below the highest taken, innermost first. */
  private free: number[] = [];
  private top = 0;
  /** Motes sent, by the second their flights end, and how many of them are still to land. */
  private readonly landing = new Map<number, number>();
  private flying = 0;
  private perSecond = new Map<number, number>();
  private busiest = 1;
  private level = 0;

  attach(view: SpiralView): void {
    this.view = view;
    for (const [slot, session] of this.bySlot) view.setSeed(slot, this.seed(session));
    view.setCapacity(this.top);
  }

  detach(): void {
    this.view = undefined;
  }

  size(): number {
    return this.bySlot.size;
  }

  slots(): Iterable<number> {
    return this.bySlot.keys();
  }

  sessionAt(slot: number): Session | undefined {
    return this.bySlot.get(slot);
  }

  /** How many working seeds are in each state, as of the latest placement. */
  states: Partial<Record<Kind, number>> = {};

  /** Seeds for the top-level sessions working at `asOf`, and none for the rest. */
  place(sessions: readonly Session[], asOf: number): void {
    const keep = new Set<string>();
    const states: Partial<Record<Kind, number>> = {};
    for (const s of sessions) {
      if (s.parentId) continue;
      const gone = s.lastSeen < asOf - QUIET_MS || (s.outcome && (s.outcome.endedAt ?? s.lastSeen) < asOf - FADE_MS);
      if (gone) continue;
      keep.add(s.id);
      if (s.state && !s.outcome) states[s.state] = (states[s.state] ?? 0) + 1;
      const slot = this.slotOf(s.id);
      this.bySlot.set(slot, s);
      this.view?.setSeed(slot, this.seed(s));
    }
    for (const [id, slot] of this.bySession) {
      if (keep.has(id)) continue;
      this.bySession.delete(id);
      this.bySlot.delete(slot);
      this.free.push(slot);
      this.view?.clearSeed(slot);
    }
    this.free.sort((a, b) => b - a);
    this.states = states;
    this.view?.setCapacity(this.top);
  }

  /** Sends one mote per event `delta` brought, from its session's seed, at the times they came. */
  emit(delta: Session, now: number): void {
    const view = this.view;
    if (!view || delta.events <= 0) return;
    const slot = this.slotOf(delta.parentId ?? delta.id);
    // Rows of the past, as a slow fold can bring, still play: just after the view's time.
    const from = delta.lastSeen < now ? now : Math.max(delta.firstSeen, now);
    const to = delta.lastSeen < now ? now + LATE_SPREAD_MS : delta.lastSeen;
    const kinds = eventKinds(delta);
    view.reserve(this.flying, kinds.length);
    for (const kind of kinds) view.addMote(slot, this.clock(from + Math.random() * (to - from)), colorIndex(kind));
    const lands = Math.ceil((to + FLIGHT_MS) / 1000);
    this.landing.set(lands, (this.landing.get(lands) ?? 0) + kinds.length);
    this.flying += kinds.length;
    view.setCapacity(this.top);
  }

  /** The events per second, so the core glows with the current second's share of the busiest. */
  rates(seconds: readonly { at: number; counts: Partial<Record<Kind, number>> }[]): void {
    this.perSecond = new Map(seconds.map(({ at, counts }) => [at, Object.values(counts).reduce((sum, n) => sum + (n ?? 0), 0)]));
    this.busiest = Math.max(1, ...this.perSecond.values());
  }

  frame(at: number): void {
    const view = this.view;
    if (!view) return;
    for (const [second, count] of this.landing) {
      if (second * 1000 >= at) continue;
      this.landing.delete(second);
      this.flying -= count;
    }
    const now = this.perSecond.get(Math.floor(at / 1000) * 1000) ?? 0;
    this.level += (now / this.busiest - this.level) * 0.05;
    view.setLevel(this.level);
    view.render(this.clock(at));
  }

  private clock(at: number): number {
    return (at - this.epoch) / 1000;
  }

  private slotOf(id: string): number {
    let slot = this.bySession.get(id);
    if (slot === undefined) {
      slot = this.free.pop() ?? this.top++;
      this.bySession.set(id, slot);
    }
    return slot;
  }

  private seed(s: Session) {
    return {
      color: colorIndex(s.state),
      last: this.clock(s.lastSeen),
      born: this.clock(s.firstSeen),
      ended: s.outcome ? this.clock(s.outcome.endedAt ?? s.lastSeen) : Infinity,
    };
  }
}

/**
 * One kind per event of `delta`. The session rollup counts tool calls, model turns and failed
 * tools; a tool call's result is about as common as the call, and the rest are thinking and
 * other events, in shuffled order.
 */
function eventKinds(delta: Session): Kind[] {
  const kinds: Kind[] = [];
  const add = (kind: Kind, n: number) => {
    for (let i = 0; i < n && kinds.length < delta.events; i++) kinds.push(kind);
  };
  add("error", delta.errors);
  add("tool", delta.toolCalls);
  add("reply", delta.llmTurns);
  add("result", delta.toolCalls - delta.errors);
  if (delta.firstPrompt) add("prompt", 1);
  while (kinds.length < delta.events) kinds.push(kinds.length % 3 === 0 ? "other" : "thinking");
  for (let i = kinds.length - 1; i > 0; i--) {
    const j = Math.floor(Math.random() * (i + 1));
    [kinds[i], kinds[j]] = [kinds[j], kinds[i]];
  }
  return kinds;
}

/** The kinds' colors, the ink and whether the page is dark, as the theme resolves them now. */
function themeColors(element: Element): SpiralColors {
  const style = getComputedStyle(element);
  const token = (name: string, fallback: string) => style.getPropertyValue(name).trim() || fallback;
  const kinds = resolvedKindColors(element);
  // After the kinds, the color of a session with no state yet.
  const colors = [...KINDS.map((kind) => toColor(kinds[kind])), toColor(token("--ink-muted", "#888"))];
  const surface = toColor(token("--surface", "#fff"));
  const dark = surface.r + surface.g + surface.b < 1.2;
  return { colors, ink: toColor(token("--accent", token("--ink", "#222"))), dark };
}

/** A CSS color of any syntax the browser knows, as three.js's linear RGB. */
function toColor(css: string): Color {
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 1;
  const context = canvas.getContext("2d", { willReadFrequently: true });
  if (!context) return new Color(0x888888);
  context.fillStyle = css;
  context.fillRect(0, 0, 1, 1);
  const [r, g, b] = context.getImageData(0, 0, 1, 1).data;
  return new Color().setRGB(r / 255, g / 255, b / 255, "srgb");
}
