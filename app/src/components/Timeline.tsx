import { Card } from "@spiraldb/react/controls";
import { useEffect, useMemo, useRef, useState, type CSSProperties } from "react";

import { colorOf } from "../data/activity.ts";
import { runsOf, type ConversationEvent, type ConversationSession } from "../data/conversations.ts";
import { subagentOf } from "../data/sessionEvents.ts";
import { compact, modelName, took, usd } from "../format.ts";
import type { CallRef } from "./ConversationTable.tsx";
import { offset, startOf, timeOf, usageOf, type SessionsById } from "./Transcript.tsx";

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

/**
 * Every span of `session` and of the subagents its `Task` calls started: each run, then its model
 * and tool calls by when they began.
 */
function spansOf(session: ConversationSession, sessions: SessionsById, depth: number, out: Span[]): Span[] {
  const calls = new Map(session.events.filter((e) => e.kind === "tool_call" && e.toolCallId).map((e) => [e.toolCallId!, e]));
  const results = new Map(session.events.filter((e) => e.kind === "tool_result" && e.toolCallId).map((e) => [e.toolCallId!, e]));
  runsOf(session.events).forEach((run, i) => {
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
    // Each call with the spans of the subagent it started, if any.
    const steps: Span[][] = [];
    let previous = run.startedAt;
    for (const e of run.events) {
      const at = timeOf(e);
      const tokens = usageOf(e);
      if (tokens > 0) {
        steps.push([{
          key: `${e.sessionId}/${e.seq}/llm`,
          kind: "llm",
          depth: depth + 1,
          label: modelName(e.model) ?? "Model",
          detail: `${compact(tokens)} tokens`,
          // Without a duration, the model answers what came before it.
          start: e.durationMs === undefined ? previous : startOf(e),
          end: at,
          isFailed: false,
          color: "var(--sp-chart-1)",
          event: e,
        }]);
      }
      // Agents report a tool call once it returned, as its result; a call row of its own draws the
      // span instead of its result.
      const isPairedResult = e.kind === "tool_result" && e.toolCallId !== undefined && calls.has(e.toolCallId);
      if (e.kind === "tool_call" || (e.kind === "tool_result" && !isPairedResult)) {
        const result = e.kind === "tool_result" ? e : e.toolCallId ? results.get(e.toolCallId) : undefined;
        const start = e.kind === "tool_call" ? at : startOf(e);
        const end = result ? timeOf(result) : at;
        const step: Span[] = [{
          key: `${e.sessionId}/${e.seq}/tool`,
          kind: "tool",
          depth: depth + 1,
          label: e.toolName ?? "Tool",
          detail: result ? took(end - start) : "no result",
          start,
          end,
          isFailed: result?.toolFailed === true,
          color: colorOf("tools", e.toolName ?? "Tool"),
          event: e,
          result,
        }];
        const child = subagentOf(session.id, e);
        const subagent = child ? sessions.get(child) : undefined;
        if (subagent) spansOf(subagent, sessions, depth + 2, step);
        steps.push(step);
      }
      if (MARKS_TIME.has(e.kind)) previous = at;
    }
    // Harness bookkeeping before the first prompt is no run of its own.
    if (!run.prompt && steps.length === 0) {
      out.pop();
      return;
    }
    out.push(...steps.sort((a, b) => a[0].start - b[0].start).flat());
  });
  return out;
}

/** Whether `span` is the model or tool call `call` names. */
function isCall(span: Span, call: CallRef): boolean {
  const reported = span.result ?? span.event;
  return span.kind === call.kind && reported !== undefined && timeOf(reported) === call.at;
}

/** The conversation's runs, model calls and tool calls on one time axis, and the one picked: at
 * first `call`, when a link names one. */
export function Timeline({ session, sessions, origin, end, call }: { session: ConversationSession; sessions: SessionsById; origin: number; end: number; call?: CallRef }) {
  const spans = useMemo(() => spansOf(session, sessions, 0, []), [session, sessions]);
  const [picked, setPicked] = useState(() => (call ? spans.find((s) => isCall(s, call))?.key : undefined));
  const rows = useRef<HTMLDivElement>(null);
  useEffect(() => {
    rows.current?.querySelector(".is-picked")?.scrollIntoView({ block: "center" });
  }, []);
  const width = Math.max(1, end - origin);
  const step = TICK_STEPS_MS.find((s) => width / s <= TICKS) ?? TICK_STEPS_MS[TICK_STEPS_MS.length - 1];
  const ticks = Array.from({ length: Math.floor(width / step) + 1 }, (_, i) => i * step);
  const position = (at: number) => `${((at - origin) / width) * 100}%`;
  const shown = spans.find((s) => s.key === picked);
  return (
    <div className="at-timeline-layout">
      <div className="at-timeline" ref={rows} style={{ "--tl-step": `${(step / width) * 100}%` } as CSSProperties}>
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
        {span.kind === "llm" && e?.cacheReadTokens ? <div><dt>Cache read</dt><dd>{compact(e.cacheReadTokens)}</dd></div> : null}
        {span.kind === "llm" && e?.costUsd ? <div><dt>Reported cost</dt><dd>{usd(e.costUsd)}</dd></div> : null}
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
