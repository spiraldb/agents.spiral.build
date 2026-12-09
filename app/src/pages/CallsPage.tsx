import { Page } from "@spiraldb/appkit";
import { Checkbox, NativeSelect, Tabs } from "@spiraldb/react/controls";
import { Link, useSearchParams } from "react-router-dom";

import { conversationPath } from "../components/ConversationTable.tsx";
import { LoadState, ReadTime, SelectionBar } from "../components/Dashboard.tsx";
import { agentsIn, measures, modelOf, totalsBy, useActivity, type ActivityGroup } from "../data/activity.ts";
import { callsUrl, loadCalls, type Call, type CallType } from "../data/calls.ts";
import { useLoad } from "../data/load.ts";
import { agentName, clock, compact, harnessKey, took, usd } from "../format.ts";

/** The newest LLM calls or tool calls in the range, of one model or tool, or only failed ones. */
export function CallsPage() {
  const { selection, activity } = useActivity();
  const [params, setParams] = useSearchParams();
  const type: CallType = params.get("type") === "tool" ? "tool" : "llm";
  const model = params.get("model") ?? undefined;
  const tool = params.get("tool") ?? undefined;
  const failed = params.get("failed") === "true";
  const url = callsUrl(selection.query, type, type === "llm" ? { model } : { tool, failed });
  const loaded = useLoad(url, () => loadCalls(url));
  const set = (change: (next: URLSearchParams) => void) =>
    setParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        change(next);
        return next;
      },
      { replace: true },
    );
  const groups = activity?.groups ?? [];
  const models = ranked(groups, modelOf, measures.llmCalls);
  const tools = ranked(groups, (g) => (g.kind === "tool_result" ? g.tool : undefined), measures.toolCalls);

  return (
    <Page layout="workspace" title="Calls" description="The newest model requests and tool calls in the range, each linked to its conversation.">
      <Tabs.Root
        value={type}
        onValueChange={(value) =>
          set((next) => {
            next.set("type", value);
            next.delete("model");
            next.delete("tool");
            next.delete("failed");
          })
        }
      >
        <Tabs.List aria-label="Call types">
          <Tabs.Trigger value="llm">LLM calls</Tabs.Trigger>
          <Tabs.Trigger value="tool">Tool calls</Tabs.Trigger>
        </Tabs.List>
      </Tabs.Root>
      <SelectionBar selection={selection} agents={agentsIn(groups)}>
        {type === "llm" ? (
          <NativeSelect aria-label="Model" className="at-select" value={model ?? ""} onChange={(e) => set((next) => (e.target.value ? next.set("model", e.target.value) : next.delete("model")))}>
            <option value="">All models</option>
            {withPicked(models, model).map((name) => (
              <option key={name} value={name}>{name}</option>
            ))}
          </NativeSelect>
        ) : (
          <>
            <NativeSelect aria-label="Tool" className="at-select" value={tool ?? ""} onChange={(e) => set((next) => (e.target.value ? next.set("tool", e.target.value) : next.delete("tool")))}>
              <option value="">All tools</option>
              {withPicked(tools, tool).map((name) => (
                <option key={name} value={name}>{name}</option>
              ))}
            </NativeSelect>
            <Checkbox label="Failed only" checked={failed} onCheckedChange={(checked) => set((next) => (checked === true ? next.set("failed", "true") : next.delete("failed")))} />
          </>
        )}
        <ReadTime loaded={loaded} />
      </SelectionBar>
      <LoadState loaded={loaded} what="calls" />
      {loaded.status === "ready" && <CallTable calls={loaded.value} type={type} />}
    </Page>
  );
}

/** The names `nameOf` gives the groups, most `measure` first. */
function ranked(groups: readonly ActivityGroup[], nameOf: (g: ActivityGroup) => string | undefined, measure: (g: ActivityGroup) => number): string[] {
  const sums = totalsBy(groups, nameOf, (sum: number, g) => sum + measure(g), () => 0);
  return [...sums].filter(([, sum]) => sum > 0).sort((a, b) => b[1] - a[1]).map(([name]) => name);
}

/** `names`, with the picked one first when the range has none of it. */
function withPicked(names: string[], picked: string | undefined): string[] {
  return picked && !names.includes(picked) ? [picked, ...names] : names;
}

function CallTable({ calls, type }: { calls: Call[]; type: CallType }) {
  const withCost = calls.some((c) => (c.costUsd ?? 0) > 0);
  const isTimed = calls.some((c) => c.durationMs !== undefined);
  const columns = (type === "llm" ? 7 : 5) + Number(withCost) + Number(isTimed);
  return (
    <>
      <p className="at-note">The {compact(calls.length)} newest in the range.</p>
      <div className="at-table-scroll">
        <table className="at-table">
          <thead>
            <tr>
              <th>Time</th>
              <th>Agent</th>
              <th>{type === "llm" ? "Model" : "Tool"}</th>
              {type === "tool" && <th>Result</th>}
              {isTimed && <th className="is-num">Took</th>}
              {type === "llm" && <th className="is-num">Input</th>}
              {type === "llm" && <th className="is-num">Output</th>}
              {type === "llm" && <th className="is-num">Cache read</th>}
              {withCost && <th className="is-num">Cost</th>}
              <th>Conversation</th>
            </tr>
          </thead>
          <tbody>
            {calls.map((c, i) => (
              <tr key={`${c.sessionId}-${c.observedAt}-${i}`}>
                <td className="at-muted">{clock(c.at ?? c.observedAt)}</td>
                <td>
                  <span className={`at-agent at-harness-${harnessKey(c.agent)}`}>
                    <span className="at-swatch" aria-hidden="true" />
                    {agentName(c.agent)}
                  </span>
                </td>
                <td className={type === "llm" ? "at-mono" : "is-name"}>{(type === "llm" ? c.model : c.tool) ?? <span className="at-empty">—</span>}</td>
                {type === "tool" && <td>{c.failed ? <span className="at-failed">Failed</span> : <span className="at-muted">Returned</span>}</td>}
                {isTimed && <td className="is-num">{c.durationMs !== undefined ? took(c.durationMs) : <span className="at-empty">—</span>}</td>}
                {type === "llm" && <td className="is-num">{compact(c.inputTokens ?? 0)}</td>}
                {type === "llm" && <td className="is-num">{compact(c.outputTokens ?? 0)}</td>}
                {type === "llm" && <td className="is-num">{compact(c.cacheReadTokens ?? 0)}</td>}
                {withCost && <td className="is-num">{c.costUsd ? usd(c.costUsd) : <span className="at-empty">—</span>}</td>}
                <td>
                  {c.conversationId ? (
                    <Link className="at-row-link at-mono" to={conversationPath({ id: c.conversationId, firstSeen: c.observedAt, startedAt: undefined }, { kind: type, at: c.at ?? c.observedAt })}>
                      {shortId(c.conversationId)}
                    </Link>
                  ) : (
                    <span className="at-empty">—</span>
                  )}
                </td>
              </tr>
            ))}
            {calls.length === 0 && (
              <tr>
                <td className="at-table-empty" colSpan={columns}>
                  <strong>No calls in this range.</strong>
                  {type === "llm" ? "No agent reported a model request's usage. Pick a longer range, or another agent." : "Pick a longer range, or clear the filters."}
                </td>
              </tr>
            )}
          </tbody>
        </table>
      </div>
    </>
  );
}

/** A conversation ID short enough for a table: its first eight characters. */
export function shortId(id: string): string {
  return id.length > 12 ? `${id.slice(0, 8)}…` : id;
}
