# Agents

A live replay of real coding-agent sessions into Spiral, and a web app that watches them arrive
and lets its operators start, stop and pace the replay.

- `backend/` is one Rust service, the `agent-traces` binary: it signs users in with Spiral,
  serves shared demo reads as the Application's installation and tenant reads as each user,
  stores the replayer's settings and state in PostgreSQL, and runs the replayer, which turns the
  [SWE-chat](https://huggingface.co/datasets/SALT-NLP/SWE-chat) Claude Code and Codex sessions
  into a stream that never stops. Python scripts beside it prepare a stack: `copy_source.py`
  copies the replay source, `build_pool.py` picks the sessions the replay plays, and
  `register_app.py` registers the Application.
- `app/` is a React app with no Spiral credentials of its own. It calls the backend on its own
  origin.
- `deploy/` holds the container images, the Cloud Run service and its release script, and a
  local PostgreSQL. It mirrors [o11y.spiral.build](https://github.com/spiraldb/o11y.spiral.build).

```
                     Cloud Run service agent-traces (the app)
 browser ──HTTPS──▶ [ web: nginx :8080 ] ──/api/, /oauth/──▶ [ backend :8081 ] ──▶ PostgreSQL
                                                               user: tenant reads, permission checks
                                                               installation: shared demo reads
                     Cloud Run service agent-traces-replayer
                     [ backend :8081, replayer and roller ] ──▶ PostgreSQL
                       installation credential
 replay_pool ──replayer──ingest──▶ segments ──fold Task, per ingest──▶ events
 events ──roller, after each fold──▶ activity_by_second, session_updates,
                                       prompt_embeddings, session_embeddings ──▶ the pages
```

## The backend

The backend is a Rust crate on the [Spiral Rust SDK](https://crates.io/crates/spiral-sdk), like
o11y's. It has three commands: `serve` (the default) runs the HTTP server and the replayer, `setup`
creates the live table, its rollups and their Automations, and `status` checks the folded table.
In production the app and the replayer run as two services of the same image: the app's backend
sets `AGENT_TRACES_REPLAYER=off`, and the replayer's sets `AGENT_TRACES_APP=off` and answers only
`/api/readiness`, so a page's reads never share the replayer's memory.

The users' reads and the operator commands run their Table operations on a ScanDAL server
(`AGENT_TRACES_SCANDAL_URL`). The replayer, which reads and writes every row it ingests, runs its
own ScanDAL in the process: the SDK's `embedded` feature links libspiral, which has SPFS
(`AGENT_TRACES_SPFS_URL`) sign its storage requests and moves the bytes itself. A local stack
without a ScanDAL server sets `AGENT_TRACES_READ_IN_PROCESS=on`, and the users' reads and the
operator commands run in the process too.
`deploy/native-runtime.sh` downloads the SDK release's libspiral archive and checks it against the
checksum the release pins; run it once before building, as CI and the image build do.

**Sign-in** follows o11y. The backend runs the authorization code flow with PKCE on the
Application's public client registration, with the callback `<origin>/oauth/callback`. It checks
that the token works for this Application's active installation in the user's Organization, then
seals the session, the access token and the refresh grant in separate host-only, HttpOnly,
`SameSite=Strict` cookies (AES-GCM under `AGENT_TRACES_BROWSER_COOKIE_KEY`). One sign-in lasts up
to seven days; the page asks `/api/browser/session` to redeem the refresh grant shortly before
the access token expires. The browser never holds a Spiral token.

**Reads** are typed routes rather than a ScanDAL proxy. A proxy would have kept the browser's
SDK scans, but the SDK obtains a ScanDAL capability for every Table version it reads, which is a
Spiral credential in the browser unless the proxy also took over storage resolution. The routes
run the same scans in the backend, on one pinned table version each, and return JSON columns.
The shared demo Project (`AGENT_TRACES_PROJECT`) is readable by signed-in users of any Organization
with an active Agents installation. The backend reads it using its configured demo installation
(`AGENT_TRACES_INSTALLATION_ID` and the Application key), including table and vector searches;
viewers need no personal grant on the publisher's Project. Both cached and direct demo reads
check the viewer's installation, caching that check for at most 60 seconds and never beyond the
access token's expiry. All other Projects are read with the user's own credential. Replayer
changes still require the user's own write permission on the demo Project.

The routes are:

- `GET /api/live?since_ms=&after_activity=&after_sessions=`: what the rollups gained after each
  cursor: events and tokens per second and kind since `since_ms`, and each session's counts,
  state, title, first prompt and outcome added up. A first read takes the window's activity and
  the sessions active in the last five minutes. What it sends grows with the window and the
  sessions on screen, never with the events;
- `GET /api/live/ticks?ids=&since_ms=&after=`: the events of up to 20 followed sessions and their
  subagents in `events`, from a row ID on, for the session lanes;
- `GET /api/sessions?since_ms=&q=&agent=&repo=&user=&model=&persona=&outcome=&subagents=&offset=`:
  the sessions active in a window, filtered, newest activity first, one page of 300 with their
  subagents, and each filter's values;
- `GET /api/sessions/{id}/summary`: a session, its parent and its subagents, added up;
- `GET /api/sessions/{id}/events?after=`: one session's rows, from its first event on, and the
  session's outcome once it has ended. Every fold's file holds most live sessions, so the bound
  on `observed_time` is what skips older files; the snapshot knows when each session began;
- `GET /api/insights?since_ms=`: tool calls and failures per tool, Bash commands by kind, prompts
  by intent and pushback, and the most-touched files, for the rows observed since a time. The
  scan counts groups of plain columns, so only counts leave ScanDAL;
- `GET /api/search?q=&since_ms=`: the newest prompts and tool calls whose text contains `q`,
  matched by `spql.str.contains` in the scan.

Sessions carry the outcome of each session that ended: SWE-chat writes a `session` span when a
session ends, with its success score, the user's persona and the agent's share of the committed
lines in `attributes`, which the roller reads. `/api/insights` adds the window's outcomes, and
`/api/search` the sessions its matches are in.

**Controls.** `GET /api/replayer` returns the settings and status: running or stopped, how many
sessions replay at once (`activeSessions`), whether a backend holds the replay, the last batch,
and the rows ingested per second over the last minute and the last 15 minutes. `PUT
/api/replayer` changes `running` and `activeSessions`, from 1 to 100,000. Anyone signed in sees
the status; a change needs the user's own
authority over the live table: the user must read `events` and hold `table:write` on
its Project, as Spiral's permission check reports for that user. So that the check reports the
user's real permission, sessions request `tables:write`; the backend uses the token only to read
and check. Changes must come from the app's origin. The Live page starts and stops the replayer
and sets how many sessions replay at once with a slider.

**The replayer** runs as a background task of the backend, as the Application's installation:
it signs in with the Application's private key and never uses a user's token. It needs
`tables:write` to ingest and `compute:read` and `compute:run` to find and run fold Tasks; the
installation also needs `catalog:write` to publish the tables it creates in tenant Projects. Every
interval it reads its settings: stopped, it ingests nothing; started again, it resumes with its
sessions shifted by the stop; a new number of sessions applies at once.

Only one replayer may run per project, across instances and across the old and new revisions
during a deploy: each replayer ingests through a writer of its own, so two would store every
batch twice. The replayer holds a PostgreSQL session advisory lock; a second backend serves
requests while its replayer waits for the lock, and takes over when the first stops.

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

The replayer reads the pool into memory once when it starts, and never reads storage again while
it plays. It plays the number of sessions asked for with as many players: each player plays one
pool session after another, back to back. Which sessions a player plays, and how far into the
first it joins, follow from a hash of the player and of the group of players it joined with. So
players that join together play different sessions from random points of them, and the replay
carries the load of that many sessions from its first batch. A lower number stops the players
that joined last at once; a higher one adds players that join then.

- **Every session played is a new session.** Every ID gets a `~p<player>g<group>k<turn>` suffix,
  and `replay_pass` and `source_session_id` name the player's turn and the pool session. Every
  timestamp moves by when the player started the session, and `observed_time` is when the row
  arrived.
- **Subagents become sessions.** Claude Code logs a subagent's messages into its parent's
  transcript, and SWE-chat keeps them as the parent's `progress` rows of type `agent_progress`.
  The replayer writes each of them as a row of the subagent's own session, `<parent>:<call>`,
  where `<call>` is the `Task` call that started it. `parent_session_id` names the parent,
  `root_session_id` the top-level session and `agent_type` the subagent's type (`Explore`,
  `Plan`, ...). The prompt becomes a `prompt` row titled with the call's description, and tool
  calls and their results become `tool_call` and `tool_result` rows paired by `tool_call_id`.
  The app lists subagents under their parents, draws their runs under the parent's ribbon lane
  and opens their steps under the `Task` call.
- **Observations become agent events.** `events` holds what coding agents' telemetry records,
  not SWE-chat's shape (`backend/src/events.rs`): a stable `agent` ID, the agent run's
  `session_id`, a `kind` (`prompt`, `response`, `thinking`, `tool_call`, `tool_result`,
  `compaction`, `queued_prompt`, `session`, `other`) beside the agent's own `event_name`, the
  tool's name, call ID, input, output and whether it failed, the model, tokens counted the same
  way for every agent (input without cached input, output with reasoning), the prompt and
  response text, and every attribute as JSON text. SWE-chat records no per-request usage, cache
  tokens or cost, so the replay leaves those null. Values SWE-chat keeps in JSON that readers
  filter and group by get plain columns too: the repo, the AI title, the Bash category, the
  prompt's intent and pushback, and a tool call's file path.

Every 10 s the rows due by then form one batch, of at most `AGENT_TRACES_MAX_BATCH_ROWS` rows
(50,000) and about 100 MiB; a replay that has fallen behind takes batch after batch until it is
caught up, and logs how far behind it is. Each row also records `replay_pass`,
`source_session_id` and the `batch_seq` that ingested it. `events` is sorted by `session_id`,
`observed_time`, and keeps a bloom filter on `session_id`.

## Rollups

The pages read two small tables the replayer's roller appends after each fold, instead of the
rows themselves (`backend/src/rollup.rs`):

- `activity_by_second`: per batch, second and kind of event (prompt, thinking, reply, tool call,
  tool result, tool failure, other), how many events and tokens came;
- `session_updates`: per batch and session, its counts, first and last event, its latest state,
  first prompt and newest title, and its outcome once it ended. State, prompt and title lead with
  the time they came, so an aggregate's max and min find the latest and the first.

Whenever folds reach new batches, the roller reads those batches of `events`, a few
batches at a time, rolls them up and ingests the rollups like any table, whole batches per
segment. The roller starts after the newest batch folded when it starts, so it rolls each batch
once and never catches up: a restart leaves a gap of the minute it was down, which passes out of
the pages' windows.
The Live page's flow strip, rates and session field, the Sessions list, a session's header and the
Insights outcomes read these, so a page's reads grow with the seconds and sessions it shows, not
with the events: about ten thousand rows a minute at 5,000 sessions become a few hundred cells and
one row per session and batch. `setup` creates both tables, sorted (`session_updates` by session,
with a bloom filter), and their fold and maintenance Automations.

## Writing through ingest and folds

The replayer does not commit. `Table::ingest` stores a batch as one numbered segment of the
handle's writer and returns once it is durable: 0.04–0.1 s per batch on a local stack, where
committing similar batches took 1.7–2.9 s. It makes no version, so no read sees the rows yet.
Once the segment is stored, the SDK requests the `spiral.table.fold@1` Task itself, at most every
10 s per writer; an Automation that runs it every 60 s catches a request that fails. A fold
appends the segments waiting on `main` as one version, in the table's sort order.
Every scan pays a request per file, so a second Automation runs `spiral.table.maintenance@2`
every 15 minutes to merge them. A batch goes to ScanDAL as record batches of at most 16 MiB, cut
by each row's size, because ScanDAL refuses a record batch over 64 MiB.

That shapes the design in four places.

**One table.** Each batch is a single segment, so it is in the table entirely or not at all, and
the app derives sessions from the observations rather than from rollup tables that would fold
out of step with them.

**Rows arrive a fold at a time.** A fold appends the batches since the last one at once, about
10 s of rows, or a minute's when the Automation does the folding. The Live page
shows a playhead instead of the clock: it trails the clock by about one fold interval, learned
from how late each fold lands, so each fold's rows play in at the times they happened rather than
appearing together. The ribbon keeps a session in its row until it has been quiet for a minute,
and the latest events slide in as the playhead reaches them, at most four a second. Pausing holds
the page at one moment; the range picker sets how far back the ribbon and the throughput lines
reach. The page keeps half an hour of rows, and a longer range reads the table again.

**Row IDs come from the fold.** A row has no ID until a fold appends it, and a fold numbers its
rows in the table's sort order, by session. Every fold numbers its rows above all earlier rows,
though, so a reader that remembers the last row ID it read sees every later row exactly once.
That is how `/api/live/rows` tails the table. A session page finds its rows by `session_id`:
every fold file spans the whole range of session IDs, so min/max statistics cannot skip files
for one session, but the bloom filter can.

**Resuming.** The replay's state after a batch (which players play and since when,
and the end of the emitted rows) cannot be read back from the observations. The backend keeps it
in PostgreSQL, one row per batch:

1. Before it ingests batch N, the replayer stores the state after N.
2. On start, it folds the table until a fold finds nothing waiting, so whatever earlier runs
   stored is in the table.
3. It resumes from the state of the newest `batch_seq` in the table, and forgets the states of
   later batches, which never reached it.

Within one run, an ingest that fails is retried with the same rows on the same handle, and the
writer stores them once. So no batch is skipped or there twice. Fold Tasks run on the project's
Worker pool; without one, ingested rows wait, and a start waits in step 2.

## Your own agents

Besides the demo, a viewer can send their own agents' telemetry to a Spiral Project of theirs
and pick it from the Project menu, which lists the demo and the viewer's Projects that the app's
installation in their Organization reaches. Every page's route names its Project
(`/api/projects/{project}/...`). Tenant Projects are read with the viewer's own credential;
the shared demo uses the server's installation and has the backend's in-memory copies, the
replay's controls and the Vector Indexes.

- **Connect.** On the Connect page, someone who may write to the Project has the backend create
  its `events`, `activity_by_second` and `session_updates` tables, as the Application's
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
  dropped. The Connect page shows each agent's settings with the Project's endpoint.
- **Write.** Each accepted export is one batch (`ingest_batches` numbers them per Project): the
  backend ingests the rows into `events` and their rollups into the summary tables in the same
  request, so a tenant needs no roller. The writers ask for folds as they ingest; the installation
  cannot create Automations, so the backend asks for each tenant table's maintenance every 15
  minutes. A Project needs a Worker pool to run them.
- **Grant.** The installation must reach the Project. When it reaches only the Projects an
  Organization picked, the Connect page links to Spiral's page for the installation
  (`configurationUrl`), where an owner chooses every Project, including ones created later.
- **New Project.** An Application cannot create a Project, so once the installation reaches
  every Project, the Connect page's "Create a Project" has the backend propose a Spiral Action
  (`createProject`, `backend/src/new_projects.rs`) as the installation. The viewer approves the
  new Project and its managed Workers in Studio, with their own permissions, and Studio sends them
  back to `/connect?request_id=...`, where the backend reads the Action's outcome and connects
  the Project.

## Run it on a local stack

You need Rust (`rust-toolchain.toml` pins the version), [uv](https://docs.astral.sh/uv/), Node 20
or later, Docker, and the local stack of a spiraldb worktree (`just dev up`) with a Worker for the
project. The backend uses the Rust `spiral-sdk` 0.1.23, whose embedded client keeps a bounded
amount of each payload it reads, so the replayer scans with one client for as long as it runs;
the scripts use the Python `spiral-sdk` 0.16.67 or later.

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
   `data/backend.env` (with a new cookie-sealing key) and `data/app-key.json`. On a local stack
   the API's token audience is its `127.0.0.1` address, and ScanDAL keeps the hosted audience:

   ```bash
   uv run backend/register_app.py \
     --api-url "http://127.0.0.1:${SPIRAL__SERVER__URL##*:}" --auth-url "$SPIRAL_AUTH_URL" \
     --spfs-url "$SPIRAL__SPFS__URL" --scandal-url http://localhost:4281 \
     --scandal-audience https://scandal.spiraldb.dev
   ```

3. Build the backend, then create `events` and its fold and maintenance Automations.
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

5. Run the app and open http://127.0.0.1:3100. The dev server forwards `/api/` and `/oauth/` to
   the backend on 8081. Sign in, then start the replayer on the Live page.

   ```bash
   cd app && npm install && npm run dev
   ```

   To work on the Live page without a backend, open http://127.0.0.1:3100/live?simulate=5000: the
   dev server then plays that many sessions in the page itself, at the replay's pace and folded
   every 15 seconds, up to the replayer's 100,000. Production builds leave the simulation out.

The browser reaches ScanDAL only through the backend. The ScanDAL server it uses must include
[spiraldb/spiraldb#10575](https://github.com/spiraldb/spiraldb/pull/10575). A local stack's
object store is plain-HTTP `localhost`, which the server refuses as a custom endpoint: build it
with `refuse_custom_endpoints: false` in `apps/spiral-scandal-server/src/main.rs` (local builds
only), `cargo build --release -p spiral-scandal-server`, and run `../../target/release/scandal`
from `apps/spiral-scandal-server` with `SPIRALDB__SPFS_ENDPOINT=$SPIRAL__SPFS__URL` and
`SPIRALDB__CAPABILITY_ISSUER=$SPIRAL_AUTH_URL`. The backend needs a ScanDAL server: it runs no
scans of its own.

## Deploy

[deploy/gcp](deploy/gcp/README.md) describes the Cloud Run service, its first setup and the
GitHub Actions release that ships `main`'s newest commit with green CI.

## Operating

The operator commands read `data/backend.env` like the server (`set -a; source data/backend.env`):

- `agent-traces status` prints the table's rows and fold Tasks, and checks that the folded batches
  run from 0 without a gap and that no observation is there twice; it exits non-zero when they
  have a gap or a repeat. It runs as the installation.
- `agent-traces setup --reset` drops the table and its Automations and creates them again, with
  `AGENT_TRACES_SETUP_TOKEN`; the replayer then starts the replay afresh. In production the token
  comes from the current SDK's `spiral login` ([deploy/gcp](deploy/gcp/README.md)).
- A fresh start that keeps the old tables renames them aside first, with the two Vector Indexes,
  in one commit; `setup` then creates empty ones under the same names, and after a deploy the
  replayer starts afresh on them.
- The backend stops its replayer after the current batch on SIGTERM.

## Known gaps

- A session's agent is the least `agent` among its rows and its model the greatest `model`:
  aggregates offer min and max, not the most common value.
- Unlike o11y, tabs do not coordinate session renewal through Web Locks: two tabs renewing at
  once can each redeem the same rotating refresh grant, and the loser signs in again.
- The replayer needs CPU between requests and one instance that stays up: its Cloud Run service
  disables CPU throttling and keeps one instance.
