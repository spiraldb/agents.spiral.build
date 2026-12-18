# Agents

A web app that shows what a team's coding agents do and cost, from the OpenTelemetry logs Claude
Code, Codex and Gemini CLI send it, stored and queried in Spiral. Its reader is the platform or
developer-productivity team that rolled the agents out across a company and owns their spend and
security sign-off; a single session's page is the drill-down. Its shared demo is fed by a replayer that plays
real [SWE-chat](https://huggingface.co/datasets/SALT-NLP/SWE-chat) Claude Code and Codex sessions
as a fleet of agents exporting their logs to the app, exactly as connected agents do.

Only the production build at `https://agents.spiral.build` loads [Plausible](https://plausible.io/data-policy)
to measure page views and engagement. It reports fixed screen paths without Project or session IDs,
query strings, fragments, referrers or trace data. Local and self-hosted copies do not load the tracker.
[Spiral privacy policy](https://spiraldb.com/privacy)

- `worker/` is the app's Cloudflare Worker, the public origin. It serves the page, holds each
  browser's session (Spiral sign-in, tokens sealed in an HttpOnly cookie and refreshed while
  serving) and every Spiral credential, and forwards the API to the backend with the token each
  request may use: the signed-in user's, or for the sample data one narrowed to that Project. It
  answers the session routes `@spiraldb/appkit` expects (`/session`, `/oauth/cookie/*`).
- `backend/` is one Rust service, the `agent-traces` binary, behind the Worker: it runs the
  pages' scans with the token the Worker forwards, takes agents' OTLP exports at `/v1/logs`,
  keeps keys and the replayer's settings in PostgreSQL, and runs the replayer. Python scripts
  beside it prepare a stack: `copy_source.py` copies the replay source, `build_pool.py` picks the
  sessions the replay plays, and `register_app.py` registers the Application.
- `app/` is a React app on `@spiraldb/appkit`'s `SpiralApp`, with no Spiral credentials of its
  own. Its addresses name no Project: appkit's Project switcher picks it.
- `deploy/` holds the backend's image, its Cloud Run services and their release script, and a
  local PostgreSQL. It mirrors [o11y.spiral.build](https://github.com/spiraldb/o11y.spiral.build).

```
                     Cloudflare Worker agents                Cloud Run service agent-traces
 browser ──HTTPS──▶ [ page, /session, /oauth/cookie/* ] ──/api/ + Bearer──▶ [ backend :8081 ] ──▶ PostgreSQL
 agents ──OTLP────▶ [                                 ] ──/v1/logs──────▶   token: reads, permission checks
                                                                            installation: ingest
                     Cloud Run service agent-traces-replayer
                     [ backend :8081, replayer ] ──OTLP, like any agent──▶ /v1/logs
 /v1/logs ──ingest, per Project──▶ segments ──fold Task──▶ events ──scans──▶ the pages
```

## The pages

The app has five pages, each for the Project picked in the top bar:

- **Sessions** (`/sessions`): the sessions with events in the range, of one agent, person
  (`?user=`) or repository (`?repo=`) when the reader picks one, a page at a time, newest first or
  by the most estimated cost, tokens or failures, or the longest. The server ranks every session
  in the range by that measure before it cuts the page. Above the list, a timeline of the most
  recently active sessions shows when each waited on a model, ran a tool or waited on its
  developer (human wait). A session is a top-level agent session and the subagents it started.
  `/sessions/:id` shows one: its facts and outcome, its transcript, and its runs on a timeline;
  `?call=llm:<ms>` or `?call=tool:<ms>` opens the timeline on that call.
- **Usage** (`/usage`): the team's totals for the range: estimated cost, active people, agent
  runs, LLM calls, tokens, tool calls and errors. Each total picks the one chart below them, which
  the reader breaks down by agent, model, tool, person or repository, and tokens also by type;
  active people are counted per bucket, and each key entry counts them over the whole range. Each
  entry of the chart's key opens a side panel with the newest rows behind it, each linked to its
  session, and, for a model or a tool, its figures in the range. Broken down by person or
  repository, a table lists each one's sessions, cost, tokens and tool failure rate; below the
  chart, failure rates by tool and by model. The page opens on cost while list prices cover at
  least half the range's tokens, and on tokens otherwise.
- **Exposure** (`/exposure`): what the agents' tools reached across the team in the range. A
  row of totals, each the range's tool calls behind one view, selects a table: sensitive files
  (environment files, keys, cloud and registry credentials, kube configs, shell history, files
  named as secrets; templates such as `.env.example` are not), all files, risky commands (those
  that match a destructive or network pattern), commands by the program they start, and MCP
  servers and tools. A table holds its 50 most used rows, by sessions then calls, with how many
  there are and a search for the rest; each row opens the newest calls behind it. The patterns
  are one list each in `backend/src/exposure.rs`. Claude Code reports paths, commands and MCP
  servers only with `OTEL_LOG_TOOL_DETAILS=1`; Codex reports commands and MCP servers but no
  paths, since it reads and edits through the shell and patches. The receiver reads each shell
  call's command and program, and each MCP call's server and tool, into columns of their own, so
  the page never parses tool input; a Project's table gains those columns on its first write
  after they were added, and the page says from when in the range it found them.
- **Datasets** (`/datasets`): saves the sessions a filter picks as a named, versioned table of
  the Project, for evals and replay, and lists each dataset's versions with how to read them in
  Python. See [Datasets](#datasets).
- **Setup** (`/setup`) creates the events table only after a viewer with write access selects
  **Create the tables**. A new key appears once in the agent configuration. Setup tracks use
  of that key and shows the latest Project session since key creation. Sample data is read-only,
  so its Setup page offers a choice of Projects.

**Cost** is an estimate: each model's input, output, cache-read and cache-write tokens at its list
prices (`backend/src/prices.rs`, which names its sources and the day they were checked). A model
the table does not name exactly is unpriced: its tokens are counted apart and the page shows their
share, rather than a guessed rate. The estimate uses the 5-minute cache-write rate and each model's
short-context rate, so it is a floor for requests above a long-context threshold, and it knows no
negotiated discounts. Agents' own reported cost is shown only on a model request of one session,
as "Reported cost".

Addresses name no Project: `/sessions`, `/usage`, `/setup` read the Project chosen in appkit's
Project switcher, which remembers it, else the viewer's first own Project, else the sample data.
A visitor who is not signed in sees the splash at `/`, and can open the sample data from it
without signing in. Signed in, `/` opens Sessions when the Project has had events and Setup
otherwise; `/api/projects/{project}/summary` says when its keys last delivered an export, so
knowing costs no scan. The switcher lists the viewer's Projects first and the sample data last.
A session's address, `/sessions/<id>`, opens in whichever of the viewer's Projects (or the sample
data) holds it: the Worker looks, starting with the Project on screen, and the switcher follows;
a session it cannot show to a visitor asks them to sign in. Earlier addresses redirect with their
query: `/projects/<project>/...` to the same page in that Project, `/overview`, `/models`,
`/tools` and `/calls` to `/usage`, `/conversations[/:id]` to `/sessions[/:id]`, and `/connect`
to `/setup`. Opening or
switching to a Project changes nothing in it: Setup creates its tables only when asked. Spiral's
administrators also find the load generator under Admin, which replays into the open Project.

**Who sees what.** Viewers sign in with their Spiral account. A Project of theirs is read with
their own credential, so Spiral's permissions decide what they can read there; the app holds no
access rules of its own. The sample data is read for anyone, signed in or not, with a token the
Worker obtains as the app's installation and narrows (RFC 8693 exchange, ADR 087) to that Project
alone with read scopes, and only for reads.

**Sample data.** If the last demo key use was more than 15 minutes ago, the default range covers
the last 15 minutes of replay. The time selector shows the dates. An explicit range such as
`?range=15m` still ends at the current time. A fixed range keeps its original dates.

**At scale.** The sample data replays thousands of real coding sessions from SWE-chat at once,
as Claude Code and Codex sending their logs to this app the way a viewer's agents do once set
up. The load generator shows how many sessions run and how many log records arrive each second;
started from a connected Project of an administrator's own, it replays into that Project instead.

## The backend

The backend is a Rust crate on the [Spiral Rust SDK](https://crates.io/crates/spiral-sdk), like
o11y's. It has two commands: `serve` (the default) runs the HTTP server and the replayer, and
`setup` creates the demo's `events` table, its Automations and its rollups. In production the app and the
replayer run as two services of the same image: the app's backend sets `AGENT_TRACES_REPLAYER=off`,
and the replayer's sets `AGENT_TRACES_APP=off` and answers only `/api/readiness`, so the replay
never shares the app's CPU or memory.

The users' reads, the OTLP writes and the operator commands run their Table operations on a
ScanDAL server (`AGENT_TRACES_SCANDAL_URL`). The replayer, which reads the whole replay pool when
it starts, runs its own ScanDAL in the process: the SDK's `embedded` feature links libspiral,
which has SPFS (`AGENT_TRACES_SPFS_URL`) sign its storage requests and moves the bytes itself. A
local stack
without a ScanDAL server sets `AGENT_TRACES_READ_IN_PROCESS=on`, and the users' reads and the
operator commands run in the process too.
`deploy/native-runtime.sh` downloads the SDK release's libspiral archive and checks it against the
checksum the release pins; run it once before building, as CI and the image build do.

**Sign-in** is the Worker's ([worker/README.md](worker/README.md)). It runs the authorization
code flow with PKCE as the Application's confidential client (`private_key_jwt`), with the
callback `<origin>/oauth/cookie/callback`, and seals the tokens in an HttpOnly, `SameSite=Lax`
cookie. It refreshes the access token while serving a request, checks the `Origin` of every
change, and forwards the API with `Authorization: Bearer`. The backend holds no session.

**Who a request comes from.** Reads go to Spiral with the forwarded token, so Spiral decides what
they reach. Whatever the backend does as the app's installation for a caller (creating a
Project's tables, minting ingest keys, saving a dataset version, the load generator) first asks
Spiral which Organization the user's token reaches this Application's active installation in,
caching the answer for at most 60 seconds and never past the token's expiry. The token's claims
only label the user.

**Reads** are typed routes rather than a ScanDAL proxy. A proxy would have kept the browser's
SDK scans, but the SDK obtains a ScanDAL capability for every Table version it reads, which is a
Spiral credential in the browser unless the proxy also took over storage resolution. The routes
run the same scans in the backend, on one pinned table version each, and return JSON columns.
Replayer changes still require the user's own write permission on the Project the replay plays
into.

**What stays in the backend, and why.** The Worker took over the session, the credentials, the
sample data's narrowing and the Project list. The pages' scans and `/v1/logs` ingest stay: they
use the Rust SDK's Table reads and `Table::ingest`, which the TypeScript SDK does not have. So
does the replayer, a long-running process.

The backend's state is in PostgreSQL for now. Spiral apps keep their state in Cloudflare Durable
Objects, not Spiral (there is no Apps installation storage), and the planned shape is one object
per Project. It would hold that Project's replayer settings, replay batches and whether it is
connected (`tenants`), with an alarm driving its replay in place of the PostgreSQL lease
(`replayer_holders`) and heartbeats. Ingest keys would carry their Project in their visible
prefix, so the Worker routes an export to that Project's object, which checks the key's hash.
That removes today's lookup by hash across every tenant. The move is its own change: the
replayer and ingest keys are rebuilt around it.

Every page is a query run when the page opens: there are no rollup tables or in-memory copies to
keep in step. The routes, under `/api/projects/{project}`, are:

- `GET /activity`: one aggregate of the range's rows by time bucket, agent, kind, model, tool
  and whether the tool failed, each group with its estimated cost, for the Usage page. Only the
  groups leave ScanDAL. With `by=user` or `by=repo` it groups by the person or repository and the
  model in place of model and tool, for those breakdowns alone: in the default read they would
  multiply its groups by the people in each bucket, and a range with many would truncate every
  total. That read also counts each person's or repository's sessions;
- `GET /conversations`: the conversations (a top-level session and its subagents) with rows in
  the range, a page at a time, ranked first (`order`: `recent`, `cost`, `tokens`, `errors` or
  `longest`) and then added up, with their estimated cost, for the page alone;
- `GET /conversations/{id}`: one conversation's rows, for its transcript and timeline;
- `GET /calls`: the newest rows behind one of the Usage page's figures, without their text: LLM
  calls, tool calls, prompts, errors or failed model requests (`type`), of one agent, model, tool,
  person or repository when the query names one;
- `GET /exposure`: three aggregates of the range's tool results, by path, by command program and
  pattern, and by MCP server and tool, each per session and person so the backend counts the
  sessions and people behind each; sensitive paths are read apart so that a range past the group
  limit never folds them away. `/calls` takes the same keys (`file`, `program`, `flag`,
  `mcp_server`, `mcp_tool`) for the rows behind each;
- `GET /fleet`: the prompts, responses, model requests and tool results of the range's 15 most
  recently active conversations, with their titles and no other text, for the timeline above the
  session list. It returns at most 10,000 rows, the newest, the most a ScanDAL top-k keeps;
- `GET /datasets`, `POST /datasets`, `GET /datasets/{name}`: the Project's datasets, saving one,
  and one's versions (see [Datasets](#datasets)).

Every read is bounded by `observed_time`: the table is sorted by session and every fold's file
holds most live sessions, so the time bound is what skips older files. Every read also takes
`agent`, `user` and `repo`, which keep the rows of one agent, person or repository; agents put the
person and the repository on every row of a session, so those rows are its whole.

**Controls.** The replay plays into one Project at a time, the demo or any connected Project.
`GET /replayer` returns the replay into the route's Project: running or stopped, how many
sessions replay at once (`activeSessions`), whether a backend holds the replay, its last round,
the log records `/v1/logs` accepted from it per second over the last minute and the last 15
minutes, and `runningElsewhere`, the Project the replay plays into instead, if any. `PUT
/replayer` changes `running` and `activeSessions`, from 1 to 100,000; starting the replay into
one Project pauses it in the one it played into. Both are for the app's administrators, users
signed in to the Organization of the app's own installation (Spiral's), and, outside the demo,
only for a Project they can read or manage; to anyone else they answer 404, like a missing
route. A change also needs the Project's tables, created from Setup, and the user's own
authority over them: the user must read `events` and hold `table:write` on the Project, as
Spiral's permission check reports for that user. So that the check reports the
user's real permission, sessions request `tables:write`; the backend uses the token only to read
and check. Changes must come from the app's origin. Administrators find the load generator under
Admin in the sidebar (the session reports `isAdmin`), and those who may change it get a slider
for how many sessions replay at once and a Start/Pause button.

**The replayer** runs as a background task of the backend. It reads the pool, which lives in
the demo, as the Application's installation, then connects the demo Project as a user connects
theirs (a `tenants` row) and revokes the ingest keys of its earlier runs, in every Project. From
then on it is only an OTLP client: it posts protobuf, gzip-compressed exports to
`AGENT_TRACES_OTLP_ENDPOINT` (the app's own `/v1/logs` by default) with an ingest key it mints in
the Project it plays into, and the app writes them as it writes any agent's, into that Project's
`events`, where they stay beside its own agents'. Taking the lease, it pauses every replay, so
it sends nothing after a deploy or restart until an administrator starts it. Every second it
reads which Project's replay runs: none, it sends nothing; started again, it plays a new run;
moved to another Project, it revokes its key in the earlier one, mints one in the new one and
plays a new run there; a new number of sessions applies at once. Every 10 s it logs and records,
in the Project's `replayer_batches`, the exports and records it delivered and how many it
retried, failed or dropped.

Only one replayer may run, across instances and across the old and new revisions
during a deploy, since two would play every session twice. The replayer holds a PostgreSQL
session advisory lock; a second backend serves requests while its replayer waits for the lock,
and takes over when the first stops.

## How the replay works

The source is `recorded_events`: SWE-chat's observations in the order they arrived, with
`observed_time` as the arrival time. `build_pool.py` picks the sessions the replay plays into
`replay_pool`:

- **Sessions of 100 to 800 events that lasted 15 to 60 minutes,** about 3,000 of them and a
  million rows. Each one's events are spread to last 30 minutes: every time since the session's
  first event is multiplied by 30 minutes over its length. So every session lasts the same, and
  no session plays more than twice as fast or as slow as it happened. The load a session brings
  is its events over those 30 minutes, about 11 a minute on average.
- **Every timestamp holds the time since its session's first event,** from the Unix epoch, and
  `pool_session` numbers the sessions.

The replayer reads the pool once when it starts and turns each session into what its agent
would export (`backend/src/clients.rs`), with the logging switches the Setup page turns on:

- **Claude Code** with `OTEL_LOG_USER_PROMPTS` and `OTEL_LOG_TOOL_DETAILS` exports
  `claude_code.user_prompt`, `assistant_response`, an `api_request` per model request, and a
  `tool_result` once a tool returns, with its input and sizes but not its output; a subagent's
  records carry the parent's `session.id` and the subagent's `agent_id`. Long prompts and replies
  are cut as Claude Code cuts them. It exports every 5 s.
- **Codex** with `log_user_prompt` exports `codex.user_prompt`, `codex.agent_response`, a
  `codex.sse_event` per completed response with its usage, and `codex.tool_result` with the
  call's arguments and the first 2 KiB of its output, keyed by `conversation.id`. It exports
  every second.

Neither agent exports reasoning, a subagent's prompt or, by default, the repository, so the
replay sends none of them. A model request's tokens and cost are whatever SWE-chat recorded on
that message, and absent where it recorded none.

The replay plays the number of sessions asked for with as many players: each player plays one
pool session after another, back to back, sending each export at its time. Which sessions a
player plays, and how far into the first it joins, follow from a hash of the run, the player and
the group of players it joined with. So players that join together play different sessions from
random points of them, and the replay carries the load of that many sessions from the start. A
lower number stops the players that joined last at once; a higher one adds players that join
then.

- **Every session played is a new session.** Every ID gets a `~<run>p<player>g<group>k<turn>`
  suffix, where the run is new each time the replay starts, so no two runs share a session, and
  every time moves to when the player sent it.
- **Exports are sent as exporters send them.** Each export is its own request, retried up to five
  times on a transport error or a 429, 502, 503 or 504, after the `Retry-After` it was given or a
  growing backoff. At most 8,192 are in flight; one past that is dropped and counted.

## Writing through ingest and folds

`/v1/logs` does not commit. `Table::ingest` stores a batch as one numbered segment of the
writer and returns once it is durable; it makes no version, so no read sees the rows yet. Each
export waits up to half a second for others to the same Project, and they are stored together as
one batch: one write per Project every half second rather than one per export. An export is
answered once its batch is durable, and with a 503 when the Project's queue is full.

Once a segment is stored, the SDK requests the `spiral.table.fold@1` Task itself, at most every
10 s per writer; for the demo, an Automation that runs it every 60 s catches a request that
fails. A fold appends the segments waiting on `main` as one version, in the table's sort order
(`session_id`, `observed_time`, with a bloom filter on `session_id`). Every scan pays a request
per file, so `spiral.table.maintenance@2` merges them every 15 minutes: an Automation for the
demo, and the backend itself for tenant Projects, whose installation cannot create Automations.
Fold Tasks run on the Project's Worker pool; without one, ingested rows wait.

## Reading long ranges through rollups

Every read adds up the events in its range, so a day of the demo's replay took over a minute and
a week passed the proxy's 120 s timeout. For the demo, `setup` also creates rollups of `events`
([rollups.rs](backend/src/rollups.rs)): Tables of partial totals per bucket that Spiral refreshes
as folds append rows. One holds the Usage page's groups, one the same per person and repository,
one each session's figures per model, and one each session's tool calls, titles and first prompt,
and each is kept at the three bucket widths a range is cut into: 30 s for up to an hour, 10 min
for up to a day and 4 h for longer. Every range reads the tier of its bucket width in place of
`events`: the same aggregates add up their partial rows, so each answer keeps its shape and its
group limit. Such a read starts at the bucket its range starts in and misses the rows folded since
the last refresh. Exposure reads `events`, since it classifies paths and commands as it reads
them. Tenant Projects have no rollups, since their
installation cannot create the refresh Triggers.

## Connecting a team's agents

Besides the demo, a viewer can send their own agents' telemetry to a Spiral Project of theirs
and pick it from the Project switcher, which lists the viewer's Projects that the app's
installation in their Organization reaches, then the demo (Sample data). Every API route names
its Project (`/api/projects/{project}/...`). Tenant Projects are read with the viewer's own
credential; the shared demo is read with a token narrowed to it and has the replay's controls.

- **Set up.** On the Setup page, someone who may write to the Project has the backend create
  its `events` table, as the Application's
  installation in the viewer's Organization, and records the Project and its Organization
  (`tenants`): that installation writes the Project from then on. The backend finds each
  Organization's installation with the Application's key. Then the viewer has the backend
  issue an ingest key: `agt_` and 43 random characters, shown once and kept in PostgreSQL as a
  SHA-256 hash (`ingest_keys`). Spiral's credentials last at most a quarter of an hour and some
  agents can only send a fixed header, so the key is the app's own; it can be revoked there.
- **Export.** Claude Code, Codex and Gemini CLI export OTLP/HTTP log records to `/v1/logs`
  (protobuf or JSON, gzip or not) with the key in `x-agents-key` or as a bearer token. The key
  alone names the Project. `backend/src/otlp.rs` maps each agent's records to `events` rows
  and leaves out Codex's streamed progress; `/v1/metrics` and `/v1/traces` are accepted and
  dropped. The Setup page shows each agent's settings with the Project's endpoint, and Claude
  Code's managed settings for a whole team.
- **Write.** The exports that reach a Project within half a second become one batch of `events`,
  as described above. A Project needs a Worker pool
  to fold and maintain it.
- **Grant.** The installation must reach the Project. At sign-in, Agents requests
  `catalog:write` to publish the events table. It requests `compute:read` and `compute:run`
  for fold and maintenance Tasks. Setup lists the scopes that the installation lacks.
  When Spiral supplies a `configurationUrl`, **Check Project access** opens the installation
  in Spiral Studio. An Organization owner can approve the scopes there and choose which
  Projects the installation can access.
- **New Project.** An Application cannot create a Project, so once the installation reaches
  every Project, the Setup page's "Create a Project" has the backend propose a Spiral Action
  (`createProject`, `backend/src/new_projects.rs`) as the installation. The viewer approves the
  new Project and its managed Workers in Studio, with their own permissions, and Studio sends them
  back to `/setup?request_id=...` (`/connect` still redirects there), where the backend reads the
  Action's outcome and connects the Project.

## Datasets

A dataset is the sessions a filter picks (range, agent, person, repository, whether a tool or
model request failed), saved as a table of the Project for eval sets and replay environments.
`backend/src/datasets.rs` holds it.

- **Shape.** The table `dataset_<name>` has one row per session (a top-level session and its
  subagents): `session_id`, then `events`, the session's `events` rows in the range as an ordered
  list of structs, in the order the agent recorded them. A row per session is the unit an eval
  harness scores and a replay drives, and the list keeps each trajectory's order without a join.
  Nothing in a row restates another of its fields. Sessions that straddle the range keep only
  their events inside it.
- **Versions.** Saving a name again writes the table's next version holding only the new
  selection, and adds a row to the Project's `datasets` table (name, version, sessions kept and
  matched, who saved it, when, the filter as JSON) in the same commit, so a version and its
  record publish together. The page lists them from that table. The SDK names tables only at the
  Project's root, hence `dataset_<name>` rather than `datasets/<name>`; names are lowercase
  letters, digits and underscores.
- **Size.** A version keeps the 500 most recently active matching sessions and records how many
  matched; the backend reads and writes them 20 at a time. Picking sessions is one aggregate of
  the range by session, which must fit ScanDAL's group limit, or the save asks for a narrower
  filter. The demo keeps no datasets.
- **Who writes.** The viewer's own credential picks and reads the sessions, so a dataset holds
  only what they can read. The Application's installation in their Organization writes it, once
  Spiral's permission check says the viewer holds `table:write` on the Project, as connecting a
  Project does; the request must come from the app's origin.
- **Reading it.** With the `spiral` package, signed in with `spiral login`:

  ```python
  import spiral

  head = spiral.Client().project("<project>").branch()
  sessions = head.table("dataset_<name>").to_arrow()           # the newest version
  pinned = head.table("dataset_<name>@v<version>").to_arrow()  # one version
  ```

## Run it on a local stack

You need Rust (`rust-toolchain.toml` pins the version), [uv](https://docs.astral.sh/uv/), Node 20
or later, Docker, and the local stack of a spiraldb worktree (`just dev up`) with a Worker for the
project. The scripts use the Python `spiral-sdk` 0.16.67 or later.

1. Copy a slice of the source. `export` reads hosted `agent-traces-recovery-545686`, so run it in
   a shell without the stack's environment, signed in with `spiral login`; it writes Parquet to
   `data/`, which git ignores. The other steps run with the stack's environment:

   ```bash
   uv run backend/copy_source.py export --rows 200000
   ```

   ```bash
   eval "$(python3 <spiraldb-worktree>/tools/dev/stack.py env)"
   export AGENT_TRACES_PROJECT=<project>
   uv run backend/copy_source.py load
   ```

   Then pick the sessions the replay plays and spread each to 30 minutes, with DuckDB, and load
   them:

   ```bash
   uv run backend/build_pool.py build
   uv run backend/build_pool.py load
   ```

2. Register the Application, give it a key and install it for the project. It writes
   `data/backend.env`, `data/app-key.json` and the Worker's `worker/.dev.vars` (with a new
   session-sealing secret). On a local stack
   the API's token audience is its `127.0.0.1` address, and ScanDAL keeps the hosted audience:

   ```bash
   uv run backend/register_app.py \
     --api-url "http://127.0.0.1:${SPIRAL__SERVER__URL##*:}" --auth-url "$SPIRAL_AUTH_URL" \
     --spfs-url "$SPIRAL__SPFS__URL" --scandal-url http://localhost:4281 \
     --scandal-audience https://scandal.spiraldb.dev
   ```

3. Build the backend, then create `events`, its fold and maintenance Automations and its
   rollups.
   Spiral runs an Automation as the user or workload that created it, so `setup` acts with a
   user's access token in `AGENT_TRACES_SETUP_TOKEN`, here the stack's CLI login; the
   installation alone can only check that both are there:

   ```bash
   deploy/native-runtime.sh
   cargo build --release
   token="$(jq -r .tokens.access_token "$SPIRAL_AUTH_FILE")"
   env -i HOME="$HOME" PATH="$PATH" AGENT_TRACES_SETUP_TOKEN="$token" \
     bash -c 'set -a; source data/backend.env; exec target/release/agent-traces setup'
   ```

4. Start PostgreSQL and the backend ([deploy/local](deploy/local/README.md)). Run the backend
   without the stack's environment, so the Application's key is its only credential source:

   ```bash
   docker compose -f deploy/local/compose.yaml up -d
   ```

   ```bash
   env -i HOME="$HOME" PATH="$PATH" bash -c 'set -a; source data/backend.env; exec target/release/agent-traces serve'
   ```

5. Run the Worker, which forwards to the backend on 8081, then the app, and open
   http://127.0.0.1:3100. The dev server forwards `/api/`, `/oauth/`, `/session` and `/v1/` to
   the Worker on 8787. Sign in, then start the replayer from Admin.

   ```bash
   cd worker && npm install && npm run dev
   ```

   ```bash
   cd app && npm install && npm run dev
   ```

The browser reaches ScanDAL only through the backend. The ScanDAL server it uses must include
[spiraldb/spiraldb#10575](https://github.com/spiraldb/spiraldb/pull/10575). A local stack's
object store is plain-HTTP `localhost`, which the server refuses as a custom endpoint: build it
with `refuse_custom_endpoints: false` in `apps/spiral-scandal-server/src/main.rs` (local builds
only), `cargo build --release -p spiral-scandal-server`, and run `../../target/release/scandal`
from `apps/spiral-scandal-server` with `SPIRALDB__SPFS_ENDPOINT=$SPIRAL__SPFS__URL` and
`SPIRALDB__CAPABILITY_ISSUER=$SPIRAL_AUTH_URL`. The backend needs a ScanDAL server: it runs no
scans of its own.

## Deploy

[deploy/gcp](deploy/gcp/README.md) describes the backend's Cloud Run services, their first setup
and the GitHub Actions release that ships `main`'s newest commit with green CI. The same release
then deploys the page and its Worker ([worker/README.md](worker/README.md)).

## Operating

The operator commands read `data/backend.env` like the server (`set -a; source data/backend.env`):

- `agent-traces setup --reset` drops the demo's `events`, its Automations and its rollups and
  creates them again, with `AGENT_TRACES_SETUP_TOKEN`. In production the token comes from the current SDK's
  `spiral login` ([deploy/gcp](deploy/gcp/README.md)).
- The backend stops its replayer on SIGTERM; the next replayer waits paused until it is started.
- The replayer logs every 10 s what it delivered, retried, failed and dropped. Failed or dropped
  exports mean `/v1/logs` cannot keep up: scale the app's service, or lower the number of
  sessions.

## Known gaps

- Human wait (the agent waiting on its developer) shows only on the timeline of the 15 most
  recently active sessions. It is the gap from a response to the next prompt with no work
  between, which needs each session's events in order; no aggregate gives that, so the Usage page
  has no human-wait share per person or repository.

- A session's agent is the least `agent` among its rows and its model the greatest `model`:
  aggregates offer min and max, not the most common value.
- The sample data needs no sign-in, so the Worker reads it as the app's installation for anyone;
  its scans run on the backend at the app's cost.
- The replayer needs CPU between requests and one instance that stays up: its Cloud Run service
  disables CPU throttling and keeps one instance.
- The app cannot delete a dataset or one of its versions; every version stays readable by its ID.

## License

Copyright 2026 Spiral

Spiral licenses the source code in this repository under the [Apache License 2.0](LICENSE).
Third-party dependencies and external datasets retain their own licenses.
