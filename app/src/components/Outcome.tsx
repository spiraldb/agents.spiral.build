import { Icon, Section } from "@spiraldb/appkit";
import type { CSSProperties } from "react";

import type { SessionOutcome } from "../data/sessionEvents.ts";
import { clock, compact } from "../format.ts";

/** How SWE-chat's success score reads: a band name for the score's tag. */
export function successBand(score: number): "high" | "middle" | "low" {
  return score >= 80 ? "high" : score >= 50 ? "middle" : "low";
}

/** A success score as a tag colored by its band. */
export function SuccessScore({ score }: { score: number }) {
  return (
    <span className={`at-success is-${successBand(score)}`} title="SWE-chat's success score, out of 100">
      {Math.round(score)}
    </span>
  );
}

/**
 * What a session came to, as SWE-chat judged it when the session ended: its success score, the
 * developer's persona, who wrote the committed lines, the files it touched, and for some sessions a
 * written summary.
 */
export function OutcomeCard({ outcome }: { outcome: SessionOutcome }) {
  const { success, persona, agentShare, committedLines, files, branch, prompts, checkpoints } = outcome;
  const hasSummary = outcome.intent || outcome.summary || outcome.friction.length > 0 || outcome.openItems.length > 0;
  return (
    <Section
      title="Outcome"
      description="SWE-chat's verdict on the session, written when it ended."
      actions={
        outcome.source && (
          <a className="at-source-link" href={outcome.source} target="_blank" rel="noreferrer">
            Original transcript on Hugging Face
          </a>
        )
      }
    >
      <div className="at-outcome">
        <dl className="at-facts">
          {success !== null && (
            <div>
              <dt>Success</dt>
              <dd><SuccessScore score={success} /> of 100</dd>
            </div>
          )}
          {outcome.endedAt !== null && <div><dt>Ended</dt><dd>{clock(outcome.endedAt)}</dd></div>}
          {persona && <div><dt>Developer persona</dt><dd>{persona}</dd></div>}
          {committedLines !== null && committedLines > 0 && (
            <div>
              <dt>Committed lines</dt>
              <dd>{compact(committedLines)}</dd>
            </div>
          )}
          {committedLines !== null && committedLines > 0 && (
            <div className="at-lines">
              <dt>Written by the agent</dt>
              <dd>
                {agentShare !== null ? `${Math.round(agentShare)}%` : "Unknown"}
                {agentShare !== null && (
                  <span className="at-lines-bar" aria-hidden="true" style={{ "--agent": `${agentShare}%` } as CSSProperties} />
                )}
              </dd>
            </div>
          )}
          {branch && <div><dt>Branch</dt><dd className="at-mono">{branch}</dd></div>}
          {prompts !== null && <div><dt>Prompts</dt><dd>{compact(prompts)}</dd></div>}
          {checkpoints !== null && checkpoints > 0 && <div><dt>Checkpoints</dt><dd>{compact(checkpoints)}</dd></div>}
        </dl>
        {hasSummary && (
          <div className="at-summary">
            {outcome.intent && <p><strong>Intent.</strong> {outcome.intent}</p>}
            {outcome.summary && <p><strong>Outcome.</strong> {outcome.summary}</p>}
            {outcome.friction.length > 0 && <Points title="Friction" points={outcome.friction} />}
            {outcome.openItems.length > 0 && <Points title="Left open" points={outcome.openItems} />}
          </div>
        )}
        {files.length > 0 && (
          <details className="at-files">
            <summary>
              <Icon name="chevron-down" size={16} className="at-disclosure" />
              Files touched <b className="at-files-count">{files.length}</b>
            </summary>
            <ul>
              {files.map((file) => (
                <li key={file} className="at-mono">{file}</li>
              ))}
            </ul>
          </details>
        )}
      </div>
    </Section>
  );
}

function Points({ title, points }: { title: string; points: string[] }) {
  return (
    <div>
      <p><strong>{title}.</strong></p>
      <ul>
        {points.map((point) => (
          <li key={point}>{point}</li>
        ))}
      </ul>
    </div>
  );
}
