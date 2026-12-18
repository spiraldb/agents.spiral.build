import { Icon, Page, SignInRequired, useProjectOnScreen } from "@spiraldb/appkit";
import { Button, CopyButton, Skeleton, Tabs } from "@spiraldb/react/controls";
import { useMemo, useState } from "react";
import { useLocation, useNavigate, useParams, useSearchParams } from "react-router-dom";

import { callOf, type CallRef, type ConversationLinkState } from "../components/ConversationTable.tsx";
import { LoadState, ReadTime } from "../components/Dashboard.tsx";
import { OutcomeCard } from "../components/Outcome.tsx";
import { SessionSkeleton } from "../components/SessionSkeleton.tsx";
import { SessionViews } from "../components/SessionViews.tsx";
import { Timeline } from "../components/Timeline.tsx";
import { TraceList } from "../components/TraceList.tsx";
import { Transcript, startOf, timeOf, usageOf } from "../components/Transcript.tsx";
import { conversationUrl, loadConversation, sessionsOf, transcriptMarkdown, type Conversation } from "../data/conversations.ts";
import { useLoad } from "../data/load.ts";
import { useProjects } from "../data/projects.ts";
import { isFailure } from "../data/sessionEvents.ts";
import { loadTrace, loadTraces, similarUrl, traceUrl, type Trace } from "../data/traces.ts";
import { agentName, clock, compact, duration, harnessKey, personName, repoName, shortId } from "../format.ts";
import { promptTitle } from "../sessionTitle.ts";

/** How far before the time the link names the conversation's read begins: the link knows when the
 * conversation's first row in its range arrived, not when the conversation began. */
const LOOKBACK_MS = 3_600_000;
/** How much further back each "read earlier events" reaches. */
const EARLIER_MS = 24 * 3_600_000;

/** A conversation: its facts and outcome, its transcript, and its runs on a timeline. */
export function ConversationPage() {
  const { id = "" } = useParams();
  const [params, setParams] = useSearchParams();
  const link = (useLocation().state ?? {}) as ConversationLinkState;
  const navigate = useNavigate();
  const since = Number(params.get("since")) || undefined;
  const fromMs = since === undefined ? undefined : since - LOOKBACK_MS;
  // The Project on screen when the page opened is where the session most likely is.
  const { current } = useProjects();
  const [hint] = useState(current?.id);
  const url = conversationUrl(id, fromMs, hint);
  const loaded = useLoad(url, () => loadConversation(id, url));
  const conversation = loaded.status === "ready" ? loaded.value : undefined;
  useProjectOnScreen(conversation?.project);
  const missing = loaded.status === "error" && loaded.httpStatus === 404;
  const title = link.title ?? firstTitle(conversation) ?? `Session ${shortId(id)}`;
  const call = callOf(params.get("call"));
  const traceId = params.get("trace") ?? undefined;
  const traceAt = traceId && conversation ? traceUrl(traceId, conversation.project) : undefined;
  const trace = useLoad(traceAt, () => loadTrace(traceAt!));
  const view = params.get("view") ?? (call ? "timeline" : "transcript");
  const setParam = (name: string, value: string) =>
    setParams(
      (prev) => {
        const next = new URLSearchParams(prev);
        next.set(name, value);
        return next;
      },
      { replace: true, state: link },
    );
  const readEarlier = since === undefined ? undefined : () => setParam("since", String(since - EARLIER_MS));

  return (
    <Page
      layout="workspace"
      title={loaded.status === "loading" && !link.title ? <Skeleton width="min(480px, 60%)" /> : clipTitle(title)}
      back={{ label: "Sessions", onClick: () => navigate(`/sessions${link.back ?? ""}`) }}
      actions={conversation && <CopyButton label="Copy the transcript as Markdown" value={transcriptMarkdown(title, sessionsOf(conversation)[0]?.events ?? [])} />}
    >
      {missing ? (
        // Outside the Projects this viewer can open, a session answers as if it did not exist:
        // a visitor is asked to sign in, and anyone else is told it was not found.
        <>
          <SignInRequired />
          <p className="at-note">
            No session {shortId(id)} in your Projects{since === undefined ? "" : " in the time read"}.
            {readEarlier && <Button variant="ghost" size="sm" onClick={readEarlier}>Read a day earlier</Button>}
          </p>
        </>
      ) : <LoadState loaded={loaded} what="the session" />}
      {loaded.status === "loading" && <SessionSkeleton />}
      {conversation && (conversation.events.length === 0 ? <p className="at-note">This session has no events in the read.</p> : <ConversationBody conversation={conversation} view={view} onView={(v) => setParam("view", v)} call={call} promptAt={Number(params.get("prompt")) || undefined} trace={trace.status === "ready" ? trace.value : undefined} readEarlier={readEarlier} />)}
      <ReadTime reads={[loaded]} />
    </Page>
  );
}

