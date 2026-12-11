/**
 * The pieces a transcript is read in: a message, prose with code fences, a group of tool-call rows
 * and a nested run. Any transcript view builds on these, whatever its events come from.
 */
import { Icon } from "@spiraldb/appkit";
import { Button } from "@spiraldb/react/controls";
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";

/** `text` cut in the middle to at most `max` characters, keeping its start and its end, where a
 * path's file name and a command's last argument are. */
export function middleTruncate(text: string, max: number): string {
  if (text.length <= max) return text;
  const head = Math.ceil((max - 1) * 0.45);
  return `${text.slice(0, head)}…${text.slice(text.length - (max - 1 - head))}`;
}

/** Prose as paragraphs, with ``` fences as code blocks. Single line breaks are kept. */
export function RichText({ text }: { text: string }) {
  const blocks: ReactNode[] = [];
  const fence = /```[^\n`]*\n([\s\S]*?)(?:```|$)/g;
  let last = 0;
  const prose = (chunk: string) => {
    for (const paragraph of chunk.split(/\n\s*\n/)) {
      const trimmed = paragraph.replace(/^\n+|\s+$/g, "");
      if (trimmed) blocks.push(<p key={blocks.length}>{trimmed}</p>);
    }
  };
  for (const match of text.matchAll(fence)) {
    prose(text.slice(last, match.index));
    blocks.push(<pre key={blocks.length} className="at-code-block">{match[1].replace(/\n$/, "")}</pre>);
    last = (match.index ?? 0) + match[0].length;
  }
  prose(text.slice(last));
  return <div className="at-rich-text">{blocks}</div>;
}

/** Content clamped to about twelve lines, with a fade and a way to read the rest when it is
 * longer. */
export function Clamped({ children }: { children: ReactNode }) {
  const body = useRef<HTMLDivElement>(null);
  const [isOpen, setOpen] = useState(false);
  const [isLong, setLong] = useState(false);
  useLayoutEffect(() => {
    const element = body.current;
    if (element && !isOpen) setLong(element.scrollHeight > element.clientHeight + 1);
  }, [children, isOpen]);
  return (
    <div className={`at-clamped${isOpen ? " is-open" : ""}${isLong && !isOpen ? " is-clamped" : ""}`}>
      <div ref={body} className="at-clamped-body">{children}</div>
      {(isLong || isOpen) && (
        <Button variant="ghost" size="sm" className="at-clamped-toggle" onClick={() => setOpen(!isOpen)}>
          {isOpen ? "Show less" : "Show more"}
        </Button>
      )}
    </div>
  );
}

/** A message: who wrote it and when on one muted line, then its text. The developer's sit on a subtle
 * surface; the agent's on the page. */
export function MessageBlock({ author, at, meta, isUser, isFocused = false, children }: {
  author: ReactNode;
  /** When it was written, as the transcript counts time. */
  at?: string;
  /** More for the header line, such as the tokens an answer took. */
  meta?: ReactNode;
  isUser: boolean;
  /** Whether the reader came for it: it is marked and scrolled into view. */
  isFocused?: boolean;
  children: ReactNode;
}) {
  const article = useRef<HTMLElement>(null);
  useEffect(() => {
    if (isFocused) article.current?.scrollIntoView({ block: "start" });
  }, [isFocused]);
  return (
    <article ref={article} className={`at-message${isUser ? " is-user" : ""}${isFocused ? " is-focused" : ""}`}>
      <header className="at-message-head">
        <span className="at-message-author">{author}</span>
        {at && <time>{at}</time>}
        {meta && <span>{meta}</span>}
      </header>
      <Clamped>{children}</Clamped>
    </article>
  );
}

/** Tool calls in a row, separated by hairlines. */
export function ToolCallGroup({ children }: { children: ReactNode }) {
  return <ul className="at-tool-calls">{children}</ul>;
}

/** A tool call: its name, what it was called on and how long it took, opening to its input and
 * output. */
export function ToolCallRow({ name, argument, took, isFailed, input, output, children }: {
  name: string;
  argument?: string;
  /** How long it took, or that no result came back. */
  took?: string;
  isFailed: boolean;
  input?: string;
  output?: string;
  /** What the call started, such as a subagent's run, under its row. */
  children?: ReactNode;
}) {
  const [isOpen, setOpen] = useState(false);
  const canOpen = Boolean(input || output);
  return (
    <li className={`at-tool-call${isFailed ? " is-failed" : ""}`}>
      <button type="button" className="at-tool-call-row" aria-expanded={canOpen ? isOpen : undefined} disabled={!canOpen} onClick={() => setOpen(!isOpen)}>
        <span className="at-tool-call-name">{name}</span>
        <span className="at-tool-call-arg" title={argument}>{argument ? middleTruncate(argument, 96) : ""}</span>
        <span className="at-tool-call-took">{isFailed ? <span className="at-failed">Failed</span> : null}{took}</span>
        {canOpen ? <Icon name="chevron-down" size={14} className="at-disclosure" /> : <span />}
      </button>
      {isOpen && (
        <div className="at-tool-call-io">
          {input && (
            <>
              <p className="at-io-label">Input</p>
              <pre>{input}</pre>
            </>
          )}
          {output && (
            <>
              <p className="at-io-label">{isFailed ? "Error" : "Output"}</p>
              <pre>{output}</pre>
            </>
          )}
        </div>
      )}
      {children}
    </li>
  );
}

/** A run inside the transcript, such as a subagent's: collapsed to its title, then its own
 * transcript under a rule. */
export function NestedRun({ title, summary, children }: { title: ReactNode; summary?: ReactNode; children: ReactNode }) {
  const [isOpen, setOpen] = useState(false);
  return (
    <div className={`at-nested-run${isOpen ? " is-open" : ""}`}>
      <button type="button" className="at-nested-run-head" aria-expanded={isOpen} onClick={() => setOpen(!isOpen)}>
        <Icon name="chevron-down" size={14} className="at-disclosure" />
        <span className="at-nested-run-title">{title}</span>
        {summary && <span className="at-muted">{summary}</span>}
      </button>
      {isOpen && <div className="at-nested-run-body">{children}</div>}
    </div>
  );
}
