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

/**
 * A person as agents report them: an email or account name as it is, an opaque ID (Claude Code's
 * hashed `user.id`, an account UUID) by its first characters.
 */
export function personName(user: string | undefined): string {
  if (!user) return "Not reported";
  return /^[0-9a-f-]{20,}$/i.test(user) ? `Person ${user.slice(0, 8)}` : user;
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

/** An amount in US dollars: cents above a dollar, four decimals below a cent. */
export function usd(amount: number): string {
  if (amount === 0) return "$0";
  if (amount < 0.01) return `$${amount.toFixed(4)}`;
  if (amount < 1) return `$${amount.toFixed(3)}`;
  return `$${amount.toLocaleString([], { minimumFractionDigits: 2, maximumFractionDigits: 2 })}`;
}

/** An amount in US dollars short enough for a total or a key: dollars and cents below a
 * thousand, then thousands or millions as `compact` writes them. */
export function compactUsd(amount: number): string {
  if (amount < 1_000) return usd(amount);
  return `$${compact(amount)}`;
}

/** A count in full, with separators. */
export function count(n: number): string {
  return Math.round(n).toLocaleString();
}

/** How long something took: milliseconds under a second, tenths under ten seconds. */
export function took(ms: number): string {
  if (ms < 1_000) return `${Math.round(ms)} ms`;
  if (ms < 10_000) return `${(ms / 1_000).toFixed(1)} s`;
  return duration(ms);
}

/** A session ID short enough for a table: its first eight characters. */
export function shortId(id: string): string {
  return id.length > 12 ? `${id.slice(0, 8)}…` : id;
}
