import { Page, Section } from "@spiraldb/appkit";
import { Button, Callout, CopyButton, SearchField, Spinner, Status } from "@spiraldb/react/controls";
import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { AgentSetup } from "./AgentSetup.tsx";

import { loadProjects, projectApi, selectProject, useProjects, type ProjectChoice } from "../data/projects.ts";
import { ago } from "../format.ts";
import { api, ApiError } from "../spiral/session.ts";

interface ConnectStatus {
  ready: boolean;
  canManage: boolean;
  endpoint: string;
  keys: { id: string; prefix: string; createdBy: string; createdAt: number; lastUsedAt: number | null }[];
}

/** Connects an agent to the current Project: its tables, an ingest key, and each agent's settings. */
export function ConnectPage() {
  const { current } = useProjects();
  const [search, setSearch] = useSearchParams();
  // Studio sends the viewer back here with the request that created their new Project.
  const requestId = search.get("request_id");
  if (requestId) return <FinishNewProject requestId={requestId} onDone={() => setSearch({}, { replace: true })} />;
  if (!current || current.isDemo) return <ChooseProject />;
  return <ProjectConnect key={current.id} project={current.id} />;
}

type Finishing = { kind: "waiting" } | { kind: "rejected" } | { kind: "slow" } | { kind: "failed"; message: string };
interface NewProjectStatus {
  status: "pending" | "rejected" | "ready";
  projectId?: string;
}

/** How long to wait for Spiral to finish creating an approved Project. */
const FINISH_TRIES = 30;
const FINISH_EVERY_MS = 2000;

/** Back from Studio: connect the Project the viewer approved, once Spiral has created it. */
function FinishNewProject({ requestId, onDone }: { requestId: string; onDone: () => void }) {
  const [finishing, setFinishing] = useState<Finishing>({ kind: "waiting" });
  const done = useRef(onDone);
  done.current = onDone;
  useEffect(() => {
    let stopped = false;
    void (async () => {
      for (let attempt = 0; attempt < FINISH_TRIES; attempt++) {
        let got: NewProjectStatus;
        try {
          got = await api<NewProjectStatus>(`/api/new-projects/${encodeURIComponent(requestId)}`, { method: "POST" });
        } catch (e) {
          if (!stopped) setFinishing({ kind: "failed", message: e instanceof Error ? e.message : String(e) });
          return;
        }
        if (stopped) return;
        if (got.status === "ready" && got.projectId) {
          await loadProjects();
          selectProject(got.projectId);
          done.current();
          return;
        }
        if (got.status === "rejected") {
          setFinishing({ kind: "rejected" });
          return;
        }
        await new Promise((resolve) => setTimeout(resolve, FINISH_EVERY_MS));
      }
      if (!stopped) setFinishing({ kind: "slow" });
    })();
    return () => {
      stopped = true;
    };
  }, [requestId]);

  const back = <Button onClick={onDone}>Back to Connect</Button>;
  return (
    <Page layout="workspace" title="Connect an agent">
      {finishing.kind === "waiting" && (
        <p className="at-note at-loading"><Spinner size="sm" />Setting up your new Project…</p>
      )}
      {finishing.kind === "rejected" && (
        <Callout tone="info" title="No Project was created">
          <p>The request was declined, expired or could not finish.</p>
          {back}
        </Callout>
      )}
      {finishing.kind === "slow" && (
        <Callout tone="info" title="Spiral is still creating the Project">
          <p>Once it exists, it appears among your Projects.</p>
          {back}
        </Callout>
      )}
      {finishing.kind === "failed" && (
        <Callout tone="error" title="Connecting the new Project failed">
          <p>{finishing.message}</p>
          {back}
        </Callout>
      )}
    </Page>
  );
}

