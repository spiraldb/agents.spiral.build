import { Link } from "react-router-dom";

import type { ConversationLinkState } from "./ConversationTable.tsx";

import { useNow } from "../data/now.ts";
import { projectPath } from "../data/projects.ts";
import type { Trace } from "../data/traces.ts";
import { agentName, ago, compact, harnessKey, repoName } from "../format.ts";

/** Where a trace's session page is, scrolled to the prompt that starts it. */
export function tracePath(t: Trace): string {
  const at = Math.floor(t.startedAt);
  const focus = t.promptOnly ? `prompt=${at}` : `trace=${encodeURIComponent(t.id)}`;
  return projectPath(`/sessions/${encodeURIComponent(t.sessionId)}?since=${at}&${focus}`);
}

/** Traces, best first, each a link to its turn in its session. */
export function TraceList({ traces, search, emptyText }: {
  traces: readonly Trace[];
  /** The list's query, which a session's page links back to. */
  search: string;
  emptyText: string;
}) {
  const now = useNow(5_000);
  if (traces.length === 0) return <p className="at-note">{emptyText}</p>;
  return (
    <ol className="at-list at-traces">
      {traces.map((t) => (
        <li key={t.id}>
          <Link to={tracePath(t)} state={{ back: search } satisfies ConversationLinkState}>
            <span className="at-trace-prompt">{t.prompt}</span>
            {t.response && <span className="at-trace-response">{t.response}</span>}
            <span className="at-trace-meta">
              <span className={`at-agent at-harness-${harnessKey(t.agent)}`}>
                <span className="at-swatch" aria-hidden="true" />
                {agentName(t.agent)}
              </span>
              {repoName(t.repo) && <span className="at-mono">{repoName(t.repo)}</span>}
              <span>{ago(t.endedAt, now)}</span>
              {!t.promptOnly && <span>{compact(t.toolCalls)} tool calls{t.toolFailures > 0 && <span className="at-error-count">, {compact(t.toolFailures)} failed</span>}</span>}
              {t.alike > 1 && <span title={`${compact(t.alike)} of the turns found ask the same`}>{compact(t.alike)} alike</span>}
              {t.byWords && <span>Has every word</span>}
            </span>
          </Link>
        </li>
      ))}
    </ol>
  );
}
