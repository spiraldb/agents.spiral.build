import { Page } from "@spiraldb/appkit";
import { Button, NativeSelect, SearchField, SegmentedControl, Spinner } from "@spiraldb/react/controls";
import { useEffect, useState, type FormEvent } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { Fact, Facts } from "../components/Facts.tsx";
import { SubagentTag } from "../components/Subagents.tsx";
import { search, searchSimilar, type SearchMatch, type SimilarMatch } from "../data/insights.ts";
import type { Session } from "../data/liveStore.ts";
import { clock } from "../format.ts";
import { sessionTitle } from "../sessionTitle.ts";
import { isDemoProject } from "../data/projects.ts";

/** How far back a search reaches: words scan every prompt and tool input in the window, and
 * meaning searches the prompts in it. */
const WINDOWS = [
  { key: "15m", label: "Past 15 minutes", ms: 15 * 60_000 },
  { key: "1h", label: "Past hour", ms: 60 * 60_000 },
  { key: "6h", label: "Past 6 hours", ms: 6 * 60 * 60_000 },
] as const;
const DEFAULT_WINDOW = WINDOWS[1];

type Mode = "words" | "meaning";
const MODES = [
  { value: "words", label: "Words" },
  { value: "meaning", label: "Meaning" },
] as const;

const DESCRIPTION: Record<Mode, string> = {
  words:
    "Find a phrase in what users asked and what agents ran: prompts, commands, file paths and search patterns. Matches ignore case; the newest 60 come back.",
  meaning:
    "Find what users asked by meaning, in any wording or language. Spiral's vector search ranks the prompts in the window nearest your phrase; each text shows once.",
};

type Found =
  | { mode: "words"; matches: SearchMatch[]; sessions: Map<string, Session> }
  | { mode: "meaning"; matches: SimilarMatch[]; sessions: Map<string, Session> };

/**
 * Finds what users asked and what tools were given, either by their words, which Spiral's scan
 * filters for, or by meaning, which Spiral's vector search ranks.
 */
export function SearchPage() {
  const [params, setParams] = useSearchParams();
  const query = params.get("q") ?? "";
  // Only the demo has the Vector Indexes that searching by meaning reads.
  const canMean = isDemoProject();
  const mode: Mode = canMean && params.get("mode") === "meaning" ? "meaning" : "words";
  const reach = WINDOWS.find((w) => w.key === params.get("window")) ?? DEFAULT_WINDOW;
  const [draft, setDraft] = useState(query);
  const [found, setFound] = useState<Found>();
  const [error, setError] = useState<string>();
  const [searching, setSearching] = useState(false);

  const update = (next: { q?: string; window?: string; mode?: Mode }) => {
    const merged = { q: query, window: reach.key, mode, ...next };
    setParams({
      ...(merged.q ? { q: merged.q } : {}),
      ...(merged.mode !== "words" ? { mode: merged.mode } : {}),
      ...(merged.window !== DEFAULT_WINDOW.key ? { window: merged.window } : {}),
    });
  };

  useEffect(() => {
    setFound(undefined);
    setError(undefined);
    if (query.trim().length < 2) return;
    const controller = new AbortController();
    setSearching(true);
    const read: Promise<Found> =
      mode === "meaning"
        ? searchSimilar(query, Date.now() - reach.ms, controller.signal).then((f) => ({ mode, ...f }))
        : search(query, Date.now() - reach.ms, controller.signal).then((f) => ({ mode, ...f }));
    read
      .then(setFound, (e: unknown) => !controller.signal.aborted && setError(e instanceof Error ? e.message : String(e)))
      .finally(() => !controller.signal.aborted && setSearching(false));
    return () => controller.abort();
  }, [query, mode, reach]);

  const submit = (e: FormEvent) => {
    e.preventDefault();
    update({ q: draft.trim() });
  };

  return (
    <Page layout="workspace" title="Search" description={DESCRIPTION[mode]}>
      <form className="at-toolbar" role="search" onSubmit={submit}>
        {canMean && <SegmentedControl label="Match by" value={mode} options={MODES} onValueChange={(next) => update({ mode: next })} />}
        <SearchField
          className="at-search"
          label={mode === "meaning" ? "Describe what users asked" : "Search prompts and tool calls"}
          placeholder={mode === "meaning" ? "the mobile layout scrolls sideways…" : "git push, migrations, a file name…"}
          value={draft}
          onValueChange={setDraft}
        />
        <NativeSelect aria-label="How far back" className="at-select" value={reach.key} onChange={(e) => update({ window: e.target.value })}>
          {WINDOWS.map((w) => (
            <option key={w.key} value={w.key}>{w.label}</option>
          ))}
        </NativeSelect>
        <Button type="submit" variant="primary" disabled={draft.trim().length < 2}>Search</Button>
      </form>

      {searching && (
        <p className="at-note at-loading">
          <Spinner size="sm" />
          Searching…
        </p>
      )}
      {error && <p className="at-error">The search failed: {error}</p>}
      {found && !searching && (found.mode === "words" ? <WordMatches found={found} query={query} /> : <MeaningMatches found={found} />)}
    </Page>
  );
}

