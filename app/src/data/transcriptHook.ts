/**
 * The Claude Code hook that uploads full transcripts, with their images, to a Project.
 *
 * Claude Code's OpenTelemetry export leaves out tool output and images; its session file
 * (`~/.claude/projects/<dir>/<session>.jsonl`) holds everything. The hook runs when a turn
 * stops and when the session ends, and posts the complete lines written since its last upload
 * of each file, the session's subagents' files included, to `/v1/transcripts` with the
 * Project's ingest key. It keeps a byte offset per file and advances it only once the upload
 * is stored, so a failed upload is sent again on the next turn.
 *
 * Claude Code removes the `OTEL_*` variables from the processes it starts, hooks included, so
 * the script carries the endpoint and key itself; `AGENTS_TRANSCRIPTS_URL` and `AGENTS_KEY`
 * override them. It needs only POSIX sh, curl and gzip, returns at once, and uploads in the
 * background.
 */

/** Where the settings run the script, which the viewer saves with the text `transcriptHookScript` returns. */
export const TRANSCRIPT_HOOK_PATH = "~/.claude/agents-transcripts/upload.sh";

/** Where an administrator saves the script for every user of a macOS or Linux machine. Each user's
 * upload offsets stay in their own home. */
export const MANAGED_TRANSCRIPT_HOOK_PATH = "/usr/local/share/agents-transcripts/upload.sh";

/** The endpoint transcripts go to, on the app's own origin. */
export function transcriptsEndpoint(origin: string): string {
  return `${origin.replace(/\/+$/, "")}/v1/transcripts`;
}

/** `value` as one single-quoted sh word. */
function shellWord(value: string): string {
  return `'${value.replace(/'/g, `'\\''`)}'`;
}

/** The hook script, uploading to `endpoint` with ingest key `key`. It holds the key, so only the people whose sessions it uploads should read it. */
export function transcriptHookScript(endpoint: string, key: string): string {
  return `#!/bin/sh
# Uploads this Claude Code session's transcript to Agents, a turn at a time: everything the
# session holds, prompts, replies, tool output and images, secrets included. Claude Code runs it
# on Stop and SessionEnd with the hook's JSON on stdin.
umask 077
URL=\${AGENTS_TRANSCRIPTS_URL:-}
[ -n "$URL" ] || URL=${shellWord(endpoint)}
KEY=\${AGENTS_KEY:-}
[ -n "$KEY" ] || KEY=${shellWord(key)}
STATE="\${AGENTS_TRANSCRIPTS_STATE:-$HOME/.claude/agents-transcripts}"
# The most bytes of lines one upload carries; a longer line goes alone.
CHUNK=8388608

# The string value of top-level field $1 of the hook's input. An escaped quote never ends a
# field's name, so text inside a message cannot match.
field() {
  printf '%s' "$INPUT" | sed -n "s/.*\\"$1\\"[[:space:]]*:[[:space:]]*\\"\\([^\\"]*\\)\\".*/\\1/p" | head -n 1
}

# Upload the lines of transcript $1 added since its offset, kept as $STATE/$2.offset.
upload() {
  file=$1
  name=$2
  [ -f "$file" ] || return 0
  find "$STATE" -maxdepth 1 -name "$name.lock" -mmin +10 -exec rmdir {} \\; 2>/dev/null
  mkdir "$STATE/$name.lock" 2>/dev/null || return 0
  offset=$(cat "$STATE/$name.offset" 2>/dev/null)
  case $offset in '' | *[!0-9]*) offset=0 ;; esac
  part="$STATE/$name.part"
  while :; do
    size=$(wc -c < "$file" | tr -d ' ')
    [ "$size" -gt "$offset" ] || break
    tail -c +"$((offset + 1))" "$file" | head -c "$CHUNK" > "$part"
    if [ "$(tail -c 1 "$part" | wc -l | tr -d ' ')" = 0 ]; then
      # The last line is cut: send the lines before it, or a line longer than CHUNK alone once
      # Claude Code has finished writing it.
      sed '$d' "$part" > "$part.lines"
      if [ ! -s "$part.lines" ]; then
        [ "$(wc -c < "$part" | tr -d ' ')" -lt "$CHUNK" ] && break
        tail -c +"$((offset + 1))" "$file" | head -n 1 > "$part.lines"
        [ "$(tail -c 1 "$part.lines" | wc -l | tr -d ' ')" = 1 ] || break
      fi
      mv "$part.lines" "$part"
    fi
    sent=$(wc -c < "$part" | tr -d ' ')
    gzip -c "$part" > "$part.gz" || break
    status=$(printf 'header = "x-agents-key: %s"\\n' "$KEY" | curl -sS -K - -o /dev/null -w '%{http_code}' \\
      --connect-timeout 10 --max-time 120 -X POST \\
      -H 'content-type: application/x-ndjson' -H 'content-encoding: gzip' \\
      -H "x-agents-session: $SESSION" -H 'x-agents-agent: claude_code' \\
      --data-binary @"$part.gz" "$URL")
    case $status in
      # 413: the lines exceed what the receiver takes, so they are skipped.
      2?? | 413) offset=$((offset + sent)) ;;
      *) break ;;
    esac
    printf '%s\\n' "$offset" > "$STATE/$name.offset.new" && mv "$STATE/$name.offset.new" "$STATE/$name.offset"
  done
  rm -f "$part" "$part.lines" "$part.gz"
  rmdir "$STATE/$name.lock"
}

INPUT=$(cat)
SESSION=$(field session_id)
TRANSCRIPT=$(field transcript_path)
case $TRANSCRIPT in "~/"*) TRANSCRIPT="$HOME/\${TRANSCRIPT#"~/"}" ;; esac
case $SESSION in '' | *[!A-Za-z0-9_-]*) exit 0 ;; esac
case $TRANSCRIPT in *.jsonl) ;; *) exit 0 ;; esac
mkdir -p "$STATE" || exit 0
(
  upload "$TRANSCRIPT" "$SESSION"
  for agent in "\${TRANSCRIPT%.jsonl}"/subagents/*.jsonl; do
    [ -f "$agent" ] && upload "$agent" "$SESSION-$(basename "$agent" .jsonl)"
  done
) < /dev/null > /dev/null 2>&1 &
exit 0
`;
}

/** The `hooks` of Claude Code's settings that run the script saved at `scriptPath` on Stop and SessionEnd. */
export function transcriptHookSettings(scriptPath: string): { hooks: Record<string, unknown[]> } {
  const path = scriptPath.startsWith("~/") ? `"$HOME"/${shellWord(scriptPath.slice(2))}` : shellWord(scriptPath);
  const command = { type: "command", command: `sh ${path}`, timeout: 10 };
  return {
    hooks: {
      Stop: [{ hooks: [command] }],
      SessionEnd: [{ hooks: [command] }],
    },
  };
}
