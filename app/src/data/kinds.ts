/** What an event says about its session's work, as the backend's rollups classify it. */
export type Kind = "prompt" | "thinking" | "reply" | "tool" | "result" | "error" | "other";

/** Every kind, in the order the flow strip stacks them and its legend lists them. */
export const KINDS: readonly Kind[] = ["prompt", "thinking", "reply", "tool", "result", "error", "other"];

/** Each kind in words: as an event in the flow strip, and as a session's state in the field. */
export const KIND_LABELS: Record<Kind, { event: string; state: string }> = {
  prompt: { event: "Prompts", state: "Prompted by the user" },
  thinking: { event: "Thinking", state: "Thinking" },
  reply: { event: "Model replies", state: "Replied" },
  tool: { event: "Tool calls", state: "Running a tool" },
  result: { event: "Tool results", state: "Tool returned" },
  error: { event: "Tool failures", state: "A tool failed" },
  other: { event: "Other events", state: "Working" },
};

/** The color token each kind is drawn in. Failures take the error status color, so a failure always reads as one. */
const KIND_TOKENS: Record<Kind, string> = {
  prompt: "--sp-chart-1",
  thinking: "--sp-chart-6",
  reply: "--sp-chart-3",
  tool: "--sp-chart-2",
  result: "--sp-chart-5",
  error: "--sp-status-error",
  other: "--sp-ink-muted",
};

/** CSS for a kind's color, for DOM elements such as legend swatches. */
export const kindColor = (kind: Kind) => `var(${KIND_TOKENS[kind]})`;

/** Each kind's color as the page's theme resolves it now, for drawing on a canvas. */
export function resolvedKindColors(element: Element): Record<Kind, string> {
  const style = getComputedStyle(element);
  return Object.fromEntries(KINDS.map((kind) => [kind, style.getPropertyValue(KIND_TOKENS[kind]).trim() || "#888"])) as Record<Kind, string>;
}

export const isKind = (value: unknown): value is Kind => typeof value === "string" && (KINDS as readonly string[]).includes(value);
