import { List, ListItem, Page, PagePanel, Section } from "@spiraldb/appkit";
import { Button, Callout, CopyButton, Field, FormActions, FormGrid, NativeSelect, SegmentedControl, TextField } from "@spiraldb/react/controls";
import { useState, type FormEvent } from "react";
import { Link } from "react-router-dom";

import { ListSkeleton } from "../components/Skeletons.tsx";
import {
  datasetTable,
  isDatasetName,
  loadDataset,
  loadDatasets,
  pythonSnippet,
  saveDataset,
  type DatasetFilter,
  type DatasetVersion,
} from "../data/datasets.ts";
import { useLoad } from "../data/load.ts";
import { useNow } from "../data/now.ts";
import { useProjects } from "../data/projects.ts";
import { agentName, ago, count } from "../format.ts";

/** The ranges a dataset picks sessions from, each up to when it is saved. */
const RANGES = [
  { id: "24h", label: "Last 24 hours", ms: 86_400_000 },
  { id: "7d", label: "Last 7 days", ms: 7 * 86_400_000 },
  { id: "30d", label: "Last 30 days", ms: 30 * 86_400_000 },
  { id: "90d", label: "Last 90 days", ms: 90 * 86_400_000 },
] as const;
type RangeId = (typeof RANGES)[number]["id"];

const AGENTS = ["claude_code", "codex", "gemini_cli"] as const;

/** A session predicate: either kind, or only sessions that hold it, or only those that do not. */
type Either = "any" | "with" | "without";
const predicate = (choice: Either): boolean | undefined => (choice === "any" ? undefined : choice === "with");

/** Sessions saved as named, versioned tables of the current Project. Sample data keeps none. */
export function DatasetsPage() {
  const { current } = useProjects();
  if (!current || current.isDemo) {
    return (
      <Page layout="workspace" title="Datasets">
        <Callout tone="info" title="Datasets are saved in your own Projects">
          <p>Pick one of your Projects, or <Link to="/setup">set one up</Link> and send it your agents' sessions.</p>
        </Callout>
      </Page>
    );
  }
  return <ProjectDatasets key={current.id} project={current.id} />;
}

function ProjectDatasets({ project }: { project: string }) {
  // Saving reads the list again under a new key, past the shared reads' minute.
  const [saves, setSaves] = useState(0);
  const [opened, setOpened] = useState<string>();
  const loaded = useLoad(`datasets:${project}:${saves}`, loadDatasets);
  const maxSessions = loaded.status === "ready" ? loaded.value.maxSessions : undefined;
  return (
    <Page
      layout="workspace"
      title="Datasets"
      description="Sessions saved as versioned Spiral tables in this Project, one row per session, for evals and replay."
      panel={
        opened && (
          <PagePanel title={opened} onClose={() => setOpened(undefined)}>
            <Versions key={`${opened}:${saves}`} project={project} name={opened} />
          </PagePanel>
        )
      }
    >
      <Section
        title="Save sessions"
        description={`A dataset keeps the ${maxSessions === undefined ? "" : `${count(maxSessions)} `}most recently active sessions that match. Saving a name again writes its next version.`}
      >
        <SaveForm
          onSaved={(name) => {
            setSaves((n) => n + 1);
            setOpened(name);
          }}
        />
      </Section>
      <Section title="Saved">
        {loaded.status === "loading" && <ListSkeleton rows={3} />}
        {loaded.status === "error" && <p className="at-error">Cannot read the datasets: {loaded.error}</p>}
        {loaded.status === "ready" && (
          <List empty="No datasets yet">
            {loaded.value.datasets.map((dataset) => (
              <ListItem
                key={dataset.name}
                title={dataset.name}
                description={`${count(dataset.versions)} ${dataset.versions === 1 ? "version" : "versions"} · ${count(dataset.latest.sessions)} sessions · saved by ${dataset.latest.createdBy} ${ago(dataset.latest.createdAt, Date.now())}`}
                onOpen={() => setOpened(dataset.name)}
                openLabel={`Open ${dataset.name}`}
              />
            ))}
          </List>
        )}
      </Section>
    </Page>
  );
}

