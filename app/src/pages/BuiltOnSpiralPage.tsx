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
    title: "Write every event",
    body:
      "Coding agents' events stream into a Spiral table: prompts, model turns, tool calls and their results, one row each. " +
      "One call writes a batch, and its events can be queried seconds later.",
    code: `// Append a batch of agent events to the events table.
events.ingest((schema, batches)).await?;`,
  },
  {
    title: "Keep summaries beside them",
    body:
      "As events land, the service adds them up into two more Spiral tables, per-session totals and per-second activity, " +
      "so the Live and Sessions pages read compact summaries instead of every event.",
  },
  {
    title: "Query them live",
    body:
      "Every page is a query that Spiral runs next to the data. Sessions adds up the summary table by session, a session's " +
      "page reads its events by ID, and Search filters every prompt and command for a phrase.",
    code: `// The Sessions page: Spiral adds up each session's rows.
let sessions = summaries.scan(ScanOptions {
    filter: Some(active_since(window)),
    emit: Some(Emit::Aggregate(Aggregate {
        groups: vec!["session_id".into()],
        aggregates, // first and last event, events, tool calls, tokens…
        ..
    })),
    ..ScanOptions::default()
}).await?;`,
  },
  {
    title: "Search by meaning",
    body:
      "Each prompt's and each session's embedding streams into Spiral tables beside the events. A Vector Index over each " +
      "refreshes every minute with the rows that came, so Search finds what users asked in any wording or language, and " +
      "each session lists the sessions most like it.",
    code: `// Search by meaning: the prompts of the last hour nearest a phrase.
let index = project.vector_index("main", "prompt_vector_search").await?;
let nearest = index.search(embed(phrase).await?, VectorSearchOptions {
    limit: 30,
    filter: Some(observed_since(an_hour_ago)),
    columns: vec!["session_id".into(), "text".into()],
    ..Default::default()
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
          signs every viewer in; the traces need no other database or search index.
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
          Viewers sign in with their Spiral account, and every query runs with the viewer's own credentials, so Spiral's
          permissions decide what each person can read. The app holds no access rules of its own.
        </p>
      </Section>

      <Section title="At scale">
        <p className="at-built-prose">
          Events from thousands of concurrent agent sessions land in these tables while you read them.{" "}
          <Link to="/live">The Live page</Link> shows the load it is handling right now and how long each query takes.
        </p>
      </Section>
    </Page>
  );
}
