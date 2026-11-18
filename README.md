# Agent Traces

A live replay of real coding-agent sessions into Spiral, and a web app that watches them arrive
and lets its operators start, stop and pace the replay.

- `backend/` is one Rust service, the `agent-traces` binary: it signs users in with Spiral,
  serves the app's reads with each user's own credential, stores the replayer's settings and
  state in PostgreSQL, and runs the replayer, which turns the
  [SWE-chat](https://huggingface.co/datasets/SALT-NLP/SWE-chat) Claude Code and Codex sessions
  into a stream that never stops. Python scripts beside it prepare a stack: `copy_source.py`
  copies the replay source, `build_replay.py` lays it out in replay order, and `register_app.py`
  registers the Application.
- `app/` is a React app with no Spiral credentials of its own. It calls the backend on its own
  origin.
- `deploy/` holds the container images, the Cloud Run service and its release script, and a
  local PostgreSQL. It mirrors [o11y.spiral.build](https://github.com/spiraldb/o11y.spiral.build).

```
                     one Cloud Run service
 browser ──HTTPS──▶ [ web: nginx :8080 ] ──/api/, /oauth/──▶ [ backend :8081 ] ──▶ PostgreSQL
                                                             │  user's credential: reads, checks
                                                             └─ installation credential: replayer
 observations_replay ──replayer──ingest──▶ segments ──fold Task, per ingest──▶ observations_live
```

## The backend

The backend is a Rust crate on the [Spiral Rust SDK](https://crates.io/crates/spiral-sdk), like
o11y's. It has three commands: `serve` (the default) runs the HTTP server and the replayer, `setup`
creates the live table and its Automations, and `status` checks the folded table.

The users' reads and the operator commands run their Table operations on a ScanDAL server
(`AGENT_TRACES_SCANDAL_URL`). The replayer, which reads and writes every row it ingests, runs its
own ScanDAL in the process: the SDK's `embedded` feature links libspiral, which has SPFS
(`AGENT_TRACES_SPFS_URL`) sign its storage requests and moves the bytes itself.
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
run the same scans in the backend with the user's credential, on one pinned table version each,
and return JSON columns:

- `GET /api/live/rows?after=&version=&since_ms=`: what `observations_live` gained after a row ID,
  unless its version is unchanged: one aggregate per session, the prompt and title rows, and the
  rows of a recent window;
- `GET /api/sessions/{id}/events?after=`: one session's rows, found through the bloom filter, and
  the session's outcome once it has ended;
- `GET /api/insights?since_ms=`: tool calls and failures per tool, Bash commands by kind, prompts
  by intent and pushback, and the most-touched files, for the rows observed since a time. The
  scan reads SWE-chat's JSON fields with `spql.json.get` and counts groups, so only counts leave
  ScanDAL;
- `GET /api/search?q=&since_ms=`: the newest prompts and tool calls whose text contains `q`,
  matched by `spql.str.contains` in the scan.

`/api/live/rows` also returns the outcome of each session that ended: SWE-chat writes a
`session` span when a session ends, with its success score, the user's persona and the agent's
share of the committed lines in `attributes`.

**Controls.** `GET /api/replayer` returns the settings and status: running or stopped, the rate of
starting sessions, how many sessions that keeps replaying at once and how long a replayed session
lasts on average, whether a backend holds the replay, the last batch and the rows ingested in the
last minute. `PUT /api/replayer` changes `running`, and the rate as `activeSessions` (sessions
replaying at once, which the backend divides by the average session length) or
`sessionsPerMinute`. Anyone signed in sees the status; a change needs the user's own
authority over the live table: the user must read `observations_live` and hold `table:write` on
its Project, as Spiral's permission check reports for that user. So that the check reports the
user's real permission, sessions request `tables:write`; the backend uses the token only to read
and check. Changes must come from the app's origin. The Live page starts and stops the replayer
and sets how many sessions replay at once with a slider.

**The replayer** runs as a background task of the backend, as the Application's installation:
it signs in with the Application's private key and never uses a user's token. It needs
`tables:write` to ingest and `compute:read` and `compute:run` to find and run fold Tasks. Every
interval it reads its settings: stopped, it ingests nothing; started again, it resumes with its
lanes shifted by the stop; a new number of sessions applies to the sessions that start from then.

Only one replayer may run per project, across instances and across the old and new revisions
during a deploy: each replayer ingests through a writer of its own, so two would store every
batch twice. The replayer holds a PostgreSQL session advisory lock; a second backend serves
requests while its replayer waits for the lock, and takes over when the first stops.

## How the replay works

The source is `observations_by_arrival`: SWE-chat's observations in the order they arrived, with
`observed_time` as the arrival time. `build_replay.py` lays it out as `observations_replay`, the
replay as one lane plays it:

- **Sessions start a spacing apart,** in their original order, and each plays at its original pace,
  except that a pause between two of its events lasts at most a minute: half the gaps are under a
  second, while the few over a minute, when the user was away, held about 92% of the time sessions
  lasted. A replayed session lasts 27.5 minutes on average on the local sample and 40.5 on the
  hosted source; the spacing keeps 25 of them going at once. Rows without a time are left out.
- **Rows are stored in replay order,** every timestamp holding when the lane reaches it, from the
  Unix epoch on, and `replay_session_start` when the row's session starts.

The replayer plays that table in lanes, each at its own point of it, starting over at its end. The
rows the lanes reach in a stretch of time are one range of row IDs per lane, so a read takes a
contiguous range per lane with one scan; reading each row where the original order put it took
about a millisecond a row. A read costs a storage round trip per lane however few rows it takes,
so it reaches a minute past the batch, up to 50,000 rows, and the next batches take their rows
from it. The number of lanes follows the sessions asked for, 25 a lane. Lane `j`
starts at a fraction `j` × 0.618… of the table, wrapped, so any number of lanes is spread evenly
over it. A lane that a lower number leaves out starts no sessions, and plays those it started for
at most an hour more (84% of sessions last less in all), so the reads soon shrink too.

- **Sessions repeat.** Each loop of each lane replays every source session as a new session: every
  ID gets a `~l<lane>r<loop>` suffix, and `replay_pass` and `source_session_id` name the loop and
  the original session. Every timestamp moves by when the lane reached the table's start, and
  `observed_time` is when the row arrived.
- **A fresh start opens with history**: the first sessions started 15 minutes ago
  (`AGENT_TRACES_BACKFILL`).
- **Subagents become sessions.** Claude Code logs a subagent's messages into its parent's
  transcript, and SWE-chat keeps them as the parent's `progress` rows of type `agent_progress`.
  The replayer writes each of them as a row of the subagent's own session, `<parent>:<call>`,
  where `<call>` is the `Task` call that started it. `parent_session_id` names the parent and
  `scope_name` the subagent's type (`Explore`, `Plan`, ...). The prompt becomes a `user_prompt`
  row titled with the call's description, and tool calls and their results become `TOOL` and
  `tool_result` rows paired by `correlation_id`. The app lists subagents under their parents,
  draws their runs under the parent's ribbon lane and opens their steps under the `Task` call.
- **JSON values get plain columns.** SWE-chat keeps token counts, the repo, the user's prompt and
  the AI title in JSON text. The replayer copies the counts into `input_tokens` and
  `output_tokens` where those are null, and the others into `repo_id`, `prompt_text` and
  `ai_title`, so readers sum, filter and list plain columns. The JSON columns stay as they were.

Every 10 s the rows due by then form one batch, of at most `AGENT_TRACES_MAX_BATCH_ROWS` rows
(20,000) and 100 MiB; a replay that has fallen behind takes batch after batch until it is
caught up, and logs how far behind it is. `observations_live` holds the source's columns plus
`replay_pass`, `source_session_id`, the `batch_seq` that ingested the row, `repo_id`,
`prompt_text` and `ai_title`. It is sorted by `session_id`, `observed_time`, and keeps a bloom
filter on `session_id`.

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

**Resuming.** The replay's state after a batch (when its lanes started, how many ran from when,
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

## Run it on a local stack

You need Rust (`rust-toolchain.toml` pins the version), [uv](https://docs.astral.sh/uv/), Node 20
or later, Docker, and the local stack of a spiraldb worktree (`just dev up`) with a Worker for the
project. The backend uses the Rust `spiral-sdk` 0.1.19, which has `Table::ingest` and reads that
outlive a storage grant; the scripts use the Python `spiral-sdk` 0.16.67 or later.

1. Copy a slice of the source. `export` reads hosted `agent-traces-560644`, so run it in a shell
   without the stack's environment, signed in with `spiral login`; it writes Parquet to `data/`,
   which git ignores. The other steps run with the stack's environment:

   ```bash
   uv run backend/copy_source.py export --rows 200000
   ```

   ```bash
   eval "$(python3 <spiraldb-worktree>/tools/dev/stack.py env)"
   export AGENT_TRACES_PROJECT=<project>
   uv run backend/copy_source.py load
   ```

   Then lay it out in replay order, sorting on disk with DuckDB, and load that:

   ```bash
   uv run backend/build_replay.py build
   uv run backend/build_replay.py load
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

3. Build the backend, then create `observations_live` and its fold and maintenance Automations.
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
- The backend stops its replayer after the current batch on SIGTERM.

## Known gaps

- The app's first load aggregates the whole table: 560 sessions from 220,000 rows in 4 files took
  0.4–0.7 s on a local stack, but an aggregate keeps at most 100,000 sessions exactly, which a
  hosted replay passes in about two weeks. A long-running deployment should bound the sessions
  list to a recent window.
- A session's harness is the least `service_name` among its rows and its model the greatest
  `provided_model_name`: aggregates offer min and max, not the most common value.
- Unlike o11y, tabs do not coordinate session renewal through Web Locks: two tabs renewing at
  once can each redeem the same rotating refresh grant, and the loser signs in again.
- The replayer needs CPU between requests and one instance that stays up (the Cloud Run service
  disables CPU throttling and keeps one minimum instance).
