import type { CSSProperties } from "react";

import type { SessionOutcome } from "../data/sessionEvents.ts";
import { clock, compact } from "../format.ts";
import { Icon } from "./Icon.tsx";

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
 * user's persona, who wrote the committed lines, the files it touched, and for some sessions a
 * written summary.
 */
export function OutcomeCard({ outcome }: { outcome: SessionOutcome }) {
  const { success, persona, agentShare, committedLines, files, branch, prompts, checkpoints } = outcome;
  const hasSummary = outcome.intent || outcome.summary || outcome.friction.length > 0 || outcome.openItems.length > 0;
  return (
    <section className="at-section">
      <div className="at-section-head">
        <div>
          <h2 className="a-section">Outcome</h2>
          <p className="at-section-copy">
            SWE-chat's verdict on the session{outcome.endedAt !== null && <>, written when it ended at {clock(outcome.endedAt)}</>}.
          </p>
        </div>
        {outcome.source && (
          <a className="at-source-link" href={outcome.source} target="_blank" rel="noreferrer">
            Original transcript on Hugging Face
          </a>
        )}
      </div>
      <div className="at-outcome">
        <dl className="at-facts">
          {success !== null && (
            <div>
              <dt>Success</dt>
              <dd><SuccessScore score={success} /> of 100</dd>
            </div>
          )}
          {persona && <div><dt>User persona</dt><dd>{persona}</dd></div>}
          {committedLines !== null && committedLines > 0 && (
            <div className="at-lines">
              <dt>Committed lines</dt>
              <dd>
                {compact(committedLines)}, {agentShare !== null ? `${Math.round(agentShare)}% written by the agent` : "authorship unknown"}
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
              <Icon name="expand_more" className="app-icon-sm at-disclosure" />
              {files.length === 1 ? "1 file touched" : `${files.length} files touched`}
            </summary>
            <ul>
              {files.map((file) => (
                <li key={file} className="at-mono">{file}</li>
              ))}
            </ul>
          </details>
        )}
      </div>
    </section>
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
