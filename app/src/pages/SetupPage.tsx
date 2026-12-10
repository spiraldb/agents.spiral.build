import { DangerButton, List, ListItem, Page, Section } from "@spiraldb/appkit";
import { Button, Callout, SearchField, Skeleton, Spinner, Status } from "@spiraldb/react/controls";
import { useCallback, useEffect, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";

import { AgentSetup } from "./AgentSetup.tsx";

import { ListSkeleton } from "../components/Skeletons.tsx";

import { conversationPath } from "../components/ConversationTable.tsx";
import { conversationsUrl, conversationTitle, loadConversations, type ConversationSummary } from "../data/conversations.ts";
import { useNow } from "../data/now.ts";
import { pollLoop } from "../data/poll.ts";
import { loadProjects, projectApi, selectProject, useProjects, type ProjectChoice } from "../data/projects.ts";
import { agentName, ago, compact, shortId } from "../format.ts";
import { api, ApiError } from "../spiral/session.ts";

interface ConnectStatus {
  ready: boolean;
  canManage: boolean;
  endpoint: string;
  keys: { id: string; prefix: string; createdBy: string; createdAt: number; lastUsedAt: number | null }[];
}

/** Sets agents up to send to the current Project: its tables, its keys, each agent's settings, and
 * the first session that arrives. Sample data takes no events, so there it picks a Project and
 * shows each agent's settings with a placeholder key. */
export function SetupPage() {
  const { current } = useProjects();
  const [search, setSearch] = useSearchParams();
  // Studio sends the viewer back here with the request that created their new Project.
  const requestId = search.get("request_id");
  if (requestId) return <FinishNewProject requestId={requestId} onDone={() => setSearch({}, { replace: true })} />;
  if (!current || current.isDemo) return <ChooseProject />;
  return <ProjectSetup key={current.id} project={current} />;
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

  const back = <Button onClick={onDone}>Back to Setup</Button>;
  return (
    <Page layout="workspace" title="Set up agents">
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
        <Callout tone="error" title="Setting up the new Project failed">
          <p>{finishing.message}</p>
          {back}
        </Callout>
      )}
    </Page>
  );
}

/** Sample data takes no events: pick one of your Projects, or let Agents reach the one you want. */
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
      title="Set up agents"
      description={<p>Sample data replays recorded sessions and takes no events. Send your own agents' telemetry to a Project of yours.</p>}
    >
      <Section title="Pick a Project" description="Agents writes your agents' events to the Project's own tables. Whoever can read the Project sees them.">
        {own.length > 0 ? (
          <ProjectPicker projects={own} />
        ) : (
          <p className="at-note">Agents can't reach any of your Projects yet.</p>
        )}
      </Section>
      <Section
        title="What each agent needs"
        description="The settings for each agent, with a placeholder where the Project's key goes. Pick a Project above to create its key."
      >
        <AgentSetup endpoint={`${window.location.origin}/v1/logs`} agentKey={undefined} />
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

/** The viewer's Projects to set up: a search field over a list that scrolls on its own. */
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
                <span>Set up</span>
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
        brings you back here to set up your agents.
      </p>
    </>
  );
}

type Preparing = { kind: "idle" } | { kind: "creating" } | { kind: "failed"; message: string };

