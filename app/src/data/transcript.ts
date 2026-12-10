import { api } from "../spiral/session.ts";
import { num, rowsOf, str } from "./load.ts";
import { projectApi } from "./projects.ts";

/** A content block of an uploaded message, as Claude Code writes it; an image names the attachment that holds its bytes. */
export type Block =
  | { type: "text"; text: string }
  | { type: "thinking"; thinking?: string }
  | { type: "tool_use"; id: string; name: string; input: unknown }
  | { type: "tool_result"; tool_use_id: string; content?: string | Block[]; is_error?: boolean }
  | { type: "image"; attachment?: string; media_type?: string; omitted?: boolean }
  | { type: string; [key: string]: unknown };

/** A user or assistant message of an uploaded transcript. */
export interface TranscriptMessage {
  uuid: string;
  /** The subagent that wrote it; none for the top-level session. */
  agentId?: string;
  at?: number;
  role: "user" | "assistant";
  model?: string;
  /** Text the harness added, such as a skill's instructions, rather than the user. */
  isMeta: boolean;
  blocks: Block[];
}

export interface Attachment {
  digest: string;
  mediaType?: string;
  size?: number;
}

/** A conversation's uploaded transcript: its messages by time, its subagents' included, and its images. */
export interface FullTranscript {
  messages: TranscriptMessage[];
  attachments: Attachment[];
}

export function transcriptUrl(id: string): string {
  return projectApi(`/conversations/${encodeURIComponent(id)}/transcript`);
}

/** Where the bytes of conversation `id`'s image `digest` are served. */
export function attachmentUrl(id: string, digest: string): string {
  return projectApi(`/conversations/${encodeURIComponent(id)}/attachments/${digest}`);
}

export async function loadTranscript(url: string): Promise<FullTranscript> {
  const got = await api<{ messages: Record<string, unknown[]>; attachments: Record<string, unknown[]> }>(url);
  const messages = rowsOf(got.messages).map(
    (r): TranscriptMessage => ({
      uuid: str(r.message_uuid) ?? "",
      agentId: str(r.agent_id),
      at: num(r.timestamp),
      role: r.role === "assistant" ? "assistant" : "user",
      model: str(r.model),
      isMeta: r.is_meta === true,
      blocks: blocksOf(r.content),
    }),
  );
  const attachments = rowsOf(got.attachments).map((r): Attachment => ({ digest: str(r.digest) ?? "", mediaType: str(r.media_type), size: num(r.size) }));
  return { messages, attachments };
}

function blocksOf(content: unknown): Block[] {
  try {
    const blocks: unknown = typeof content === "string" ? JSON.parse(content) : [];
    return Array.isArray(blocks) ? (blocks as Block[]) : [];
  } catch {
    return [];
  }
}
