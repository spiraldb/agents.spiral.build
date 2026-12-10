import { Page } from "@spiraldb/appkit";
import { Button, NativeSelect } from "@spiraldb/react/controls";
import { useSearchParams } from "react-router-dom";

import { ConversationTable } from "../components/ConversationTable.tsx";
import { LoadState, ReadTime, SelectionBar, TruncatedNote, staleClass } from "../components/Dashboard.tsx";
import { FleetTimeline } from "../components/FleetTimeline.tsx";
import { agentsIn, hasCost, useActivity } from "../data/activity.ts";
import { ORDERS, conversationsUrl, loadConversations, type Order } from "../data/conversations.ts";
import { useLoad } from "../data/load.ts";
import { compact } from "../format.ts";

/** Every session with events in the range, a page at a time, in the order the reader picks. */
export function ConversationsPage() {
  // The activity read names the range's agents and whether any reported a cost.
  const { selection, activity } = useActivity();
  const [params, setParams] = useSearchParams();
  const order: Order = ORDERS.find((o) => o.id === params.get("order"))?.id ?? "recent";
  const offset = Math.max(0, Number(params.get("offset")) || 0);
  const url = conversationsUrl(selection.query, order, offset);
  const loaded = useLoad(url, () => loadConversations(url), { keepPrevious: true });
  const page = loaded.status === "ready" ? loaded.value : undefined;
  const setParam = (name: string, value: string | undefined) =>
    setParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        if (value) next.set(name, value);
        else next.delete(name);
        if (name !== "offset") next.delete("offset");
        return next;
      },
      { replace: true },
    );
  const offered = ORDERS.filter((o) => o.id !== "cost" || (activity && hasCost(activity.groups)) || order === "cost");
  const search = params.size ? `?${params}` : "";

  return (
    <Page
      layout="workspace"
      title="Sessions"
      description="Each session is a top-level agent session and the subagents it started. Figures count its events in the range."
    >
      <SelectionBar selection={selection} agents={agentsIn(activity?.groups ?? [])}>
        <NativeSelect aria-label="Order" className="at-select" value={order} onChange={(e) => setParam("order", e.target.value === "recent" ? undefined : e.target.value)}>
          {offered.map((o) => (
            <option key={o.id} value={o.id}>{o.label}</option>
          ))}
        </NativeSelect>
        <ReadTime loaded={loaded} />
      </SelectionBar>
      <FleetTimeline selection={selection} search={search} />
      <LoadState loaded={loaded} what="sessions" />
      {loaded.status === "loading" && <ConversationTable conversations={undefined} search={search} />}
      {page && (
        <div className={["at-sessions", staleClass(loaded)].filter(Boolean).join(" ")}>
          {page.isTruncated && <TruncatedNote />}
          <ConversationTable
            conversations={page.conversations}
            search={search}
            emptyText={order === "errors" ? "No tool or model request failed in this range." : undefined}
          />
          {(page.offset > 0 || page.hasMore) && (
            <div className="at-pager">
              <span>
                {compact(page.offset + 1)}–{compact(page.offset + page.conversations.length)}
                {page.total !== undefined && ` of ${compact(page.total)}`}
              </span>
              <Button variant="ghost" size="sm" disabled={page.offset === 0} onClick={() => setParam("offset", page.offset > page.pageSize ? String(page.offset - page.pageSize) : undefined)}>
                Previous
              </Button>
              <Button variant="ghost" size="sm" disabled={!page.hasMore} onClick={() => setParam("offset", String(page.offset + page.pageSize))}>
                Next
              </Button>
            </div>
          )}
        </div>
      )}
    </Page>
  );
}
