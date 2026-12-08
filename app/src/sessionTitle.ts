import type { Session } from "./data/liveStore.ts";
import { repoName } from "./format.ts";

const MAX_CHARS = 90;

// Context the harness injects ahead of the user's words. Mirrored in replayer.py's `is_boilerplate`.
const INJECTED = /^\s*(<(recommended_plugins|environment_context|INSTRUCTIONS|user_instructions|system-reminder|local-command-[\w-]+)>|# (AGENTS|CLAUDE)\.md|Caveat: The messages below)/i;
const COMMAND = /<command-name>\s*(\/?[^<\s]+)\s*<\/command-name>/;
const COMMAND_ARGS = /<command-args>([\s\S]*?)<\/command-args>/;
const UTILITY_COMMANDS = new Set(["/model", "/clear", "/compact", "/config", "/cost", "/help", "/login", "/logout", "/status", "/resume", "/exit"]);

/** Whether a prompt is harness context or a utility command rather than what the user asked for. */
export function isBoilerplate(prompt: string): boolean {
  if (INJECTED.test(prompt)) return true;
  const command = COMMAND.exec(prompt)?.[1];
  return command !== undefined && !commandArgs(prompt) && UTILITY_COMMANDS.has(command);
}

/**
 * The line that names a session in the ribbon, the session list and the session header:
 * Claude Code's generated title, else the first prompt that states intent, else a description
 * of where the session ran.
 */
export function sessionTitle(session: Session): string {
  if (session.aiTitle) return session.aiTitle;
  const prompt = promptTitle(session.firstPrompt);
  if (prompt) return prompt;
  if (session.parentId) return "Subagent session";
  const repo = repoName(session.repo);
  return repo ? `Untitled session in ${repo}` : "Untitled session";
}

/** A prompt as a title, unless it is harness context or a utility command. */
export function promptTitle(prompt: string | undefined): string | undefined {
  return prompt && !isBoilerplate(prompt) ? promptLine(prompt) : undefined;
}

/** A slash command becomes `/command args`; anything else loses its markup, tables and extra lines. */
function promptLine(prompt: string): string | undefined {
  const command = COMMAND.exec(prompt)?.[1];
  const prose = prompt.replace(/^\s*\|.*$/gm, "").replace(/<[^>]+>/g, " ");
  const line = command ? `${command} ${commandArgs(prompt)}` : prose;
  const collapsed = line.replace(/^\s*#+\s+/, "").replace(/\s+/g, " ").trim();
  if (!collapsed) return undefined;
  if (collapsed.length <= MAX_CHARS) return collapsed;
  const cut = collapsed.slice(0, MAX_CHARS);
  const space = cut.lastIndexOf(" ");
  return `${space > MAX_CHARS * 0.6 ? cut.slice(0, space) : cut}…`;
}

function commandArgs(prompt: string): string {
  return COMMAND_ARGS.exec(prompt)?.[1]?.trim() ?? "";
}
