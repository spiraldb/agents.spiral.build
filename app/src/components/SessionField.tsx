import { useEffect, useMemo, useRef, useState } from "react";

import { KIND_LABELS, KINDS, kindColor, resolvedKindColors, type Kind } from "../data/kinds.ts";
import type { Session } from "../data/liveStore.ts";
import { ago, compact } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { useWidth } from "./useWidth.ts";

/** The field's tallest extent: cells shrink to keep every session in it. */
const MAX_HEIGHT = 320;
const GAP = 2;
const LARGEST_CELL = 14;
/** A session quiet this long is drawn faint. */
const QUIET_MS = 60_000;
/** A cell flashes for this long after its session's state changes. */
const FLASH_MS = 2_000;

/** The cell size and columns that fit `count` cells in `width` within MAX_HEIGHT. */
function layout(width: number, count: number): { cell: number; columns: number } {
  if (width === 0 || count === 0) return { cell: LARGEST_CELL, columns: 1 };
  let cell = LARGEST_CELL;
  while (cell > 2) {
    const columns = Math.max(1, Math.floor((width + GAP) / (cell + GAP)));
    if (Math.ceil(count / columns) * (cell + GAP) <= MAX_HEIGHT) return { cell, columns };
    cell--;
  }
  return { cell: 2, columns: Math.max(1, Math.floor(width / 2)) };
}

/**
 * Every session working in the last minutes as one cell, colored by what its latest event put it
 * to: prompted, thinking, replied, running a tool, a tool returned or failed. A cell flashes when
 * its session's state changes and fades once the session has been quiet a minute. Sessions keep
 * their places in the order they started, so the field reads as a grid of agents at work.
 */
export function SessionField({ sessions, asOf, onOpen }: { sessions: readonly Session[]; asOf: number; onOpen: (id: string) => void }) {
  const box = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const width = useWidth(box);
  const [hover, setHover] = useState<{ x: number; y: number; session: Session } | undefined>();

  const cells = useMemo(() => [...sessions].sort((a, b) => a.firstSeen - b.firstSeen || (a.id < b.id ? -1 : 1)), [sessions]);
  const { cell, columns } = layout(width, cells.length);
  const height = Math.max(cell, Math.ceil(cells.length / columns) * (cell + GAP) - GAP);
  const states = useMemo(() => {
    const counts = Object.fromEntries(KINDS.map((k) => [k, 0])) as Record<Kind, number>;
    let quiet = 0;
    for (const s of cells) {
      if (s.outcome || asOf - s.lastSeen > QUIET_MS) quiet++;
      else counts[s.state ?? "other"]++;
    }
    return { counts, quiet };
  }, [cells, asOf]);

  useEffect(() => {
    const element = canvas.current;
    if (!element || width === 0) return;
    const scale = window.devicePixelRatio || 1;
    element.width = width * scale;
    element.height = height * scale;
    const context = element.getContext("2d");
    if (!context) return;
    context.scale(scale, scale);
    context.clearRect(0, 0, width, height);
    const colors = resolvedKindColors(element);
    const ink = getComputedStyle(element).getPropertyValue("--ink").trim() || "#000";
    cells.forEach((s, i) => {
      const x = (i % columns) * (cell + GAP);
      const y = Math.floor(i / columns) * (cell + GAP);
      const quiet = asOf - s.lastSeen > QUIET_MS;
      context.globalAlpha = s.outcome ? 0.2 : quiet ? 0.35 : 1;
      context.fillStyle = colors[s.state ?? "other"];
      context.fillRect(x, y, cell, cell);
      const sinceChange = asOf - (s.stateAt ?? 0);
      if (!quiet && cell >= 6 && sinceChange >= 0 && sinceChange < FLASH_MS) {
        context.globalAlpha = 1 - sinceChange / FLASH_MS;
        context.strokeStyle = ink;
        context.lineWidth = 1.5;
        context.strokeRect(x + 0.75, y + 0.75, cell - 1.5, cell - 1.5);
      }
    });
    context.globalAlpha = 1;
  }, [cells, columns, cell, height, width, asOf]);

  // The canvas sits inside the plot's padding: positions count from its own corner.
  const at = (clientX: number, clientY: number) => {
    if (!canvas.current) return undefined;
    const rect = canvas.current.getBoundingClientRect();
    const x = clientX - rect.left;
    const y = clientY - rect.top;
    const column = Math.floor(x / (cell + GAP));
    const row = Math.floor(y / (cell + GAP));
    if (x < 0 || y < 0 || column >= columns) return undefined;
    const session = cells[row * columns + column];
    return session ? { x, y, session } : undefined;
  };

  return (
    <figure className="at-field">
      <div
        ref={box}
        className="at-field-plot"
        onPointerMove={(e) => setHover(at(e.clientX, e.clientY))}
        onPointerLeave={() => setHover(undefined)}
        onClick={(e) => {
          const found = at(e.clientX, e.clientY);
          if (found) onOpen(found.session.id);
        }}
      >
        <canvas
          ref={canvas}
          style={{ width: "100%", height, cursor: hover ? "pointer" : "default" }}
          role="img"
          aria-label={`${compact(cells.length)} sessions: ${KINDS.filter((k) => states.counts[k] > 0)
            .map((k) => `${compact(states.counts[k])} ${KIND_LABELS[k].state.toLowerCase()}`)
            .join(", ")}${states.quiet ? `, ${compact(states.quiet)} quiet` : ""}`}
        />
        {hover && (
          <div className="at-flow-tip" style={{ left: Math.min(hover.x + 12, Math.max(0, width - 260)), top: hover.y + 12 }} role="status">
            <strong>{sessionTitle(hover.session)}</strong>
            <span>
              {hover.session.outcome
                ? `Ended${hover.session.outcome.success !== undefined ? `, success ${Math.round(hover.session.outcome.success)}` : ""}`
                : KIND_LABELS[hover.session.state ?? "other"].state}
              {hover.session.stateAt !== undefined && `, ${ago(hover.session.stateAt, asOf)}`}
            </span>
            <span>
              {compact(hover.session.events)} events, {compact(hover.session.toolCalls)} tool calls
            </span>
          </div>
        )}
      </div>
      <figcaption className="at-flow-legend">
        {KINDS.map((k) => (
          <span key={k}>
            <i style={{ background: kindColor(k) }} aria-hidden="true" />
            {KIND_LABELS[k].state} <b>{compact(states.counts[k])}</b>
          </span>
        ))}
        <span>
          <i className="is-quiet" aria-hidden="true" />
          Quiet a minute or ended <b>{compact(states.quiet)}</b>
        </span>
      </figcaption>
    </figure>
  );
}
