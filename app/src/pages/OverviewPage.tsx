import { Page, Section } from "@spiraldb/appkit";
import { Metric } from "@spiraldb/react/controls";
import { Link } from "react-router-dom";

import { ChartCard, EmptyRange, LoadState, ReadTime, SelectionBar } from "../components/Dashboard.tsx";
import { ConversationTable } from "../components/ConversationTable.tsx";
import { ReplayerControls } from "../components/ReplayerControls.tsx";
import { agentOf, agentsIn, hasCost, measures, modelOf, seriesBy, total, useActivity, type Activity } from "../data/activity.ts";
import { conversationsUrl, loadConversations } from "../data/conversations.ts";
import { isDemoProject } from "../data/projects.ts";
import { useLoad } from "../data/load.ts";
import type { Selection } from "../data/selection.ts";
import { compact, usd } from "../format.ts";

/** Conversations the Overview lists. */
const LATEST = 10;

/** What the agents did in the range: how many runs, model calls, tokens, tool calls and errors,
 * over time, and the conversations that ran last. */
export function OverviewPage() {
  const { selection, loaded, activity } = useActivity();
  return (
    <Page layout="workspace" title="Overview" description="What your agents did in the range, added up from their events when you open the page.">
      <SelectionBar selection={selection} agents={agentsIn(activity?.groups ?? [])}>
        <ReadTime loaded={loaded} />
      </SelectionBar>
      <LoadState loaded={loaded} what="activity" />
      {activity && (activity.groups.length === 0 ? <EmptyRange what="agent activity" /> : <Dashboard activity={activity} />)}
      <LatestConversations selection={selection} />
      {isDemoProject() && <ReplayerControls />}
    </Page>
  );
}

function Dashboard({ activity }: { activity: Activity }) {
  const { groups, buckets } = activity;
  const runs = total(groups, measures.agentRuns);
  const llmCalls = total(groups, measures.llmCalls);
  const tokens = total(groups, measures.tokens);
  const toolCalls = total(groups, measures.toolCalls);
  const errors = total(groups, measures.errors);
  const withCost = hasCost(groups);
  return (
    <>
      {activity.isTruncated && <TruncatedNote />}
      <div className="at-metrics">
        <Metric label="Agent runs" value={compact(runs)} />
        <Metric label="LLM calls" value={compact(llmCalls)} />
        <Metric label="Tokens" value={compact(tokens)} />
        <Metric label="Tool calls" value={compact(toolCalls)} />
        <Metric label="Errors" value={compact(errors)} />
        {withCost && <Metric label="Cost" value={usd(total(groups, measures.cost))} />}
      </div>
      <div className="at-charts">
        <ChartCard title="Agent runs" figure={compact(runs)} buckets={buckets} series={seriesBy(activity, "agents", agentOf, measures.agentRuns)} stacked />
        <ChartCard
          title="LLM calls"
          figure={compact(llmCalls)}
          buckets={buckets}
          series={seriesBy(activity, "models", modelOf, measures.llmCalls)}
          stacked
          note="No agent reported a model request's usage in this range."
        />
        <ChartCard title="Tokens" figure={compact(tokens)} buckets={buckets} series={seriesBy(activity, "models", modelOf, measures.tokens)} stacked />
        <ChartCard title="Tool calls" figure={compact(toolCalls)} buckets={buckets} series={seriesBy(activity, "tools", (g) => g.tool, measures.toolCalls)} stacked />
        <ChartCard
          title="Errors"
          figure={compact(errors)}
          buckets={buckets}
          series={seriesBy(activity, "tools", (g) => (g.kind === "api_error" ? "Model requests" : g.tool), measures.errors)}
          stacked
          note="No tool or model request failed in this range."
        />
        {withCost && <ChartCard title="Cost" figure={usd(total(groups, measures.cost))} buckets={buckets} series={seriesBy(activity, "models", modelOf, measures.cost)} stacked />}
      </div>
    </>
  );
}

/** Shown when the range had more groups than one read keeps apart. */
export function TruncatedNote() {
  return <p className="at-note">This range holds more groups than one read keeps apart, so the smallest are left out. Pick a shorter range for exact figures.</p>;
}

/** The conversations with the latest activity, as the Conversations page's first page lists them. */
function LatestConversations({ selection }: { selection: Selection }) {
  const url = conversationsUrl(selection.query, "recent", 0);
  const loaded = useLoad(url, () => loadConversations(url));
  return (
    <Section
      title="Latest conversations"
      description="The conversations whose events arrived last."
      actions={<Link className="at-source-link" to={`/conversations${selection.search}`}>All conversations</Link>}
    >
      <LoadState loaded={loaded} what="conversations" />
      {loaded.status === "ready" && <ConversationTable conversations={loaded.value.conversations.slice(0, LATEST)} search={selection.search} />}
    </Section>
  );
}
