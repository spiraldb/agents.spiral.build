import { useEffect, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { Icon } from "../components/Icon.tsx";
import { MeterList, type Meter } from "../components/MeterList.tsx";
import { RANGES, rangeByKey } from "../components/TimeControls.tsx";
import { loadInsights, type Insights } from "../data/insights.ts";
import { pollLoop } from "../data/poll.ts";
import { compact, modelName, repoName } from "../format.ts";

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
    <div className="at-page">
      <header className="at-page-head at-live-head">
        <div>
          <h1 className="a-title">Insights</h1>
          <p className="app-title-meta">
            What agents did and how sessions ended. Tool, command, prompt and file counts cover the rows observed in the past{" "}
            {range.span}; outcomes cover the sessions that ended in it. The page counts again every {REFRESH_MS / 1_000} seconds.
          </p>
        </div>
        <label className="app-select at-filter at-insights-range">
          <span className="sr-only">Time range</span>
          <select className="app-input" value={range.key} onChange={(e) => setParams(e.target.value === DEFAULT_RANGE.key ? {} : { range: e.target.value }, { replace: true })}>
            {RANGES.map((r) => (
              <option key={r.key} value={r.key}>{r.label}</option>
            ))}
          </select>
          <Icon name="expand_more" className="app-icon-sm" />
        </label>
      </header>

      <section className="at-section">
        <div>
          <h2 className="a-section">Outcomes</h2>
          <p className="at-section-copy">
            SWE-chat's success score, out of 100, for the {compact(outcomes.ended)} sessions that ended in the past {range.span}. The average is {Math.round(outcomes.mean)}.
          </p>
        </div>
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
      </section>

      {error && <p className="at-error">Cannot read the insights: {error}</p>}
      {!insights && !error && (
        <p className="at-note at-loading">
          <span className="app-spinner" aria-hidden="true" />
          Counting the past {range.span} of rows…
        </p>
      )}
      {insights && (
        <WindowInsights insights={insights} span={range.span} isStale={shown.rangeKey !== range.key} subagentTypes={outcomes.subagentTypes} />
      )}
    </div>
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

function WindowInsights({ insights, span, isStale, subagentTypes }: {
  insights: Insights;
  span: string;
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
      <section className="at-section">
        <div>
          <h2 className="a-section">Tools</h2>
          <p className="at-section-copy">
            {compact(calls)} tool calls in the past {span}. A call failed when its result is a tool error or a command's nonzero
            exit code. Subagents' results do not name their tool;{" "}
            {insights.subagentFailures === 1 ? "1 of them" : `${compact(insights.subagentFailures)} of them`} failed.
          </p>
        </div>
        <div className="at-insight-grid">
          <Panel title="Tool calls, and the share that failed">
            <MeterList label="Tool calls" meters={tools} />
          </Panel>
          <Panel title="Bash commands by kind">
            <MeterList label="Bash commands by kind" meters={bash} />
          </Panel>
        </div>
      </section>

      <section className="at-section">
        <div>
          <h2 className="a-section">Prompts</h2>
          <p className="at-section-copy">
            {compact(prompts)} prompts in the past {span}, classified by SWE-chat. In {percent(corrected, prompts)} of them the user
            corrected the agent, reported a failure or rejected its work.
          </p>
        </div>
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
      </section>

      <section className="at-section">
        <div>
          <h2 className="a-section">Most-touched files</h2>
          <p className="at-section-copy">
            The files tools read, edited or wrote most in the past {span}, from each call's file path. Paths are as each user's
            machine named them.
          </p>
        </div>
        <div className="at-table-scroll">
          <table className="app-table at-files-table">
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
                  <td className="is-mono at-file" title={f.file}>{shortPath(f.file)}</td>
                  <td className="is-mono">{f.repo ? <Link to={`/sessions?repo=${encodeURIComponent(repoName(f.repo) ?? f.repo)}`}>{repoName(f.repo)}</Link> : "—"}</td>
                  <td className="is-num">{compact(f.reads)}</td>
                  <td className="is-num">{compact(f.changes)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>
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
