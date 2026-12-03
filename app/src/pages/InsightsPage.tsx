import { Page, Section } from "@spiraldb/appkit";
import { Spinner } from "@spiraldb/react/controls";
import { useEffect, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { Fact, Facts } from "../components/Facts.tsx";
import { MeterList, type Meter } from "../components/MeterList.tsx";
import { RangeSelect, rangeByKey } from "../components/TimeControls.tsx";
import { loadInsights, type Insights } from "../data/insights.ts";
import { pollLoop } from "../data/poll.ts";
import { compact, duration, modelName, repoName } from "../format.ts";

/** The range the page reads unless its URL names another. */
const DEFAULT_RANGE = rangeByKey("30m");
/** How often the page reads its window again: about once per replay batch. */
const REFRESH_MS = 10_000;

const PUSHBACK: Record<string, string> = {
  non_pushback: "Went along with the agent",
  correction: "Corrected the agent",
  failure_report: "Reported a failure",
  rejection: "Rejected the work",
};

const percent = (part: number, whole: number) => `${whole ? Math.round((part / whole) * 100) : 0}%`;

export function InsightsPage() {
  const [params, setParams] = useSearchParams();
  const range = params.get("range") ? rangeByKey(params.get("range")) : DEFAULT_RANGE;
  /** The newest counts read, and the range they cover. */
  const [shown, setShown] = useState<{ rangeKey: string; insights: Insights }>();
  const [error, setError] = useState<string>();

  // The window moves with the clock: read it again every REFRESH_MS while the page shows.
  useEffect(() => {
    let controller: AbortController | undefined;
    setError(undefined);
    const stop = pollLoop(
      async () => {
        controller = new AbortController();
        try {
          const insights = await loadInsights(Date.now() - range.ms, controller.signal);
          setShown({ rangeKey: range.key, insights });
          setError(undefined);
        } catch (e) {
          if (!controller.signal.aborted) setError(e instanceof Error ? e.message : String(e));
          throw e;
        }
      },
      { minIntervalMs: REFRESH_MS, errorDelayMs: REFRESH_MS },
    );
    return () => {
      stop();
      controller?.abort();
    };
  }, [range]);

  const insights = shown?.insights;
  const outcomes = useMemo(() => outcomeMeters(insights?.outcomes), [insights]);

  return (
    <Page
      layout="workspace"
      title="Insights"
      description={
        <>
          <p>
            What agents did and how sessions ended. Tool, command, prompt and file counts cover the rows observed in the range;
            outcomes cover the sessions that ended in it.
          </p>
          <Facts className="at-page-facts">
            <Fact label="Counts again every">{duration(REFRESH_MS)}</Fact>
          </Facts>
        </>
      }
      actions={
        <RangeSelect
          range={range}
          onRange={(next) => setParams(next.key === DEFAULT_RANGE.key ? {} : { range: next.key }, { replace: true })}
        />
      }
    >
      <Section
        title="Outcomes"
        description={
          <>
            <p>SWE-chat's success score, out of 100, for the sessions that ended in the range.</p>
            <Facts className="at-section-facts">
              <Fact label="Sessions ended">{compact(outcomes.ended)}</Fact>
              <Fact label="Average success">{outcomes.ended > 0 ? Math.round(outcomes.mean) : "–"}</Fact>
            </Facts>
          </>
        }
      >
        <div className="at-insight-grid">
          <Panel title="Sessions by success score">
            <MeterList label="Sessions by success score" meters={outcomes.bands} />
          </Panel>
          <Panel title="Average success by user persona">
            <MeterList label="Average success by user persona" meters={outcomes.personas} max={100} />
          </Panel>
          <Panel title="Average success with and without subagents">
            <MeterList label="Average success with and without subagents" meters={outcomes.subagents} max={100} />
          </Panel>
          <Panel title="Average success by model">
            <MeterList label="Average success by model" meters={outcomes.models} max={100} />
          </Panel>
        </div>
      </Section>

      {error && <p className="at-error">Cannot read the insights: {error}</p>}
      {!insights && !error && (
        <p className="at-note at-loading">
          <Spinner size="sm" />
          Counting the rows…
        </p>
      )}
      {insights && (
        <WindowInsights insights={insights} isStale={shown.rangeKey !== range.key} subagentTypes={outcomes.subagentTypes} />
      )}
    </Page>
  );
}

function Panel({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <figure className="at-panel">
      <figcaption>{title}</figcaption>
      {children}
    </figure>
  );
}

function WindowInsights({ insights, isStale, subagentTypes }: {
  insights: Insights;
  isStale: boolean;
  subagentTypes: Meter[];
}) {
  const calls = insights.tools.reduce((sum, t) => sum + t.calls, 0);
  const tools: Meter[] = insights.tools
    .filter((t) => t.name)
    .sort((a, b) => b.calls - a.calls)
    .slice(0, 12)
    .map((t) => ({
      key: t.name!,
      label: t.name!,
      value: t.calls,
      figure: `${compact(t.calls)}, ${percent(t.failures, t.calls)} failed`,
      detail: `${t.name}: ${t.calls} calls, ${t.failures} failed`,
    }));
  const bashTotal = insights.bash.reduce((sum, b) => sum + b.count, 0);
  const bash: Meter[] = insights.bash
    .sort((a, b) => b.count - a.count)
    .map((b) => ({
      key: b.category ?? "none",
      label: b.category ?? "Not categorized (subagents)",
      value: b.count,
      figure: `${compact(b.count)}, ${percent(b.count, bashTotal)}`,
    }));
  const prompts = insights.prompts.reduce((sum, p) => sum + p.count, 0);
  const byIntent = new Map<string, number>();
  const byPushback = new Map<string, number>();
  for (const p of insights.prompts) {
    byIntent.set(p.intent ?? "not classified", (byIntent.get(p.intent ?? "not classified") ?? 0) + p.count);
    const pushback = p.pushback ? (PUSHBACK[p.pushback] ?? p.pushback) : "Not classified";
    byPushback.set(pushback, (byPushback.get(pushback) ?? 0) + p.count);
  }
  const share = (entries: Map<string, number>): Meter[] =>
    [...entries]
      .sort((a, b) => b[1] - a[1])
      .map(([label, count]) => ({ key: label, label, value: count, figure: `${compact(count)}, ${percent(count, prompts)}` }));
  const corrected = (byPushback.get(PUSHBACK.correction) ?? 0) + (byPushback.get(PUSHBACK.rejection) ?? 0) + (byPushback.get(PUSHBACK.failure_report) ?? 0);

  return (
    <div className={`at-window${isStale ? " is-stale" : ""}`}>
      <Section
        title="Tools"
        description={
          <>
            <p>
              A call failed when its result is a tool error or a command's nonzero exit code. Subagents' results do not name their
              tool, so their failures are counted apart.
            </p>
            <Facts className="at-section-facts">
              <Fact label="Tool calls">{compact(calls)}</Fact>
              <Fact label="Subagent results failed">{compact(insights.subagentFailures)}</Fact>
            </Facts>
          </>
        }
      >
        <div className="at-insight-grid">
          <Panel title="Tool calls, and the share that failed">
            <MeterList label="Tool calls" meters={tools} />
          </Panel>
          <Panel title="Bash commands by kind">
            <MeterList label="Bash commands by kind" meters={bash} />
          </Panel>
        </div>
      </Section>

      <Section
        title="Prompts"
        description={
          <>
            <p>Prompts classified by SWE-chat. Pushback is a prompt that corrected the agent, reported a failure or rejected its work.</p>
            <Facts className="at-section-facts">
              <Fact label="Prompts">{compact(prompts)}</Fact>
              <Fact label="Prompts with pushback">{percent(corrected, prompts)}</Fact>
            </Facts>
          </>
        }
      >
        <div className="at-insight-grid">
          <Panel title="What users asked for">
            <MeterList label="Prompts by intent" meters={share(byIntent)} />
          </Panel>
          <Panel title="How users responded to the agent">
            <MeterList label="Prompts by pushback" meters={share(byPushback)} />
          </Panel>
          {subagentTypes.length > 0 && (
            <Panel title="Subagents by type">
              <MeterList label="Subagents by type" meters={subagentTypes} />
            </Panel>
          )}
        </div>
      </Section>

      <Section
        title="Most-touched files"
        description={
          <>
            The files tools read, edited or wrote most in the range, from each call's file path. Paths are as each user's machine
            named them.
          </>
        }
      >
        <div className="at-table-scroll">
          <table className="at-table at-files-table">
            <thead>
              <tr>
                <th>File</th>
                <th>Repository</th>
                <th className="is-num">Reads</th>
                <th className="is-num">Changes</th>
              </tr>
            </thead>
            <tbody>
              {insights.files.map((f) => (
                <tr key={`${f.repo}:${f.file}`}>
                  <td className="at-mono at-file" title={f.file}>{shortPath(f.file)}</td>
                  <td className="at-mono">{f.repo ? <Link to={`/sessions?repo=${encodeURIComponent(repoName(f.repo) ?? f.repo)}`}>{repoName(f.repo)}</Link> : "—"}</td>
                  <td className="is-num">{compact(f.reads)}</td>
                  <td className="is-num">{compact(f.changes)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </Section>
    </div>
  );
}

/** A path's last three parts, which name the file within its project. */
function shortPath(path: string): string {
  const parts = path.split("/").filter(Boolean);
  return parts.length > 3 ? `…/${parts.slice(-3).join("/")}` : path;
}

/** Outcome meters from the window's ended sessions, as the rollups report them. */
function outcomeMeters(outcomes: Insights["outcomes"] | undefined) {
  type Ended = Insights["outcomes"]["ended"][number];
  const ended = outcomes?.ended ?? [];
  const mean = (group: readonly Ended[]) => (group.length ? group.reduce((sum, s) => sum + s.success, 0) / group.length : 0);
  const averages = (groups: Map<string, Ended[]>, limit: number): Meter[] =>
    [...groups]
      .filter(([, group]) => group.length > 0)
      .sort((a, b) => b[1].length - a[1].length)
      .slice(0, limit)
      .map(([label, group]) => ({
        key: label,
        label,
        value: mean(group),
        figure: `${Math.round(mean(group))}, ${compact(group.length)} sessions`,
      }));
  const groupBy = (key: (s: Ended) => string | undefined) => {
    const groups = new Map<string, Ended[]>();
    for (const s of ended) {
      const k = key(s);
      if (k) groups.set(k, [...(groups.get(k) ?? []), s]);
    }
    return groups;
  };

  const bands: Meter[] = [80, 60, 40, 20, 0].map((low) => {
    const count = ended.filter((s) => s.success >= low && (low === 80 || s.success < low + 20)).length;
    return { key: String(low), label: low === 80 ? "80 to 100" : `${low} to ${low + 19}`, value: count, figure: `${compact(count)}, ${percent(count, ended.length)}` };
  });
  return {
    ended: ended.length,
    mean: mean(ended),
    bands,
    personas: averages(groupBy((s) => s.persona ?? undefined), 6),
    subagents: averages(groupBy((s) => (s.usedSubagents ? "Used subagents" : "No subagents")), 2),
    models: averages(groupBy((s) => modelName(s.model ?? undefined)), 6),
    subagentTypes: (outcomes?.subagentTypes ?? []).map(({ type, count }) => ({ key: type, label: type, value: count, figure: compact(count) })),
  };
}
