import { useMemo } from "react";

import { keyArgument } from "../data/sessionViews.ts";
import { attachmentUrl, type Block, type FullTranscript, type TranscriptMessage } from "../data/transcript.ts";
import { agentName, compact, modelName, took } from "../format.ts";
import { offset } from "./Transcript.tsx";
import { MessageBlock, NestedRun, RichText, ToolCallGroup, ToolCallRow } from "./transcriptParts.tsx";

type ToolUse = { type: "tool_use"; id: string; name: string; input: unknown };
type ToolResult = { type: "tool_result"; tool_use_id: string; content?: string | Block[]; is_error?: boolean };
type ImageBlock = { type: "image"; attachment?: string; media_type?: string; omitted?: boolean };

/** A subagent's messages, by the ID Claude Code gave it. */
interface Subagent {
  id: string;
  messages: TranscriptMessage[];
}

/** What the transcript reads in order: a message, a tool call, or a subagent's run. */
type Item =
  | { kind: "message"; at?: number; key: string; isUser: boolean; model?: string; text: string; images: ImageBlock[] }
  | { kind: "tool"; at?: number; key: string; call: ToolUse; result?: ToolResult; resultAt?: number; subagent?: Subagent }
  | { kind: "run"; at?: number; key: string; subagent: Subagent };

/**
 * A conversation's uploaded transcript as one reading column, read as `Transcript` reads the
 * OpenTelemetry events: prompts and answers as messages with their images under them, tool calls
 * as compact rows with their whole input and output, and subagents' runs collapsed under the call
 * that started them.
 */
export function FullTranscriptView({ conversationId, transcript, origin, agent }: {
  conversationId: string;
  transcript: FullTranscript;
  /** When the conversation began, which every row's time counts from. */
  origin: number;
  /** The agent that wrote it, such as `claude_code`. */
  agent?: string;
}) {
  const { top, subagents } = useMemo(() => split(transcript.messages), [transcript]);
  return <Session messages={top} subagents={subagents} conversationId={conversationId} origin={origin} agent={agent} />;
}

/** The top-level session's messages, and each subagent's. */
function split(messages: readonly TranscriptMessage[]): { top: TranscriptMessage[]; subagents: Subagent[] } {
  const top: TranscriptMessage[] = [];
  const byId = new Map<string, TranscriptMessage[]>();
  for (const m of messages) {
    if (!m.agentId) {
      top.push(m);
      continue;
    }
    let own = byId.get(m.agentId);
    if (!own) byId.set(m.agentId, (own = []));
    own.push(m);
  }
  return { top, subagents: [...byId].map(([id, own]) => ({ id, messages: own })) };
}

function Session({ messages, subagents, conversationId, origin, agent }: {
  messages: readonly TranscriptMessage[];
  subagents: readonly Subagent[];
  conversationId: string;
  origin: number;
  agent?: string;
}) {
  const items = useMemo(() => itemsOf(messages, subagents), [messages, subagents]);
  if (items.length === 0) return <p className="at-note">No prompts, answers or tool calls in this transcript.</p>;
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
            <ToolCallGroup key={first.key}>
              {group.map((item) => item.kind === "tool" && <ToolRow key={item.key} item={item} conversationId={conversationId} origin={origin} agent={agent} />)}
            </ToolCallGroup>
          );
        }
        if (first.kind === "run") return <SubagentRun key={first.key} subagent={first.subagent} conversationId={conversationId} origin={origin} agent={agent} />;
        return (
          <MessageBlock
            key={first.key}
            author={first.isUser ? "You" : agentName(agent)}
            at={first.at === undefined ? undefined : offset(first.at - origin)}
            meta={first.isUser ? undefined : modelName(first.model) || undefined}
            isUser={first.isUser}
          >
            {first.text && <RichText text={first.text} />}
            <Images images={first.images} conversationId={conversationId} />
          </MessageBlock>
        );
      })}
    </div>
  );
}

/**
 * `messages` as items, each message once: its text and images as a message, its tool calls as
 * rows with the results that answer them. A subagent sits under the call whose `prompt` it was
 * given, else where it began.
 */
