import type { ReactNode } from "react";

import type { ConversationEvent, ConversationSession } from "../data/conversations.ts";
import { markerText, subagentOf } from "../data/sessionEvents.ts";
import { keyArgument, toolCallsOf } from "../data/sessionViews.ts";
import { agentName, compact, modelName, took } from "../format.ts";
import { MessageBlock, NestedRun, RichText, ToolCallGroup, ToolCallRow } from "./transcriptParts.tsx";

/** A conversation's sessions by ID, so a `Task` call can find the subagent it started. */
export type SessionsById = ReadonlyMap<string, ConversationSession>;

/** What the transcript reads in order: a message, a tool call, or a subagent's run. */
type Item =
  | { kind: "message"; event: ConversationEvent }
  | { kind: "tool"; event: ConversationEvent; result?: ConversationEvent; subagent?: ConversationSession }
  | { kind: "run"; session: ConversationSession };

/**
 * A session as one reading column: its prompts and answers as messages, the tool calls between
 * them as compact rows, and its subagents' runs collapsed where they ran. A subagent's run sits
 * under the `Task` call that started it when the rows link them, else where it began.
 */
export function Transcript({ session, sessions, origin, focusAt }: {
  session: ConversationSession;
  sessions: SessionsById;
  /** When the conversation began, which every row's time counts from. */
  origin: number;
  /** When the prompt the reader came for was written, which the transcript marks and scrolls to. */
  focusAt?: number;
}) {
  const items = itemsOf(session, sessions);
  const focused = focusAt === undefined ? undefined : promptAt(session, focusAt);
  if (items.length === 0) return <p className="at-note">No prompts, answers or tool calls in this session's events.</p>;
  // Consecutive tool calls read as one group.
  const groups: Item[][] = [];
  for (const item of items) {
    const last = groups[groups.length - 1];
    if (item.kind === "tool" && last?.[0].kind === "tool") last.push(item);
    else groups.push([item]);
  }
  return (
    <div className="at-transcript">
      {groups.map((group) => {
        const first = group[0];
        if (first.kind === "tool") {
          return (
            <ToolCallGroup key={`t${first.event.sessionId}/${first.event.seq}`}>
              {group.map((item) => item.kind === "tool" && <ToolRow key={item.event.seq} item={item} sessions={sessions} origin={origin} />)}
            </ToolCallGroup>
          );
        }
        if (first.kind === "run") return <SubagentRun key={`r${first.session.id}`} session={first.session} sessions={sessions} origin={origin} />;
        return <Message key={`m${first.event.sessionId}/${first.event.seq}`} event={first.event} origin={origin} isFocused={first.event === focused} />;
      })}
    </div>
  );
}

function itemsOf(session: ConversationSession, sessions: SessionsById): Item[] {
  const items: { at: number; item: Item }[] = [];
  const results = new Map(session.events.filter((e) => e.kind === "tool_result" && e.toolCallId).map((e) => [e.toolCallId!, e]));
  const linked = new Set<string>();
  for (const call of toolCallsOf(session.events)) {
    const e = call.event;
    const child = subagentOf(session.id, e);
    const subagent = child ? sessions.get(child) : undefined;
    if (subagent) linked.add(subagent.id);
    items.push({ at: timeOf(e), item: { kind: "tool", event: e, result: e.kind === "tool_call" && e.toolCallId ? results.get(e.toolCallId) : undefined, subagent } });
  }
  for (const e of session.events) {
    const isText = (e.kind === "prompt" && e.prompt) || (e.kind === "response" && e.response) || markerText(e);
    if (isText) items.push({ at: timeOf(e), item: { kind: "message", event: e } });
  }
  for (const child of sessions.values()) {
    if (child.parentId !== session.id || linked.has(child.id) || child.events.length === 0) continue;
    items.push({ at: startOf(child.events[0]), item: { kind: "run", session: child } });
  }
  return items.sort((a, b) => a.at - b.at || order(a.item) - order(b.item)).map(({ item }) => item);
}

/** At one time, a prompt comes before what answers it. */
function order(item: Item): number {
  if (item.kind !== "message") return 1;
  return item.event.kind === "prompt" ? 0 : 2;
}

/** How far a prompt's time may be from the time a link names for it: the two are read from
 * different columns, rounded apart. */
const FOCUS_SLACK_MS = 2_000;

/** The session's prompt written nearest `at`, if one is near enough to be the one meant. */
function promptAt(session: ConversationSession, at: number): ConversationEvent | undefined {
  let nearest: ConversationEvent | undefined;
  for (const e of session.events) {
    if (e.kind !== "prompt" || Math.abs(timeOf(e) - at) > FOCUS_SLACK_MS) continue;
    if (!nearest || Math.abs(timeOf(e) - at) < Math.abs(timeOf(nearest) - at)) nearest = e;
  }
  return nearest;
}

function Message({ event: e, origin, isFocused }: { event: ConversationEvent; origin: number; isFocused: boolean }) {
  const marker = markerText(e);
  const isUser = e.kind === "prompt" || e.kind === "queued_prompt";
  const author: ReactNode = marker ? marker.label.replace(/^./, (c) => c.toUpperCase()) : isUser ? "Developer" : agentName(e.agent);
  const tokens = usageOf(e);
  const meta = !isUser && !marker ? [modelName(e.model), tokens > 0 ? `${compact(tokens)} tokens` : undefined].filter(Boolean).join(" · ") : undefined;
  return (
    <MessageBlock author={author} at={offset(timeOf(e) - origin)} meta={meta || undefined} isUser={isUser} isFocused={isFocused}>
      <RichText text={marker?.text ?? e.prompt ?? e.response ?? ""} />
    </MessageBlock>
  );
}

function ToolRow({ item, sessions, origin }: { item: Extract<Item, { kind: "tool" }>; sessions: SessionsById; origin: number }) {
  const e = item.event;
  const result = e.kind === "tool_result" ? e : item.result;
  const tookMs = e.kind === "tool_call" ? (result ? timeOf(result) - timeOf(e) : undefined) : e.durationMs;
  return (
    <ToolCallRow
      name={e.toolName ?? result?.toolName ?? "Tool"}
      argument={keyArgument(e.toolInput ?? result?.toolInput) ?? e.filePath}
      took={tookMs !== undefined ? took(tookMs) : result ? undefined : "no result"}
      isFailed={result?.toolFailed === true}
      input={e.toolInput ?? result?.toolInput}
      output={result?.toolOutput}
    >
      {item.subagent && <SubagentRun session={item.subagent} sessions={sessions} origin={origin} />}
    </ToolCallRow>
  );
}

/** A subagent's run, collapsed to its type and its tool calls. */
function SubagentRun({ session, sessions, origin }: { session: ConversationSession; sessions: SessionsById; origin: number }) {
  const calls = toolCallsOf(session.events).length;
  return (
    <NestedRun title={session.agentType ?? "Subagent"} summary={`${compact(calls)} tool ${calls === 1 ? "call" : "calls"}`}>
      <Transcript session={session} sessions={sessions} origin={origin} />
    </NestedRun>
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
