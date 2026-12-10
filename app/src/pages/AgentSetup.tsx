import { CopyButton, Switch, Tabs } from "@spiraldb/react/controls";
import { Fragment, useState, type ReactNode } from "react";

import {
  MANAGED_TRANSCRIPT_HOOK_PATH,
  TRANSCRIPT_HOOK_PATH,
  transcriptHookScript,
  transcriptHookSettings,
  transcriptsEndpoint,
} from "../data/transcriptHook.ts";

/** Stands in for the key until the viewer creates one. */
const KEY_PLACEHOLDER = "<your agents key>";

/** Where an administrator puts Claude Code's managed settings, which apply to everyone on the
 * machine over their own settings. From https://code.claude.com/docs/en/managed-settings. */
const MANAGED_SETTINGS = [
  { os: "macOS", path: "/Library/Application Support/ClaudeCode/managed-settings.json" },
  { os: "Linux and WSL", path: "/etc/claude-code/managed-settings.json" },
  { os: "Windows", path: "C:\\Program Files\\ClaudeCode\\managed-settings.json" },
];

/** The settings one agent reads, and where. */
interface AgentConfig {
  id: string;
  name: string;
  /** Where the settings go, and who reads them. */
  where: ReactNode;
  /** The file a prompt asks the agent to change; none for settings an administrator deploys. */
  file?: string;
  text: string;
  /** What makes the agent pick the settings up. */
  apply: string;
  /** What `includeContent` changes for this agent. */
  contentNote: string;
  /** Whether the agent can upload its full transcripts. */
  hasTranscripts: boolean;
  /** The hook script that uploads them, when they are on: where it goes and how to save it. */
  hook?: { path: string; mode: string; text: string };
}

function agentConfigs(endpoint: string, key: string, includeContent: boolean, fullTranscripts: boolean): AgentConfig[] {
  const base = endpoint.replace(/\/v1\/logs$/, "");
  const claudeEnv: Record<string, string> = {
    CLAUDE_CODE_ENABLE_TELEMETRY: "1",
    OTEL_LOGS_EXPORTER: "otlp",
    OTEL_EXPORTER_OTLP_LOGS_PROTOCOL: "http/protobuf",
    OTEL_EXPORTER_OTLP_LOGS_ENDPOINT: endpoint,
    OTEL_EXPORTER_OTLP_HEADERS: `x-agents-key=${key}`,
  };
  if (includeContent) {
    claudeEnv.OTEL_LOG_USER_PROMPTS = "1";
    claudeEnv.OTEL_LOG_TOOL_DETAILS = "1";
  }
  const gemini: Record<string, unknown> = {
    enabled: true,
    otlpEndpoint: base,
    otlpProtocol: "http",
    otlpHeaders: { "x-agents-key": key },
  };
  if (!includeContent) gemini.logPrompts = false;
  const claudeSettings = (scriptPath: string) =>
    JSON.stringify(fullTranscripts ? { env: claudeEnv, ...transcriptHookSettings(scriptPath) } : { env: claudeEnv }, null, 2);
  const script = transcriptHookScript(transcriptsEndpoint(base), key);
  return [
    {
      id: "claude-code",
      name: "Claude Code",
      where: <MergeInto file="~/.claude/settings.json" readers="Claude Code reads it in the Claude desktop app, the CLI and the IDE extensions." />,
      file: "~/.claude/settings.json",
      text: claudeSettings(TRANSCRIPT_HOOK_PATH),
      apply: "Start a new session. Sessions already open keep their old settings.",
      contentNote: "Prompts and tool inputs, such as commands and file paths.",
      hasTranscripts: true,
      hook: fullTranscripts ? { path: TRANSCRIPT_HOOK_PATH, mode: "700", text: script } : undefined,
    },
    {
      id: "codex",
      name: "Codex",
      where: <MergeInto file="~/.codex/config.toml" readers="The Codex app, the CLI and the IDE extension read it." />,
      file: "~/.codex/config.toml",
      text: [
        "[otel]",
        ...(includeContent ? ["log_user_prompt = true"] : []),
        `exporter = { otlp-http = { endpoint = "${endpoint}", protocol = "binary", headers = { "x-agents-key" = "${key}" } } }`,
      ].join("\n"),
      apply: "Quit and reopen Codex.",
      contentNote: "Prompts. Codex always sends tool calls and their output.",
      hasTranscripts: false,
    },
    {
      id: "gemini-cli",
      name: "Gemini CLI",
      where: <MergeInto file="~/.gemini/settings.json" readers="Gemini CLI reads it." />,
      file: "~/.gemini/settings.json",
      text: JSON.stringify({ telemetry: gemini }, null, 2),
      apply: "Start Gemini CLI again.",
      contentNote: "Prompts.",
      hasTranscripts: false,
    },
    {
      id: "team",
      name: "Whole team",
      where: (
        <>
          <p>
            Deploy Claude Code's managed settings to your team's machines, and every Claude Code session on them sends
            to this Project. Managed settings apply over each person's own, and only an administrator can change them.
          </p>
          <ul className="at-paths">
            {MANAGED_SETTINGS.map(({ os, path }) => (
              <li key={os}>
                <span>{os}</span>
                <code>{path}</code>
              </li>
            ))}
          </ul>
          <p className="at-note">
            If the file already holds a policy, merge the <code>env</code> block into it, or add this as its own file in
            the <code>managed-settings.d</code> folder beside it. Configure Codex and Gemini CLI through your own device
            management, with the settings on their tabs.
          </p>
        </>
      ),
      text: claudeSettings(MANAGED_TRANSCRIPT_HOOK_PATH),
      apply: "Each session that starts after the file arrives sends its events.",
      contentNote: "Prompts and tool inputs, such as commands and file paths.",
      hasTranscripts: true,
      hook: fullTranscripts ? { path: MANAGED_TRANSCRIPT_HOOK_PATH, mode: "755", text: script } : undefined,
    },
  ];
}