function itemsOf(messages: readonly TranscriptMessage[], subagents: readonly Subagent[]): Item[] {
  const results = new Map<string, { block: ToolResult; at?: number }>();
  for (const m of messages) {
    for (const b of m.blocks) if (b.type === "tool_result") results.set((b as ToolResult).tool_use_id, { block: b as ToolResult, at: m.at });
  }
  const byPrompt = new Map(subagents.map((s) => [firstPrompt(s.messages), s]));
  const linked = new Set<string>();
  const items: Item[] = [];
  for (const m of messages) {
    if (m.isMeta) continue;
    const text = textOf(m.blocks, "\n\n");
    const images = m.blocks.filter((b): b is ImageBlock => b.type === "image");
    if (text || images.length) items.push({ kind: "message", at: m.at, key: `m${m.uuid}`, isUser: m.role === "user", model: m.model, text, images });
    for (const b of m.blocks) {
      if (b.type !== "tool_use") continue;
      const call = b as ToolUse;
      const result = results.get(call.id);
      const prompt = (call.input as { prompt?: unknown } | null)?.prompt;
      const subagent = typeof prompt === "string" ? byPrompt.get(prompt.trim()) : undefined;
      if (subagent) linked.add(subagent.id);
      items.push({ kind: "tool", at: m.at, key: `t${m.uuid}/${call.id}`, call, result: result?.block, resultAt: result?.at, subagent });
    }
  }
  for (const s of subagents) {
    if (!linked.has(s.id)) items.push({ kind: "run", at: s.messages[0]?.at, key: `r${s.id}`, subagent: s });
  }
  // A stable sort keeps a message's own order where times tie.
  return items.sort((a, b) => (a.at ?? 0) - (b.at ?? 0));
}

function textOf(blocks: readonly Block[], separator: string): string {
  return blocks
    .flatMap((b) => (b.type === "text" ? [(b as { text: string }).text] : []))
    .join(separator)
    .trim();
}

/** The text of the first message a subagent was given: the prompt of the call that started it. */
function firstPrompt(messages: readonly TranscriptMessage[]): string {
  return textOf(messages.find((m) => m.role === "user")?.blocks ?? [], "\n");
}

function ToolRow({ item, conversationId, origin, agent }: { item: Extract<Item, { kind: "tool" }>; conversationId: string; origin: number; agent?: string }) {
  const input = JSON.stringify(item.call.input, null, 2);
  const content = item.result?.content;
  const blocks = typeof content === "string" ? [] : (content ?? []);
  const output = typeof content === "string" ? content : textOf(blocks, "\n");
  const images = blocks.filter((b): b is ImageBlock => b.type === "image");
  const tookMs = item.at !== undefined && item.resultAt !== undefined ? item.resultAt - item.at : undefined;
  return (
    <ToolCallRow
      name={item.call.name}
      argument={keyArgument(input)}
      took={item.result ? (tookMs !== undefined ? took(tookMs) : undefined) : "no result"}
      isFailed={item.result?.is_error === true}
      input={input}
      output={output || undefined}
    >
      <Images images={images} conversationId={conversationId} />
      {item.subagent && <SubagentRun subagent={item.subagent} conversationId={conversationId} origin={origin} agent={agent} />}
    </ToolCallRow>
  );
}

/** A subagent's run, collapsed to its tool calls. */
function SubagentRun({ subagent, conversationId, origin, agent }: { subagent: Subagent; conversationId: string; origin: number; agent?: string }) {
  const calls = subagent.messages.reduce((n, m) => n + m.blocks.filter((b) => b.type === "tool_use").length, 0);
  return (
    <NestedRun title="Subagent" summary={`${compact(calls)} tool ${calls === 1 ? "call" : "calls"}`}>
      <Session messages={subagent.messages} subagents={[]} conversationId={conversationId} origin={origin} agent={agent} />
    </NestedRun>
  );
}

/** Images at a readable size, each opening at full size. */
function Images({ images, conversationId }: { images: readonly ImageBlock[]; conversationId: string }) {
  if (images.length === 0) return null;
  return (
    <div className="at-t-images">
      {images.map((image, i) => {
        if (!image.attachment) return <p key={i} className="at-note">An image of type {image.media_type ?? "unknown"}, which Agents does not show.</p>;
        const url = attachmentUrl(conversationId, image.attachment);
        return (
          <a key={i} className="at-t-image" href={url} target="_blank" rel="noreferrer">
            <img src={url} alt="An image from the session" loading="lazy" />
          </a>
        );
      })}
    </div>
  );
}
