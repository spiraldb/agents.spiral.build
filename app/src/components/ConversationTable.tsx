import { useNavigate } from "react-router-dom";

import type { CallType } from "../data/calls.ts";
import { useNow } from "../data/now.ts";
import { conversationTitle, lasted, type ConversationSummary } from "../data/conversations.ts";
import { shortId } from "../pages/CallsPage.tsx";
import { agentName, ago, compact, duration, harnessKey, usd } from "../format.ts";

/** Tools a row names, most called first. */
const TOOLS_SHOWN = 2;

/** A model or tool call of a conversation, by its kind and the time the agent reported it. */
export interface CallRef {
  kind: CallType;
  at: number;
}

/** Where a conversation's page is, with where its read starts: the list knows when its first row
 * in the range arrived. A `call` opens the page's timeline on that call. */
export function conversationPath(c: Pick<ConversationSummary, "id" | "firstSeen" | "startedAt">, call?: CallRef): string {
  const since = Math.min(c.firstSeen, c.startedAt ?? c.firstSeen);
  const path = `/conversations/${encodeURIComponent(c.id)}?since=${Math.floor(since)}`;
  return call ? `${path}&call=${call.kind}:${call.at}` : path;
}

/** The call a conversation page's `call` parameter names. */
export function callOf(param: string | null): CallRef | undefined {
  const [kind, at] = param?.split(":") ?? [];
  const time = Number(at);
  return (kind === "llm" || kind === "tool") && Number.isFinite(time) ? { kind, at: time } : undefined;
}

/** What a conversation's page needs from the list that opened it. */
export interface ConversationLinkState {
  title?: string;
  /** The list's query, for the way back. */
  back?: string;
}

/** Conversations, one row each, each opening its conversation's page. */
export function ConversationTable({ conversations, search, emptyText }: {
  conversations: readonly ConversationSummary[];
  /** The list's query, which a conversation's page links back to. */
  search: string;
  emptyText?: string;
}) {
  const now = useNow(5_000);
  const navigate = useNavigate();
  const withCost = conversations.some((c) => (c.costUsd ?? 0) > 0);
  const open = (c: ConversationSummary) =>
    navigate(conversationPath(c), { state: { title: conversationTitle(c), back: search } satisfies ConversationLinkState });
  return (
    <div className="at-table-scroll">
      <table className="at-table at-conversations">
        <thead>
          <tr>
            <th>Conversation</th>
            <th>Agent</th>
            <th>Tools</th>
            <th className="is-num">Last activity</th>
            <th className="is-num">Duration</th>
            <th className="is-num">LLM calls</th>
            <th className="is-num">Tool calls</th>
            <th className="is-num">Errors</th>
            <th className="is-num">Tokens</th>
            {withCost && <th className="is-num">Cost</th>}
          </tr>
        </thead>
        <tbody>
          {conversations.map((c) => (
            <tr key={c.id} tabIndex={0} onClick={() => open(c)} onKeyDown={(e) => e.key === "Enter" && open(c)}>
              <td className="is-name at-title-cell">
                <ConversationName conversation={c} />
              </td>
              <td>
                <span className={`at-agent at-harness-${harnessKey(c.agent)}`}>
                  <span className="at-swatch" aria-hidden="true" />
                  {agentName(c.agent)}
                </span>
              </td>
              <td className="at-tools-cell">
                {c.tools.slice(0, TOOLS_SHOWN).map((t) => (
                  <span key={t.name} className={`at-tool-chip${t.failures ? " has-failures" : ""}`} title={`${compact(t.calls)} calls, ${compact(t.failures)} failed`}>
                    {t.name}
                  </span>
                ))}
                {c.tools.length > TOOLS_SHOWN && <span className="at-muted">+{c.tools.length - TOOLS_SHOWN}</span>}
              </td>
              <td className="is-num at-muted">{ago(c.lastSeen, now)}</td>
              <td className="is-num">{duration(lasted(c))}</td>
              <td className="is-num">{compact(c.llmCalls)}</td>
              <td className="is-num">{compact(c.toolCalls)}</td>
              <td className={`is-num${c.errors ? " at-error-count" : ""}`}>{compact(c.errors)}</td>
              <td className="is-num">{compact(c.inputTokens + c.outputTokens)}</td>
              {withCost && <td className="is-num">{c.costUsd ? usd(c.costUsd) : <span className="at-empty">—</span>}</td>}
            </tr>
          ))}
          {conversations.length === 0 && (
            <tr>
              <td className="at-table-empty" colSpan={withCost ? 10 : 9}>
                <strong>No conversations.</strong>
                {emptyText ?? "Pick a longer range, or another agent."}
              </td>
            </tr>
          )}
        </tbody>
      </table>
    </div>
  );
}

/** A conversation's title, or its short ID when nothing in the range names it. */
function ConversationName({ conversation: c }: { conversation: ConversationSummary }) {
  const title = conversationTitle(c);
  if (title) return <span className="at-title-text" title={title}>{title}</span>;
  return <span className="at-title-text at-muted" title="No prompt or title in this range">Conversation {shortId(c.id)}</span>;
}