function WordMatches({ found, query }: { found: Extract<Found, { mode: "words" }>; query: string }) {
  const { matches, sessions } = found;
  return (
    <section className="at-results">
      {matches.length === 0 ? (
        <p className="at-note">Nothing in the range mentions the search.</p>
      ) : (
        <Facts>
          <Fact label={matches.length === 60 ? "Matches, newest" : "Matches"}>{matches.length}</Fact>
        </Facts>
      )}
      {matches.length > 0 && (
        <ol className="at-list at-matches">
          {matches.map((m, i) => (
            <li key={`${m.sessionId}:${m.at}:${i}`}>
              <time>{clock(m.at)}</time>
              <span className="at-event-name">{m.name}</span>
              <div className="at-match-body">
                <p className="at-match-snippet"><Highlight text={m.snippet} query={query} /></p>
                {m.sessionId && <SessionLink id={m.sessionId} session={sessions.get(m.sessionId)} />}
              </div>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}

function MeaningMatches({ found }: { found: Extract<Found, { mode: "meaning" }> }) {
  const { matches, sessions } = found;
  return (
    <section className="at-results">
      {matches.length === 0 ? (
        <p className="at-note">No prompt in the range is close to the search.</p>
      ) : (
        <Facts>
          <Fact label="Closest prompts">{matches.length}</Fact>
        </Facts>
      )}
      {matches.length > 0 && (
        <ol className="at-list at-matches">
          {matches.map((m, i) => (
            <li key={`${m.sessionId}:${m.at}:${i}`}>
              <time>{m.at === null ? "" : clock(m.at)}</time>
              <span className="at-similarity" title="How close in meaning, from 0 to 100">{Math.round(m.score * 100)} similar</span>
              <div className="at-match-body">
                <p className="at-match-snippet">{m.snippet}</p>
                <SessionLink id={m.sessionId} session={sessions.get(m.sessionId)} />
              </div>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}

function SessionLink({ id, session }: { id: string; session: Session | undefined }) {
  return (
    <Link to={`/sessions/${encodeURIComponent(id)}`} className="at-feed-session">
      {session?.parentId && <SubagentTag session={session} />}
      {session ? sessionTitle(session) : id}
    </Link>
  );
}

/** `text` with each case-insensitive occurrence of `query` marked. */
function Highlight({ text, query }: { text: string; query: string }) {
  const needle = query.trim().toLowerCase();
  if (!needle) return <>{text}</>;
  const parts: React.ReactNode[] = [];
  const lower = text.toLowerCase();
  let from = 0;
  for (let at = lower.indexOf(needle); at >= 0; at = lower.indexOf(needle, at + needle.length)) {
    parts.push(text.slice(from, at), <mark key={at}>{text.slice(at, at + needle.length)}</mark>);
    from = at + needle.length;
  }
  parts.push(text.slice(from));
  return <>{parts}</>;
}
