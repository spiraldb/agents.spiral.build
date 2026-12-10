const MAX_CHARS = 90;

// Context the harness injects ahead of the developer's words.
const INJECTED = /^\s*(<(recommended_plugins|environment_context|INSTRUCTIONS|user_instructions|system-reminder|local-command-[\w-]+)>|# (AGENTS|CLAUDE)\.md|Caveat: The messages below)/i;
const COMMAND = /<command-name>\s*(\/?[^<\s]+)\s*<\/command-name>/;
const COMMAND_ARGS = /<command-args>([\s\S]*?)<\/command-args>/;
const UTILITY_COMMANDS = new Set(["/model", "/clear", "/compact", "/config", "/cost", "/help", "/login", "/logout", "/status", "/resume", "/exit"]);

/** Whether a prompt is harness context or a utility command rather than what the developer asked for. */
export function isBoilerplate(prompt: string): boolean {
  if (INJECTED.test(prompt)) return true;
  const command = COMMAND.exec(prompt)?.[1];
  return command !== undefined && !commandArgs(prompt) && UTILITY_COMMANDS.has(command);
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