/** The demo takes no events: pick one of your Projects, or let Agents reach the one you want. */
function ChooseProject() {
  const { projects, access } = useProjects();
  const own = projects.filter((p) => !p.isDemo);
  // Changing access or creating a Project happens in Spiral, in another tab: list again on return.
  useEffect(() => {
    const reload = () => void loadProjects();
    window.addEventListener("focus", reload);
    return () => window.removeEventListener("focus", reload);
  }, []);

  return (
    <Page
      layout="workspace"
      title="Connect an agent"
      description={<p>The demo replays recorded sessions and takes no events. Send your own agents' telemetry to a Project of yours.</p>}
    >
      <Section title="Pick a Project" description="Agents writes your agents' events to the Project's own tables. Whoever can read the Project sees them.">
        {own.length > 0 ? (
          <ProjectPicker projects={own} />
        ) : (
          <p className="at-note">Agents can't reach any of your Projects yet.</p>
        )}
      </Section>
      {access && !access.allProjects && (
        <Section
          title="Let Agents reach every Project"
          description="Agents reaches only the Projects your Organization picked for it. Choose All projects in Spiral, and every Project, including the ones you create later, appears here."
        >
          {access.configurationUrl ? (
            <Button variant="primary" asChild>
              <a href={access.configurationUrl} target="_blank" rel="noreferrer">Choose Projects in Spiral</a>
            </Button>
          ) : (
            <p className="at-note">Change it in Spiral Studio, under your Organization's applications.</p>
          )}
          <p className="at-note">An Organization owner approves the change. For anyone else, Spiral asks an owner.</p>
        </Section>
      )}
      <Section title="Start a new Project">
        {access?.allProjects ? <CreateProject /> : (
          <>
            <p>
              Once Agents reaches every Project, create one here. Until then, create it in Spiral Studio or with the CLI,
              and pick it for Agents in Spiral.
            </p>
            <pre className="at-code"><code>spiral projects create --id-prefix my-agents</code></pre>
          </>
        )}
      </Section>
    </Page>
  );
}

/** From this many Projects on, the picker offers a search field. */
const SEARCH_FROM = 8;

/** The viewer's Projects to connect: a search field over a list that scrolls on its own. */
function ProjectPicker({ projects }: { projects: ProjectChoice[] }) {
  const [query, setQuery] = useState("");
  const needle = query.trim().toLowerCase();
  const matches = needle ? projects.filter((project) => project.id.includes(needle)) : projects;
  return (
    <div className="at-project-picker">
      {projects.length >= SEARCH_FROM && (
        <SearchField
          label={`Search ${projects.length} Projects`}
          value={query}
          onValueChange={setQuery}
          onKeyDown={(event) => {
            if (event.key === "Enter" && matches.length === 1) selectProject(matches[0].id);
          }}
        />
      )}
      {matches.length > 0 ? (
        <ul className="at-list at-projects">
          {matches.map((project) => (
            <li key={project.id}>
              <button type="button" onClick={() => selectProject(project.id)}>
                <code>{project.id}</code>
                <span>Connect</span>
              </button>
            </li>
          ))}
        </ul>
      ) : (
        <p className="at-note">No Project matches “{query.trim()}”.</p>
      )}
    </div>
  );
}

/** Asks Spiral for a new Project and opens its review, which brings the viewer back here. */
function CreateProject() {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const create = async () => {
    setBusy(true);
    setError(undefined);
    try {
      const { studioUrl } = await api<{ studioUrl: string }>("/api/new-projects", { method: "POST" });
      window.location.assign(studioUrl);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  };
  return (
    <>
      {error && <Callout tone="error" title="Could not start a new Project">{error}</Callout>}
      <Button variant="primary" loading={busy} onClick={() => void create()}>Create a Project</Button>
      <p className="at-note">
        Spiral shows you the new Project and the managed Workers that keep its tables compact. Approve it, and Spiral
        brings you back here to connect your agents.
      </p>
    </>
  );
}

function ProjectConnect({ project }: { project: string }) {
  const [status, setStatus] = useState<ConnectStatus>();
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [newKey, setNewKey] = useState<string>();

  const refresh = useCallback(async () => {
    try {
      setStatus(await api<ConnectStatus>(projectApi("/connect")));
      setError(undefined);
    } catch (e) {
      setError(e instanceof ApiError && e.status === 404 ? "You cannot manage this Project." : e instanceof Error ? e.message : String(e));
    }
  }, []);
  useEffect(() => {
    void refresh();
  }, [refresh]);
  // Read again while waiting for the agent, so step 3 turns to "Receiving events" by itself.
  const lastExport = Math.max(0, ...(status?.keys ?? []).map((key) => key.lastUsedAt ?? 0));
  const watching = !!status?.ready && status.canManage && status.keys.length > 0;
  useEffect(() => {
    if (!watching) return;
    const every = Date.now() - lastExport <= RECENT_EXPORT_MS ? 30_000 : 5_000;
    const timer = setInterval(() => void refresh(), every);
    return () => clearInterval(timer);
  }, [watching, lastExport, refresh]);

  const act = async (action: () => Promise<unknown>) => {
    setBusy(true);
    try {
      await action();
      await refresh();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Page
      layout="workspace"
      title="Connect an agent"
      description={<p>Send Claude Code, Codex or Gemini CLI telemetry to {project}. Agents writes it to the Project's tables, and these pages read it.</p>}
    >
      {error && <Callout tone="error" title="Connect failed">{error}</Callout>}
      {!status && !error && (
        <p className="at-note at-loading"><Spinner size="sm" />Reading the Project…</p>
      )}
      {status && !status.ready && (
        <Section title="Prepare the Project" description="Agents creates the tables it writes events and summaries to.">
          {status.canManage ? (
            <Button variant="primary" disabled={busy} onClick={() => void act(() => api(projectApi("/connect/setup"), { method: "POST" }))}>
              Create the tables
            </Button>
          ) : (
            <p className="at-note">Someone who can write to this Project has to connect it.</p>
          )}
        </Section>
      )}
      {status?.ready && !status.canManage && (
        <p className="at-note">Someone who can write to {project} creates its keys and connects agents.</p>
      )}
      {status?.ready && status.canManage && (
        <>
          <Section title="1. Create a key" description="Your agent sends it with each export. A key can only add events to this Project.">
            {newKey ? (
              <Callout tone="info" title="Your key is in the settings below">
                <div className="at-snippet">
                  <pre className="at-code"><code><mark className="at-key-mark">{newKey}</mark></code></pre>
                  <CopyButton value={newKey} label="Copy the key" />
                </div>
                <p>Agents shows it only now. Save it if you'll set up more agents with it.</p>
              </Callout>
            ) : (
              <>
                <Button
                  variant="primary"
                  disabled={busy}
                  onClick={() =>
                    void act(async () => setNewKey((await api<{ key: string }>(projectApi("/connect/keys"), { method: "POST" })).key))
                  }
                >
                  Create a key
                </Button>
                {status.keys.length > 0 && (
                  <p className="at-note">Keys are shown only once, so create a new one to set up an agent here.</p>
                )}
              </>
            )}
            {status.keys.length > 0 && (
              <ul className="at-list at-keys">
                {status.keys.map((key) => (
                  <li key={key.id}>
                    <code>{key.prefix}…</code>
                    <span>created by {key.createdBy} {ago(key.createdAt, Date.now())}</span>
                    <span>{key.lastUsedAt ? `last used ${ago(key.lastUsedAt, Date.now())}` : "not used yet"}</span>
                    <Button
                      disabled={busy}
                      onClick={() => void act(() => api(projectApi(`/connect/keys/${encodeURIComponent(key.id)}`), { method: "DELETE" }))}
                    >
                      Revoke
                    </Button>
                  </li>
                ))}
              </ul>
            )}
          </Section>
          <Section title="2. Add it to your agent">
            {newKey ? (
              <AgentSetup endpoint={status.endpoint} agentKey={newKey} />
            ) : (
              <p className="at-note">Create a key first. Your agent's settings appear here with the key filled in.</p>
            )}
          </Section>
          <Section title="3. Start a session">
            <FirstExport keys={status.keys} />
          </Section>
        </>
      )}
    </Page>
  );
}

/** Within this long of an export, the agent counts as sending now. */
const RECENT_EXPORT_MS = 2 * 60_000;

/** Whether the Project's agents are sending: the newest export by any of its keys. */
function FirstExport({ keys }: { keys: ConnectStatus["keys"] }) {
  const lastExport = Math.max(0, ...keys.map((key) => key.lastUsedAt ?? 0));
  if (keys.length === 0) return <p className="at-note">Create a key first.</p>;
  if (Date.now() - lastExport <= RECENT_EXPORT_MS) {
    return (
      <p className="at-first-export">
        <Status tone="ok">Receiving events</Status>
        <span className="at-note">Last export {ago(lastExport, Date.now())}.</span>
        <Link to="/live">See them on Live</Link>
      </p>
    );
  }
  return (
    <p className="at-first-export">
      <Spinner size="sm" />
      <span>
        {lastExport
          ? `Waiting for your agent. The last export was ${ago(lastExport, Date.now())}.`
          : "Waiting for your agent's first export. Send it a prompt in a new session."}
      </span>
    </p>
  );
}
