const SECOND = 1_000;
const MINUTE = 60 * SECOND;
const HOUR = 60 * MINUTE;
const DAY = 24 * HOUR;

export function ago(at: number | undefined, now: number): string {
  if (at === undefined) return "never";
  const d = Math.max(0, now - at);
  if (d < 5 * SECOND) return "just now";
  if (d < MINUTE) return `${Math.round(d / SECOND)} s ago`;
  if (d < HOUR) return `${Math.round(d / MINUTE)} min ago`;
  if (d < DAY) return `${Math.round(d / HOUR)} h ago`;
  return `${Math.round(d / DAY)} d ago`;
}

export function duration(ms: number): string {
  if (ms < MINUTE) return `${Math.max(0, Math.round(ms / SECOND))} s`;
  if (ms < HOUR) return `${Math.round(ms / MINUTE)} min`;
  const h = Math.floor(ms / HOUR);
  const m = Math.round((ms % HOUR) / MINUTE);
  return m ? `${h} h ${m} min` : `${h} h`;
}

export function compact(n: number): string {
  if (n < 1_000) return String(Math.round(n));
  if (n < 1_000_000) return `${(n / 1_000).toFixed(n < 10_000 ? 1 : 0)}k`;
  if (n < 1_000_000_000) return `${(n / 1_000_000).toFixed(n < 10_000_000 ? 1 : 0)}M`;
  return `${(n / 1_000_000_000).toFixed(1)}B`;
}

export function clock(at: number): string {
  return new Date(at).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false });
}

/**
 * A model's short name: without its provider, the `claude-` prefix and a release date, so
 * `claude-opus-4-5-20251101` reads `opus-4-5`. Claude Code's `<synthetic>` placeholder names none.
 */
export function modelName(model: string | undefined): string | undefined {
  if (!model || model === "<synthetic>") return undefined;
  return model.replace(/^.*\//, "").replace(/^claude-/, "").replace(/-\d{8}$/, "");
}

export function repoName(repo: string | undefined): string | undefined {
  return repo?.replace(/^https?:\/\/github\.com\//, "");
}

export type HarnessKey = "claude" | "codex" | "other";

/** The color family of an agent, by its `events.agent` ID. */
export function harnessKey(agent: string | undefined): HarnessKey {
  if (agent === "claude_code") return "claude";
  if (agent === "codex") return "codex";
  return "other";
}

/** Agents' names, by their `events.agent` IDs. */
const AGENT_NAMES: Record<string, string> = {
  claude_code: "Claude Code",
  codex: "Codex",
  gemini_cli: "Gemini CLI",
  copilot: "Copilot",
  cursor: "Cursor",
  opencode: "OpenCode",
  pi: "Pi",
  oh_my_pi: "Oh My Pi",
  kimi_code: "Kimi Code",
  grok_cli: "Grok CLI",
  factory_ai_droid: "Factory AI Droid",
};

/** An agent's name from its `events.agent` ID: a known agent's own name, else the ID in words. */
export function agentName(agent: string | undefined): string {
  if (!agent) return "Unknown";
  return AGENT_NAMES[agent] ?? agent.replace(/_/g, " ").replace(/^./, (c) => c.toUpperCase());
}
