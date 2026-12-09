import { Page, Section } from "@spiraldb/appkit";
import { Link } from "react-router-dom";

/** One step of the data's path, with the call that does it, trimmed from the app's service. */
interface Step {
  title: string;
  body: string;
  code?: string;
}

const STEPS: Step[] = [
  {
    title: "Receive what agents send",
    body:
      "Claude Code and Codex export their OpenTelemetry logs to the service: prompts, replies, model requests with their " +
      "usage, and tool results. The service turns each record into a row of a Spiral table, and writes the exports that " +
      "reach a Project within half a second as one batch.",
    code: `// Append one batch of agent events to the Project's events table.
events.ingest((schema, batches)).await?;`,
  },
  {
    title: "Query them when you open a page",
    body:
      "Every page is a query Spiral runs next to the data, with no copies or summaries to keep in step. The Overview adds " +
      "up the events by time, agent, model and tool, and only those totals leave Spiral.",
    code: `// The Overview: Spiral adds up the range's events by minute, agent, model and tool.
let totals = events.scan(ScanOptions {
    filter: Some(in_range(selection)),
    emit: Some(Emit::Aggregate(Aggregate {
        groups: vec!["bucket", "agent", "kind", "model", "tool_name", "tool_failed"],
        aggregates, // tokens, model calls, durations…
        ..
    })),
    ..ScanOptions::default()
}).await?;`,
  },
];

/** How the app is made: what Spiral does for it, in the order the data goes. */
export function BuiltOnSpiralPage() {
  return (
    <Page
      layout="workspace"
      title="Built on Spiral"
      description={
        <p>
          This app is a React front end and a Rust service on the Spiral SDK. Spiral stores every event, runs every query and
          signs every viewer in; the traces need no other database.
        </p>
      }
    >
      <Section title="From agent to page" description="The path every event takes, with the Spiral call at each step.">
        <ol className="at-built-steps">
          {STEPS.map((step, i) => (
            <li key={step.title} className="at-built-step">
              <span className="at-built-number" aria-hidden="true">{i + 1}</span>
              <div className="at-built-body">
                <h3>{step.title}</h3>
                <p>{step.body}</p>
                {step.code && (
                  <pre className="at-code" aria-label={`${step.title}, in Rust`}>
                    <code>{step.code}</code>
                  </pre>
                )}
              </div>
            </li>
          ))}
        </ol>
        <p className="at-note">Code trimmed from the app's service for reading.</p>
      </Section>

      <Section title="Who sees what">
        <p className="at-built-prose">
          Viewers sign in with their Spiral account. A Project of yours is read with your own credentials, so Spiral's
          permissions decide what you can read there; the app holds no access rules of its own. The shared demo is read
          by the app itself, for anyone signed in whose organization has installed it.
        </p>
      </Section>

      <Section title="At scale">
        <p className="at-built-prose">
          The demo replays thousands of real coding sessions from the public SWE-chat dataset at once, as Claude Code and
          Codex sending their logs to this app the way your agents do once you <Link to="/connect">connect them</Link>. The
          demo's Overview shows how many sessions are running and how many log records arrive each second.
        </p>
      </Section>
    </Page>
  );
}
