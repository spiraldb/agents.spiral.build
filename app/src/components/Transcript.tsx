import { Icon } from "@spiraldb/appkit";
import { Button } from "@spiraldb/react/controls";
import { useState } from "react";

import type { ConversationEvent, ConversationSession } from "../data/conversations.ts";
import { isConversation, isFailure, markerText, steps, subagentOf, type Step } from "../data/sessionEvents.ts";
import { compact, modelName, took } from "../format.ts";

/** A conversation's sessions by ID, so a `Task` call can find the subagent it started. */
export type SessionsById = ReadonlyMap<string, ConversationSession>;

/**
 * A session's prompts, model turns and tool calls, each tool call with its result. A `Task` call
 * lists the steps of the subagent it started on request, from the rows already read.
 */
export function Transcript({ session, sessions, origin, isNested = false }: {
  session: ConversationSession;
  sessions: SessionsById;
  /** When the conversation began, which every row's time counts from. */
  origin: number;
  isNested?: boolean;
}) {
  const rows = steps(session.events, isConversation);
  if (rows.length === 0) return <p className="at-note">No prompts, answers or tool calls in this session's events.</p>;
  return (
    <ol className={`at-list${isNested ? " at-nested" : ""}`}>
      {rows.map((step) => {
        const child = subagentOf(session.id, step.event);
        return <TranscriptRow key={`${session.id}-${step.event.seq}`} step={step} origin={origin} isNested={isNested} subagent={child ? sessions.get(child) : undefined} sessions={sessions} />;
      })}
    </ol>
  );
}

function TranscriptRow({ step: { event, result }, origin, isNested, subagent, sessions }: {
  step: Step;
  origin: number;
  isNested: boolean;
  subagent?: ConversationSession;
  sessions: SessionsById;
}) {
  const e = event as ConversationEvent;
  const at = timeOf(e);
  const marker = markerText(e);
  if (marker) {
    return (
      <li className="at-t-row is-marker">
        <time>{offset(at - origin)}</time>
        <span className="at-event-name">{marker.label}</span>
        <p className="at-marker-text">{marker.text}</p>
      </li>
    );
  }
  const kind = e.kind === "tool_call" ? "tool" : e.kind === "prompt" ? "prompt" : e.kind === "response" ? "turn" : "other";
  const body = e.toolInput ?? e.prompt ?? e.response;
  const output = result?.toolOutput;
  const failed = isFailure(result);
  const resultAt = result ? timeOf(result as ConversationEvent) : undefined;
  return (
    <li className={`at-t-row is-${kind}${failed ? " is-failed" : ""}`}>
      <time>{offset(at - origin)}</time>
      <span className="at-event-name">{kind === "tool" ? e.toolName : (e.eventName ?? e.kind).replace(/_/g, " ")}</span>
      <div className="at-t-body">
        {(body || output) && (
          <details open={!isNested && (kind === "prompt" || kind === "turn")}>
            <summary>
              <Icon name="chevron-down" size={14} className="at-disclosure" />
              <span className="at-preview">{preview(body ?? output ?? "")}</span>
              <span className="at-tool-meta">
                {kind === "tool" && failed && <span className="at-failed">Failed</span>}
                {kind === "tool" && (resultAt !== undefined ? <span>{took(resultAt - at)}</span> : <span>no result</span>)}
                {kind === "turn" && modelName(e.model) && <span>{modelName(e.model)}</span>}
                {kind !== "tool" && usageOf(e) > 0 && <span>{compact(usageOf(e))} tokens</span>}
              </span>
            </summary>
            {kind === "tool" ? (
              <div className="at-io">
                <p className="at-io-label">Input</p>
                <pre>{body ?? ""}</pre>
                {output !== undefined && (
                  <>
                    <p className="at-io-label">{failed ? "Error" : "Result"}</p>
                    <pre>{output}</pre>
                  </>
                )}
              </div>
            ) : (
              <pre>{body}</pre>
            )}
          </details>
        )}
        {subagent && <SubagentSteps session={subagent} sessions={sessions} origin={origin} />}
      </div>
    </li>
  );
}

/** The subagent a `Task` call started, and its steps on request. */
function SubagentSteps({ session, sessions, origin }: { session: ConversationSession; sessions: SessionsById; origin: number }) {
  const [open, setOpen] = useState(false);
  const toolCalls = session.events.filter((e) => e.kind === "tool_call").length;
  return (
    <div className="at-subagent-run">
      <p>
        <span className="at-subagent-tag">{session.agentType ?? "Subagent"}</span>
        <span className="at-note">{compact(toolCalls)} tool calls</span>
        <Button variant="ghost" size="sm" aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? "Hide its steps" : "Show its steps"}
        </Button>
      </p>
      {open && <Transcript session={session} sessions={sessions} origin={origin} isNested />}
    </div>
  );
}

/** When an event happened: the agent's time, else when it arrived. */
export function timeOf(e: Pick<ConversationEvent, "at" | "observedAt">): number {
  return e.at ?? e.observedAt;
}

/** When an event's work began. Agents report a timed event, such as a tool's result or a model
 * request, once it finished, so its duration runs back from its time. */
export function startOf(e: Pick<ConversationEvent, "at" | "observedAt" | "durationMs">): number {
  return timeOf(e) - (e.durationMs ?? 0);
}

/** A row's own tokens: input and output. */
export function usageOf(e: Pick<ConversationEvent, "inputTokens" | "outputTokens">): number {
  return (e.inputTokens ?? 0) + (e.outputTokens ?? 0);
}

/** Time since the conversation began, as `+m:ss` or `+h:mm:ss`. */
export function offset(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = String(s % 60).padStart(2, "0");
  return h ? `+${h}:${String(m).padStart(2, "0")}:${sec}` : `+${m}:${sec}`;
}

function preview(body: string): string {
  const line = body.replace(/\s+/g, " ").trim();
  return line.length > 160 ? `${line.slice(0, 159)}…` : line;
}
