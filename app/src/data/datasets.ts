import { projectApi } from "./projects.ts";
import { api } from "../spiral/session.ts";

/** Which sessions a dataset holds: those with events in the range that match every other field
 * it names. An absent predicate keeps both kinds. */
export interface DatasetFilter {
  fromMs: number;
  toMs: number;
  agent?: string;
  /** The person, as agents report them. */
  person?: string;
  repo?: string;
  hasFailures?: boolean;
}

/** One saved version of a dataset: its table version and how it was made. */
export interface DatasetVersion {
  /** The version's ID, as `dataset_<name>@v<version>` reads it. */
  version: string;
  sessions: number;
  /** The sessions the filter matched, of which the version kept the most recently active. */
  matched: number;
  createdBy: string;
  createdAt: number;
  filter: DatasetFilter;
}

export interface DatasetSummary {
  name: string;
  versions: number;
  latest: DatasetVersion;
}

export interface DatasetList {
  datasets: DatasetSummary[];
  /** The most sessions a version keeps. */
  maxSessions: number;
}

export interface DatasetVersions {
  name: string;
  versions: DatasetVersion[];
}

export const loadDatasets = () => api<DatasetList>(projectApi("/datasets"));

export const loadDataset = (name: string) => api<DatasetVersions>(projectApi(`/datasets/${encodeURIComponent(name)}`));

/** Save the sessions `filter` picks as dataset `name`'s next version. */
export const saveDataset = (name: string, filter: DatasetFilter) =>
  api<{ name: string; saved: DatasetVersion }>(projectApi("/datasets"), {
    method: "POST",
    body: JSON.stringify({ name, filter }),
  });

/** Dataset `name`'s table in the Project, as the backend names it. */
export const datasetTable = (name: string) => `dataset_${name}`;

/** Whether `name` can name a dataset, as the backend checks it. */
export const isDatasetName = (name: string) => /^[a-z][a-z0-9_]{0,47}$/.test(name);

/** Python that reads `table` of `project` at `version` with the `spiral` package. */
export function pythonSnippet(project: string, table: string, version: string): string {
  return `import spiral

head = spiral.Client().project("${project}").branch()
sessions = head.table("${table}@v${version}").to_arrow()  # "${table}" reads the newest version

# Each row is one session: session_id, then its events in the order the agent recorded them.
row = sessions.slice(0, 1).to_pylist()[0]
for event in row["events"]:
    print(event["event_name"], event["tool_name"])
`;
}
