import { Card } from "@spiraldb/react/controls";
import { useMemo, useState, type CSSProperties } from "react";

import { colorOf } from "../data/activity.ts";
import { runsOf, type ConversationEvent, type ConversationSession } from "../data/conversations.ts";
import { subagentOf } from "../data/sessionEvents.ts";
import { compact, modelName, took } from "../format.ts";
import { offset, timeOf, usageOf, type SessionsById } from "./Transcript.tsx";

/** A bar of the timeline: a run, a model call, a tool call, or a subagent under its `Task` call. */
interface Span {
  key: string;
  kind: "run" | "llm" | "tool";
  depth: number;
  label: string;
  /** What the row says at its end, such as a model call's tokens. */
  detail?: string;
  start: number;
  end: number;
  isFailed: boolean;
  color: string;
  event?: ConversationEvent;
  result?: ConversationEvent;
}

/** Event kinds a model call's time counts from: the model answers what came before it. */
const MARKS_TIME = new Set(["prompt", "queued_prompt", "response", "thinking", "tool_call", "tool_result"]);
/** How many ticks the axis aims for. */
const TICKS = 6;
const TICK_STEPS_MS = [1, 5, 10, 30, 60, 300, 600, 1_800, 3_600, 7_200, 21_600].map((s) => s * 1_000);

/** Every span of `session` and of the subagents its `Task` calls started, in order. */
function spansOf(session: ConversationSession, sessions: SessionsById, depth: number, out: Span[]): Span[] {
  const results = new Map(session.events.filter((e) => e.kind === "tool_result" && e.toolCallId).map((e) => [e.toolCallId!, e]));
  runsOf(session.events).forEach((run, i) => {
    const runAt = out.length;
    out.push({
      key: `${session.id}/run/${i}`,
      kind: "run",
      depth,
      label: run.prompt?.prompt ? clip(run.prompt.prompt, 80) : depth === 0 ? "Before the first prompt" : (session.agentType ?? "Subagent"),
      start: run.startedAt,
      end: run.endedAt,
      isFailed: false,
      color: "var(--at-run)",
      event: run.prompt,
    });
    let previous = run.startedAt;
    for (const e of run.events) {
      const at = timeOf(e);
      const tokens = usageOf(e);
      if (tokens > 0) {
        out.push({
          key: `${e.sessionId}/${e.seq}/llm`,
          kind: "llm",
          depth: depth + 1,
          label: modelName(e.model) ?? "Model",
          detail: `${compact(tokens)} tokens`,
          start: previous,
          end: at,
          isFailed: false,
          color: "var(--sp-chart-1)",
          event: e,
        });
      }
      if (e.kind === "tool_call") {
        const result = e.toolCallId ? results.get(e.toolCallId) : undefined;
        const end = result ? timeOf(result) : at;
        out.push({
          key: `${e.sessionId}/${e.seq}/tool`,
          kind: "tool",
          depth: depth + 1,
          label: e.toolName ?? "Tool",
          detail: result ? took(end - at) : "no result",
          start: at,
          end,
          isFailed: result?.toolFailed === true,
          color: colorOf("tools", e.toolName ?? "Tool"),
          event: e,
          result,
        });
        const child = subagentOf(session.id, e);
        const subagent = child ? sessions.get(child) : undefined;
        if (subagent) spansOf(subagent, sessions, depth + 2, out);
      }
      if (MARKS_TIME.has(e.kind)) previous = at;
    }
    // Harness bookkeeping before the first prompt is no run of its own.
    if (!run.prompt && out.length === runAt + 1) out.pop();
  });
  return out;
}

/** The conversation's runs, model calls and tool calls on one time axis, and the one picked. */
export function Timeline({ session, sessions, origin, end }: { session: ConversationSession; sessions: SessionsById; origin: number; end: number }) {
  const spans = useMemo(() => spansOf(session, sessions, 0, []), [session, sessions]);
  const [picked, setPicked] = useState<string>();
  const width = Math.max(1, end - origin);
  const step = TICK_STEPS_MS.find((s) => width / s <= TICKS) ?? TICK_STEPS_MS[TICK_STEPS_MS.length - 1];
  const ticks = Array.from({ length: Math.floor(width / step) + 1 }, (_, i) => i * step);
  const position = (at: number) => `${((at - origin) / width) * 100}%`;
  const shown = spans.find((s) => s.key === picked);
  return (
    <div className="at-timeline-layout">
      <div className="at-timeline">
        <div className="at-tl-axis" aria-hidden="true">
          <span className="at-tl-label" />
          <span className="at-tl-track">
            {ticks.map((t) => (
              <span key={t} className="at-tl-tick" style={{ left: position(origin + t) }}>{offset(t)}</span>
            ))}
          </span>
          <span className="at-tl-meta" />
        </div>
        {spans.map((s) => (
          <button
            key={s.key}
            type="button"
            className={`at-tl-row is-${s.kind}${s.isFailed ? " is-failed" : ""}${s.key === picked ? " is-picked" : ""}`}
            style={{ "--depth": s.depth } as CSSProperties}
            aria-pressed={s.key === picked}
            onClick={() => setPicked(s.key === picked ? undefined : s.key)}
          >
            <span className="at-tl-label" title={s.label}>{s.label}</span>
            <span className="at-tl-track">
              <span className="at-tl-bar" style={{ left: position(s.start), width: `max(2px, ${((s.end - s.start) / width) * 100}%)`, background: s.isFailed ? "var(--sp-error-ink)" : s.color }} />
            </span>
            <span className="at-tl-meta">{s.detail}</span>
          </button>
        ))}
      </div>
      {shown && <SpanDetails span={shown} origin={origin} />}
    </div>
  );
}

/** What the picked span did: when, for how long, and its input and output. */
function SpanDetails({ span, origin }: { span: Span; origin: number }) {
  const e = span.event;
  const text = span.kind === "tool" ? e?.toolInput : (e?.prompt ?? e?.response);
  return (
    <Card className="at-span-details" title={span.label} description={span.kind === "run" ? "Run" : span.kind === "llm" ? "LLM call" : "Tool call"}>
      <dl className="at-facts">
        <div><dt>Started</dt><dd>{offset(span.start - origin)}</dd></div>
        <div><dt>Took</dt><dd>{took(span.end - span.start)}</dd></div>
        {span.kind === "llm" && e?.model && <div><dt>Model</dt><dd className="at-mono">{e.model}</dd></div>}
        {span.kind === "llm" && <div><dt>Input</dt><dd>{compact(e?.inputTokens ?? 0)}</dd></div>}
        {span.kind === "llm" && <div><dt>Output</dt><dd>{compact(e?.outputTokens ?? 0)}</dd></div>}
        {span.kind === "tool" && <div><dt>Result</dt><dd>{span.result ? (span.isFailed ? <span className="at-failed">Failed</span> : "Returned") : "None yet"}</dd></div>}
      </dl>
      {text && (
        <>
          <p className="at-io-label">{span.kind === "tool" ? "Input" : span.kind === "run" ? "Prompt" : "Answer"}</p>
          <pre className="at-span-text">{text}</pre>
        </>
      )}
      {span.result?.toolOutput && (
        <>
          <p className="at-io-label">{span.isFailed ? "Error" : "Result"}</p>
          <pre className="at-span-text">{span.result.toolOutput}</pre>
        </>
      )}
    </Card>
  );
}

function clip(text: string, length: number): string {
  const line = text.replace(/\s+/g, " ").trim();
  return line.length > length ? `${line.slice(0, length - 1)}…` : line;
}