/** Where a person's own settings go. */
function MergeInto({ file, readers }: { file: string; readers: string }) {
  return (
    <p>
      Add this to <code>{file}</code>. {readers} Merge it into what the file already has, or create the file if there is
      none.
    </p>
  );
}

/** Each agent's export settings for this Project's endpoint and key, ready to copy. Without a key,
 * a placeholder stands where it goes. */
export function AgentSetup({ endpoint, agentKey }: { endpoint: string; agentKey: string | undefined }) {
  const [includeContent, setIncludeContent] = useState(true);
  const [fullTranscripts, setFullTranscripts] = useState(false);
  const configs = agentConfigs(endpoint, agentKey ?? KEY_PLACEHOLDER, includeContent, fullTranscripts);
  return (
    <div className="at-agent-setup">
      <Switch
        checked={includeContent}
        onCheckedChange={setIncludeContent}
        label="Include prompts and tool details"
      />
      <p className="at-note">
        Agents reads what each session was about from its prompts. Without them it still shows events, timings,
        tokens and cost.
      </p>
      <Tabs.Root defaultValue={configs[0].id}>
        <Tabs.List aria-label="Agents">
          {configs.map((config) => (
            <Tabs.Trigger key={config.id} value={config.id}>{config.name}</Tabs.Trigger>
          ))}
        </Tabs.List>
        {configs.map((config) => (
          <Tabs.Content key={config.id} value={config.id} className="at-agent-config">
            {config.where}
            {includeContent && <p className="at-note">Sends: {config.contentNote}</p>}
            {config.hasTranscripts && (
              <Switch checked={fullTranscripts} onCheckedChange={setFullTranscripts} label="Full transcripts" />
            )}
            {config.hook && (
              <>
                <p className="at-note">
                  Sends each session's full transcript, with file contents, tool output and images, which can include
                  secrets the agent read.
                </p>
                <p>
                  Save this script as <code>{config.hook.path}</code>, then run{" "}
                  <code>chmod {config.hook.mode} {config.hook.path}</code>. The settings below run it after every turn. It needs a POSIX shell with curl and gzip, so it runs on macOS, Linux and WSL, not native Windows.
                </p>
                <div className="at-snippet">
                  <pre className="at-code"><code>{agentKey ? <WithKeyMarked text={config.hook.text} agentKey={agentKey} /> : config.hook.text}</code></pre>
                  <CopyButton value={config.hook.text} label="Copy the transcript script" />
                </div>
              </>
            )}
            <div className="at-snippet">
              <pre className="at-code"><code>{agentKey ? <WithKeyMarked text={config.text} agentKey={agentKey} /> : config.text}</code></pre>
              <CopyButton value={config.text} label={`Copy the ${config.name} settings`} />
            </div>
            {config.file && (
              <p className="at-note at-copy-prompt">
                <CopyButton value={setupPrompt(config.file, config.text, config.hook)} label={`Copy a prompt that asks ${config.name} to add them`} />
                Or copy a prompt and ask {config.name} to add the settings itself.
              </p>
            )}
            <p>{config.apply}</p>
          </Tabs.Content>
        ))}
      </Tabs.Root>
    </div>
  );
}

/** `text` with each occurrence of the key marked, so the reader sees their key is in place. */
function WithKeyMarked({ text, agentKey }: { text: string; agentKey: string }) {
  return text.split(agentKey).map((part, index) => (
    <Fragment key={index}>
      {index > 0 && <mark className="at-key-mark">{agentKey}</mark>}
      {part}
    </Fragment>
  ));
}

/** A prompt that has the agent merge its own settings into `file`, keeping the rest of it, and
 * save the transcript script when there is one. */
function setupPrompt(file: string, text: string, hook: AgentConfig["hook"]): string {
  const settings = `Add these settings to ${file}, merging them into what the file already has and keeping every other setting. Create the file if it does not exist.\n\n${text}\n`;
  if (!hook) return settings;
  return `${settings}\nThen save this script as ${hook.path}, creating its folder, and run \`chmod ${hook.mode} ${hook.path}\`.\n\n${hook.text}`;
}