function ConversationBody({ conversation, view, onView, call, trace, promptAt, readEarlier }: {
  conversation: Conversation;
  view: string;
  onView: (view: string) => void;
  call?: CallRef;
  /** The turn a search opened the session at. */
  trace?: Trace;
  promptAt?: number;
  readEarlier?: () => void;
}) {
  const sessions = useMemo(() => sessionsOf(conversation), [conversation]);
  const byId = useMemo(() => new Map(sessions.map((s) => [s.id, s])), [sessions]);
  const top = sessions[0];
  const events = conversation.events;
  const { origin, end } = useMemo(() => span(events), [events]);
  const first = events.find((e) => e.agent || e.repo || e.user);
  const toolResults = events.filter((e) => e.kind === "tool_result");
  const errors = toolResults.filter(isFailure).length + events.filter((e) => e.kind === "api_error").length;
  const llmCalls = events.filter((e) => e.kind !== "session" && usageOf(e) > 0);
  const tokens = llmCalls.reduce((sum, e) => sum + usageOf(e), 0);
  const startsWithPrompt = top.events.some((e) => e.kind === "prompt");
  return (
    <>
      <dl className="at-facts">
        <div>
          <dt>Agent</dt>
          <dd>
            <span className={`at-agent at-harness-${harnessKey(first?.agent)}`}>
              <span className="at-swatch" aria-hidden="true" />
              {agentName(first?.agent)}
            </span>
          </dd>
        </div>
        {first?.repo && <div><dt>Repository</dt><dd className="at-mono">{repoName(first.repo)}</dd></div>}
        {first?.user && <div><dt>Developer</dt><dd className="at-mono" title={first.user}>{personName(first.user)}</dd></div>}
        <div><dt>Started</dt><dd>{clock(origin)}</dd></div>
        <div><dt>Duration</dt><dd>{duration(end - origin)}</dd></div>
        <div><dt>Prompts</dt><dd>{compact(events.filter((e) => e.kind === "prompt").length)}</dd></div>
        <div><dt>LLM calls</dt><dd>{compact(llmCalls.length)}</dd></div>
        <div><dt>Tool calls</dt><dd>{compact(toolResults.length)}</dd></div>
        <div><dt>Errors</dt><dd>{compact(errors)}</dd></div>
        <div><dt>Tokens</dt><dd>{compact(tokens)}</dd></div>
        {sessions.length > 1 && <div><dt>Subagents</dt><dd>{compact(sessions.length - 1)}</dd></div>}
      </dl>
      {!startsWithPrompt && readEarlier && (
        <p className="at-note at-read-earlier">
          The read starts after this session's first prompt.
          <Button variant="ghost" size="sm" onClick={readEarlier}>Read a day earlier</Button>
        </p>
      )}
      <SessionViews sessions={sessions} />
      {conversation.outcome && <OutcomeCard outcome={conversation.outcome} />}
      {trace && <SimilarTraces trace={trace} />}
      <Tabs.Root value={view} onValueChange={onView}>
        <Tabs.List aria-label="Session views">
          <Tabs.Trigger value="transcript">Transcript</Tabs.Trigger>
          <Tabs.Trigger value="timeline">Timeline</Tabs.Trigger>
        </Tabs.List>
        <Tabs.Content value="transcript">
          <Transcript session={top} sessions={byId} origin={origin} focusAt={trace?.startedAt ?? promptAt} />
        </Tabs.Content>
        <Tabs.Content value="timeline">
          <Timeline session={top} sessions={byId} origin={origin} end={end} call={call} />
        </Tabs.Content>
      </Tabs.Root>
    </>
  );
}

/** The turns of other sessions nearest `trace` by meaning, read when the reader opens them. */
function SimilarTraces({ trace }: { trace: Trace }) {
  const [isOpen, setOpen] = useState(false);
  const url = isOpen ? similarUrl(trace.id) : undefined;
  const similar = useLoad(url, () => loadTraces(url!));
  return (
    <details className="at-files at-similar" onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary>
        <Icon name="chevron-down" size={16} className="at-disclosure" />
        Similar turns
      </summary>
      <LoadState loaded={similar} what="similar turns" />
      {isOpen && similar.status === "loading" && <p className="at-note">Finding turns that do the same…</p>}
      {similar.status === "ready" && <TraceList traces={similar.value.traces} search="" emptyText="No other turn is near this one." />}
    </details>
  );
}

/** The first prompt of the conversation that states intent, as a title. */
function firstTitle(conversation: Conversation | undefined): string | undefined {
  for (const e of conversation?.events ?? []) {
    const title = e.kind === "prompt" && !e.parentSessionId ? promptTitle(e.prompt) : undefined;
    if (title) return title;
  }
  return undefined;
}

/** When the events began and ended, by the agent's clock where it reports one. */
function span(events: readonly Conversation["events"][number][]): { origin: number; end: number } {
  let origin = Infinity;
  let end = -Infinity;
  for (const e of events) {
    origin = Math.min(origin, startOf(e));
    end = Math.max(end, timeOf(e));
  }
  return { origin, end };
}

function clipTitle(title: string): string {
  const line = title.replace(/\s+/g, " ").trim();
  return line.length > 120 ? `${line.slice(0, 119)}…` : line;
}
