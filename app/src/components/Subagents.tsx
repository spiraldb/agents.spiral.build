import { Link } from "react-router-dom";

import type { Session } from "../data/liveStore.ts";
import { compact, duration, harnessKey } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";

/**
 * A subagent's type, such as `Explore` or `Plan`, as a tag before its title. A plugin's agent
 * shows its own name; the tag's title names the plugin.
 */
export function SubagentTag({ session }: { session: Session }) {
  const type = session.agentType ?? "Subagent";
  return (
    <span className="at-subagent-tag" title={type}>
      {type.slice(type.lastIndexOf(":") + 1)}
    </span>
  );
}

/** How much a subagent did: its tool calls and how long it ran. */
export function subagentWork(session: Session): string {
  const calls = session.toolCalls === 1 ? "1 tool call" : `${compact(session.toolCalls)} tool calls`;
  return `${calls} in ${duration(session.lastSeen - session.firstSeen)}`;
}

/**
 * The subagents a session's `Task` calls started, each a bar on one timeline from the first one's
 * start to the last one's end, so subagents that ran at the same time overlap.
 */
export function SubagentTimeline({ parent, subagents }: { parent: Session; subagents: readonly Session[] }) {
  const start = Math.min(...subagents.map((s) => s.firstSeen));
  const end = Math.max(...subagents.map((s) => s.lastSeen));
  const span = Math.max(1, end - start);
  const percent = (ms: number) => `${((ms / span) * 100).toFixed(2)}%`;
  return (
    <section className="at-section">
      <div>
        <h2 className="a-section">Subagents</h2>
        <p className="at-section-copy">
          {subagents.length === 1 ? "The subagent" : `The ${subagents.length} subagents`} this session's Task calls started.
          {subagents.length > 1 && <> The bars span the {duration(span)} from the first one's start, {duration(start - parent.firstSeen)} into
          the session, to the last one's end; bars that overlap ran at the same time.</>}
        </p>
      </div>
      <ol className="at-list at-subagents">
        {subagents.map((s) => (
          <li key={s.id} className={`at-harness-${harnessKey(s.harness)}`}>
            <Link to={`/sessions/${encodeURIComponent(s.id)}`} className="at-subagent-name">
              <SubagentTag session={s} />
              <span className="at-title-text">{sessionTitle(s)}</span>
            </Link>
            <span className="at-subagent-track" aria-hidden="true">
              <span
                className="at-subagent-bar"
                style={{ left: percent(s.firstSeen - start), width: `max(3px, ${percent(s.lastSeen - s.firstSeen)})` }}
              />
            </span>
            <span className="at-subagent-work">{subagentWork(s)}</span>
          </li>
        ))}
      </ol>
    </section>
  );
}