/** What agents need to send to `project`, in the order a viewer sets it up. */
function ProjectSetup({ project }: { project: ProjectChoice }) {
  const { isPicked } = useProjects();
  const [status, setStatus] = useState<ConnectStatus>();
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [newKey, setNewKey] = useState<string>();
  const [preparing, setPreparing] = useState<Preparing>({ kind: "idle" });
  const asked = useRef(false);

  const refresh = useCallback(async () => {
    try {
      setStatus(await api<ConnectStatus>(projectApi("/connect")));
      setError(undefined);
    } catch (e) {
      setError(e instanceof ApiError && e.status === 404 ? "You cannot read or set up this Project." : e instanceof Error ? e.message : String(e));
    }
  }, []);
  useEffect(() => {
    void refresh();
  }, [refresh]);

  const createTables = useCallback(async () => {
    setPreparing({ kind: "creating" });
    try {
      await api(projectApi("/connect/setup"), { method: "POST" });
      await refresh();
      setPreparing({ kind: "idle" });
    } catch (e) {
      setPreparing({ kind: "failed", message: e instanceof Error ? e.message : String(e) });
    }
  }, [refresh]);
  // A Project the viewer picked is set up as they arrive. One that is only the default waits for
  // a click, so Agents never creates tables in a Project nobody chose.
  useEffect(() => {
    if (!status || status.ready || !status.canManage || !isPicked || asked.current) return;
    asked.current = true;
    void createTables();
  }, [status, isPicked, createTables]);

  // Read again while waiting for the agent, so the last step follows the exports by itself.
  const keyExport = Math.max(0, ...(status?.keys ?? []).map((key) => key.lastUsedAt ?? 0));
  const lastExport = Math.max(keyExport, project.lastExportAt ?? 0);
  const watching = !!status?.ready && status.canManage && status.keys.length > 0;
  useEffect(() => {
    if (!watching) return;
    const every = Date.now() - keyExport <= RECENT_EXPORT_MS ? 30_000 : 5_000;
    const timer = setInterval(() => void refresh(), every);
    return () => clearInterval(timer);
  }, [watching, keyExport, refresh]);
  // The first export changes where the app opens this Project: on its sessions.
  useEffect(() => {
    if (lastExport > 0 && project.lastExportAt === undefined) void loadProjects();
  }, [lastExport, project.lastExportAt]);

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
  const createKey = () => act(async () => setNewKey((await api<{ key: string }>(projectApi("/connect/keys"), { method: "POST" })).key));

  let step = 0;
  const numbered = (title: string) => `${++step}. ${title}`;
  return (
    <Page
      layout="workspace"
      title="Set up agents"
      description={<p>Send Claude Code, Codex or Gemini CLI telemetry to {project.id}. Agents writes it to the Project's tables, and its pages read it.</p>}
    >
      {error && <Callout tone="error" title="Setup failed">{error}</Callout>}
      {!status && !error && <SetupSkeleton />}
      {status && (
        <>
          <Section title={numbered(status.ready ? "Project ready" : "Prepare the Project")}>
            <ProjectReady project={project.id} status={status} preparing={preparing} onCreate={() => void createTables()} />
          </Section>
          {status.canManage && (
            <Section
              title={numbered("Create a key")}
              description="Your agent sends it with each export. A key can only add events to this Project."
              actions={<Button variant={newKey ? "secondary" : "primary"} disabled={busy || !status.ready} onClick={() => void createKey()}>New key</Button>}
            >
              {newKey && (
                <Callout tone="info" title="Your new key is in the settings below">
                  <p>Agents shows it only now. Save it if you'll set up more agents with it.</p>
                </Callout>
              )}
              <List empty="No keys yet">
                {status.keys.map((key) => (
                  <ListItem
                    key={key.id}
                    title={<code>{key.prefix}…</code>}
                    description={`Created by ${key.createdBy} ${ago(key.createdAt, Date.now())} · ${key.lastUsedAt ? `last used ${ago(key.lastUsedAt, Date.now())}` : "not used yet"}`}
                    actions={
                      <DangerButton
                        size="sm"
                        disabled={busy}
                        title="Revoke key?"
                        description="Agents sending with this key stop being accepted. Their events so far stay."
                        subject={<code>{key.prefix}…</code>}
                        confirmLabel="Revoke key"
                        onConfirm={() => act(() => api(projectApi(`/connect/keys/${encodeURIComponent(key.id)}`), { method: "DELETE" }))}
                      >
                        Revoke
                      </DangerButton>
                    }
                  />
                ))}
              </List>
            </Section>
          )}
          <Section
            title={numbered("Add it to your agent")}
            description={newKey ? undefined : status.canManage ? "Create a key above and it fills in below." : `Ask someone who can write to ${project.id} for a key.`}
          >
            <AgentSetup endpoint={status.endpoint} agentKey={newKey} />
          </Section>
          <Section title={numbered("Start a session")}>
            <FirstSession project={project.id} lastExport={lastExport} />
          </Section>
        </>
      )}
    </Page>
  );
}

/** The steps while the Project's state is read: most viewers who open Setup can manage it. */
function SetupSkeleton() {
  return (
    <>
      <Section title="1. Project ready">
        <Skeleton width="40%" />
      </Section>
      <Section title="2. Create a key" description="Your agent sends it with each export. A key can only add events to this Project.">
        <ListSkeleton rows={2} />
      </Section>
      <Section title="3. Add it to your agent">
        <div className="at-code at-code-skeleton" aria-busy="true">
          {["30%", "70%", "55%", "80%", "62%", "45%"].map((width, i) => (
            <Skeleton key={i} width={width} />
          ))}
        </div>
      </Section>
    </>
  );
}

/** Whether the Project has its tables, and creating them when it has not. */
function ProjectReady({ project, status, preparing, onCreate }: {
  project: string;
  status: ConnectStatus;
  preparing: Preparing;
  onCreate: () => void;
}) {
  if (status.ready) {
    return (
      <p className="at-first-export">
        <Status tone="ok">Ready</Status>
        <span>Agents writes your agents' events to {project}'s tables.</span>
      </p>
    );
  }
  if (!status.canManage) return <p className="at-note">Someone who can write to {project} has to set it up.</p>;
  if (preparing.kind === "creating") {
    return <p className="at-note at-loading"><Spinner size="sm" />Creating the tables Agents writes events to…</p>;
  }
  if (preparing.kind === "failed") {
    return (
      <Callout tone="error" title="Could not create the tables">
        <p>{preparing.message}</p>
        <Button onClick={onCreate}>Try again</Button>
      </Callout>
    );
  }
  return (
    <>
      <p>Agents creates the tables it writes events to in {project}.</p>
      <Button variant="primary" onClick={onCreate}>Create the tables</Button>
    </>
  );
}

/** Within this long of an export, the agent counts as sending now. */
const RECENT_EXPORT_MS = 2 * 60_000;
/** How far before the newest export the newest session is looked for. */
const SESSION_LOOKBACK_MS = 3_600_000;
/** How often the newest session is read while none has shown, and once one has. */
const SESSION_WAITING_MS = 5_000;
const SESSION_SHOWN_MS = 30_000;

/** The newest session once the agent sends: exports arrive at once, and its session appears
 * once the Project folds them into its table. */
function FirstSession({ project, lastExport }: { project: string; lastExport: number }) {
  const now = useNow(5_000);
  const [newest, setNewest] = useState<ConversationSummary>();
  const isShown = newest !== undefined;
  // Reads past the shared answers of `useLoad`, which would hand back the empty page for a minute.
  useEffect(() => {
    if (!lastExport) return;
    let stopped = false;
    const stop = pollLoop(
      async () => {
        const query = new URLSearchParams({ from_ms: String(Math.floor(lastExport - SESSION_LOOKBACK_MS)), to_ms: String(Date.now() + 60_000) });
        const page = await loadConversations(conversationsUrl(query, "recent", 0));
        if (!stopped && page.conversations[0]) setNewest(page.conversations[0]);
      },
      { minIntervalMs: isShown ? SESSION_SHOWN_MS : SESSION_WAITING_MS, errorDelayMs: SESSION_SHOWN_MS },
    );
    return () => {
      stopped = true;
      stop();
    };
  }, [project, lastExport, isShown]);

  if (!lastExport) {
    return (
      <p className="at-first-export">
        <Spinner size="sm" />
        <span>Waiting for your agent's first export. Start a new session and send it a prompt.</span>
      </p>
    );
  }
  const isSending = now - lastExport <= RECENT_EXPORT_MS;
  return (
    <div className="at-first-session">
      <p className="at-first-export">
        {isSending ? <Status tone="live">Receiving events</Status> : <Status tone="idle">Waiting for your agent</Status>}
        <span className="at-note">Last export {ago(lastExport, now)}.</span>
      </p>
      {newest ? (
        <div className="at-newest-session">
          <div>
            <p className="at-newest-title">{conversationTitle(newest) ?? `Session ${shortId(newest.id)}`}</p>
            <p className="at-note">
              {agentName(newest.agent)} · {compact(newest.events)} events · {ago(newest.lastSeen, now)}
            </p>
          </div>
          <Button variant="primary" asChild>
            <Link to={conversationPath(newest)}>Open it</Link>
          </Button>
        </div>
      ) : (
        <>
          <div className="at-newest-session" aria-busy="true">
            <div>
              <Skeleton width="45%" />
              <Skeleton width="30%" />
            </div>
            <Skeleton width="72px" className="at-skeleton-button" />
          </div>
          <p className="at-note">The session shows here once its first events are in the table.</p>
        </>
      )}
    </div>
  );
}
