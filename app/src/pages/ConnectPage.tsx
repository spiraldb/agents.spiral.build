import { Page, Section } from "@spiraldb/appkit";
import { Button, Callout, Spinner } from "@spiraldb/react/controls";
import { useCallback, useEffect, useState } from "react";

import { loadProjects, projectApi, selectProject, useProjects } from "../data/projects.ts";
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
  if (!current || current.isDemo) return <ChooseProject />;
  return <ProjectConnect key={current.id} project={current.id} />;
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
          <ul className="at-list at-projects">
            {own.map((project) => (
              <li key={project.id}>
                <code>{project.id}</code>
                <Button onClick={() => selectProject(project.id)}>Connect</Button>
              </li>
            ))}
          </ul>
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
        <p>
          Create one in Spiral Studio or with the CLI.{" "}
          {access?.allProjects ? "It appears above as soon as it exists." : "Once Agents reaches every Project, it appears above as soon as it exists."}
        </p>
        <pre className="at-code"><code>spiral projects create --id-prefix my-agents</code></pre>
      </Section>
    </Page>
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
      {status?.ready && status.canManage && (
        <Section title="Ingest keys" description="An exporter sends a key with each export. A key can only add events to this Project.">
          {newKey && (
            <Callout tone="info" title="Copy this key now">
              <p>It is shown only once.</p>
              <pre className="at-code"><code>{newKey}</code></pre>
              <Button onClick={() => void navigator.clipboard.writeText(newKey)}>Copy key</Button>
            </Callout>
          )}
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
      )}
      {status?.ready && (
        <AgentSettings endpoint={status.endpoint} agentKey={newKey ?? "agt_YOUR_KEY"} />
      )}
    </Page>
  );
}

/** Each agent's export settings, with this Project's endpoint and key. */
function AgentSettings({ endpoint, agentKey }: { endpoint: string; agentKey: string }) {
  const base = endpoint.replace(/\/v1\/logs$/, "");
  return (
    <Section
      title="Configure your agent"
      description="Prompts and tool details are left out unless you opt in, as each agent does by default; the opt-ins are marked."
    >
      <h3>Claude Code</h3>
      <p className="at-note">In your shell, or under <code>env</code> in <code>~/.claude/settings.json</code>.</p>
      <pre className="at-code"><code>{`export CLAUDE_CODE_ENABLE_TELEMETRY=1
export OTEL_LOGS_EXPORTER=otlp
export OTEL_EXPORTER_OTLP_LOGS_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_LOGS_ENDPOINT=${endpoint}
export OTEL_EXPORTER_OTLP_HEADERS=x-agents-key=${agentKey}
# Opt in to prompts and tool inputs:
export OTEL_LOG_USER_PROMPTS=1
export OTEL_LOG_TOOL_DETAILS=1`}</code></pre>
      <h3>Codex</h3>
      <p className="at-note">In <code>~/.codex/config.toml</code>.</p>
      <pre className="at-code"><code>{`[otel]
exporter = { otlp-http = { endpoint = "${endpoint}", protocol = "binary", headers = { "x-agents-key" = "${agentKey}" } } }
# Opt in to prompts:
log_user_prompt = true`}</code></pre>
      <h3>Gemini CLI</h3>
      <p className="at-note">In <code>~/.gemini/settings.json</code>. Gemini CLI includes prompts unless <code>logPrompts</code> is false.</p>
      <pre className="at-code"><code>{`{
  "telemetry": {
    "enabled": true,
    "otlpEndpoint": "${base}",
    "otlpProtocol": "http",
    "otlpHeaders": { "x-agents-key": "${agentKey}" }
  }
}`}</code></pre>
    </Section>
  );
}