/** Picks sessions with a filter and saves them under a name. */
function SaveForm({ onSaved }: { onSaved: (name: string) => void }) {
  const [name, setName] = useState("");
  const [range, setRange] = useState<RangeId>("7d");
  const [agent, setAgent] = useState("");
  const [person, setPerson] = useState("");
  const [repo, setRepo] = useState("");
  const [failures, setFailures] = useState<Either>("any");
  const [transcript, setTranscript] = useState<Either>("any");
  const [isSaving, setIsSaving] = useState(false);
  const [error, setError] = useState<string>();
  const isNameValid = name === "" || isDatasetName(name);

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (!isDatasetName(name)) return;
    const toMs = Date.now();
    const filter: DatasetFilter = {
      fromMs: toMs - RANGES.find((r) => r.id === range)!.ms,
      toMs,
      agent: agent || undefined,
      person: person.trim() || undefined,
      repo: repo.trim() || undefined,
      hasFailures: predicate(failures),
      hasFullTranscript: predicate(transcript),
    };
    setIsSaving(true);
    setError(undefined);
    try {
      const saved = await saveDataset(name, filter);
      onSaved(saved.name);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setIsSaving(false);
    }
  };

  return (
    <form onSubmit={(e) => void submit(e)} className="at-dataset-form">
      <FormGrid columns={3}>
        <Field label="Name" hint="Lowercase letters, digits and underscores" error={isNameValid ? undefined : "Start with a lowercase letter; use lowercase letters, digits and underscores."}>
          <TextField mono value={name} onChange={(e) => setName(e.target.value)} placeholder="failing_edits" required />
        </Field>
        <Field label="Range">
          <NativeSelect value={range} onChange={(e) => setRange(e.target.value as RangeId)}>
            {RANGES.map((r) => (
              <option key={r.id} value={r.id}>{r.label}</option>
            ))}
          </NativeSelect>
        </Field>
        <Field label="Agent">
          <NativeSelect value={agent} onChange={(e) => setAgent(e.target.value)}>
            <option value="">All agents</option>
            {AGENTS.map((a) => (
              <option key={a} value={a}>{agentName(a)}</option>
            ))}
          </NativeSelect>
        </Field>
        <Field label="Person" hint="As agents report the user">
          <TextField value={person} onChange={(e) => setPerson(e.target.value)} placeholder="Anyone" />
        </Field>
        <Field label="Repository">
          <TextField mono value={repo} onChange={(e) => setRepo(e.target.value)} placeholder="Any" />
        </Field>
      </FormGrid>
      <FormGrid columns={2}>
        <Field label="Failures">
          <SegmentedControl
            label="Failures"
            value={failures}
            onValueChange={setFailures}
            options={[
              { value: "any", label: "Any" },
              { value: "with", label: "Some failed" },
              { value: "without", label: "None failed" },
            ]}
          />
        </Field>
        <Field label="Full transcript">
          <SegmentedControl
            label="Full transcript"
            value={transcript}
            onValueChange={setTranscript}
            options={[
              { value: "any", label: "Any" },
              { value: "with", label: "Uploaded" },
              { value: "without", label: "Not uploaded" },
            ]}
          />
        </Field>
      </FormGrid>
      {error && <p className="at-error" role="alert">{error}</p>}
      <FormActions>
        <Button type="submit" variant="primary" loading={isSaving} disabled={!isDatasetName(name)}>
          Save dataset
        </Button>
      </FormActions>
    </form>
  );
}

/** Dataset `name`'s versions, newest first, and how to read them. */
function Versions({ project, name }: { project: string; name: string }) {
  const loaded = useLoad(`dataset:${project}:${name}`, () => loadDataset(name));
  const now = useNow();
  if (loaded.status === "loading") return <ListSkeleton rows={2} />;
  if (loaded.status === "error") return <p className="at-error">Cannot read {name}: {loaded.error}</p>;
  const { versions } = loaded.value;
  const table = datasetTable(name);
  const newest = versions[0];
  const snippet = pythonSnippet(project, table, newest.version);
  return (
    <div className="at-dataset-versions">
      <Section level={3} title="Read it in Python" description="With the spiral package, signed in with spiral login.">
        <pre className="at-code"><code>{snippet}</code></pre>
        <CopyButton value={snippet} label="Copy the Python" />
      </Section>
      <Section level={3} title="Versions">
        <List>
          {versions.map((version) => (
            <ListItem
              key={version.version}
              title={`${count(version.sessions)} sessions${version.matched > version.sessions ? ` of ${count(version.matched)} that matched` : ""}`}
              description={
                <>
                  <span>{describeFilter(version.filter)}</span>
                  <br />
                  <span>Saved by {version.createdBy} {ago(version.createdAt, now)}</span>
                </>
              }
              actions={<CopyButton value={address(table, version)} label={`Copy ${table}@v${version.version.slice(0, 8)}…`} />}
            />
          ))}
        </List>
      </Section>
    </div>
  );
}

const address = (table: string, version: DatasetVersion) => `${table}@v${version.version}`;

const day = (ms: number) => new Date(ms).toLocaleString(undefined, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });

/** A version's filter as one line. */
function describeFilter(filter: DatasetFilter): string {
  const parts = [`${day(filter.fromMs)} – ${day(filter.toMs)}`];
  if (filter.agent) parts.push(agentName(filter.agent));
  if (filter.person) parts.push(filter.person);
  if (filter.repo) parts.push(filter.repo);
  if (filter.hasFailures !== undefined) parts.push(filter.hasFailures ? "a tool or request failed" : "none failed");
  if (filter.hasFullTranscript !== undefined) parts.push(filter.hasFullTranscript ? "transcript uploaded" : "no transcript");
  return parts.join(" · ");
}
