# Agent Traces

A live replay of real coding-agent sessions into Spiral, and a browser app that watches them
arrive.

- `replayer/` turns the [SWE-chat](https://huggingface.co/datasets/SALT-NLP/SWE-chat) Claude Code
  and Codex sessions, mapped to an observation schema, into a stream that never stops. It ingests
  each batch into one table, `observations_live`, and a fold Task appends what it ingested.
- `app/` is a browser-only React app on `@spiraldb/sdk` and `@spiraldb/react`. It polls the
  branch head, reads only the rows each fold appended, computes sessions from them with
  aggregate scans, and replays any session.

```
observations_by_arrival ──▶ replayer.py ──ingest──▶ segments ──fold Task, every 60 s──▶ observations_live ──▶ app
session_windows                │
                               └──▶ data/replayer-<project>.json (resume state)
```

## How the replay works

The source is `observations_by_arrival`: SWE-chat's observations in the order they arrived,
with `observed_time` as the arrival time, and `session_windows`, each session's first and last
time. The replayer reads its timed rows in order, pass after pass:

- **Sessions repeat.** Each pass replays every source session again as a new session: every ID
  gets a `~r<pass>` suffix, and `replay_pass` and `source_session_id` name the pass and the
  original session.
- **Times are the replay's.** Sessions start at a steady 5 a minute in their original order. Each
  plays at its original pace for its first 30 minutes, then catches up at up to 120×
  (`--sessions-per-minute`, `--realtime`). Every timestamp is moved onto that schedule, and
  `observed_time` is when the row arrived. Sessions SWE-chat has no timestamps for are skipped.
- **A fresh start opens with history**: the first sessions started `--backfill` (15 minutes) ago.
- **Token counts get typed columns.** SWE-chat keeps them in the `attributes` JSON; the replayer
  copies them into `input_tokens` and `output_tokens` where those are null, so readers can sum
  them.

Every `--interval` (10 s) the rows due by then form one batch. `observations_live` holds the
source's columns plus `replay_pass`, `source_session_id` and the `batch_seq` that ingested the
row. It is sorted by `session_id`, `observed_time`, and keeps a bloom filter on `session_id`.

## Writing through ingest and folds

The replayer does not commit. `Table.ingest(rows)` stores a batch as one numbered segment of the
handle's writer and returns once it is durable: 0.04–0.1 s per batch on a local stack, where
committing similar batches took 1.7–2.9 s. It makes no version, so no read sees the rows yet. An
Automation runs the `spiral.table.fold@1` Task every 60 s (the shortest interval an Automation
takes). A fold appends the segments waiting on `main` as one version, in the table's sort order,
so the table gains one sorted file a minute instead of one small file every 10 s.

That shapes the design in four places.

**One table.** The first version also ingested per-session rollups and a progress row per batch
into two more tables. Both repeated what the observations already say, and three tables folding
independently could disagree for up to a minute. Now the app computes sessions itself (below),
and each batch is a single segment, so a batch is in the table entirely or not at all.

**Rows arrive a fold later.** A batch is visible about a fold interval after it was ingested.
The app measures "working now" and "the last full minute" from the newest folded event rather
than the clock, and its status line says when rows last arrived. Its activity ribbon keeps the
clock, so the fold lag shows as the empty strip at its right edge.

**Row IDs come from the fold.** A row has no ID until a fold appends it, and a fold numbers its
rows in the table's sort order, by session, not in the order they were ingested. Every fold
numbers its rows above all earlier rows, though, so a reader that remembers the last row ID it
read sees every later row exactly once. On each fold, the app reads the new rows' range, and
within it:

- an aggregate scan grouped by `session_id`: event, tool-call and turn counts, token sums,
  first and last times, harness, model, and the repo from `attributes` (`spql.json.get`);
- the AI titles and user prompts, by a filter on `name`, for each session's title;
- the rows of the last half hour, by a filter on `observed_time` that skips older folds' files by
  their statistics, for the minute series and the event feed.

A session page finds its rows by `session_id`. Every fold file spans the whole range of session
IDs, so min/max statistics cannot skip files for one session; the bloom filter can, and the sort
order keeps the session's rows in few zones of each file. The page then reads the session's rows
after the last row ID it saw whenever the live view sees new rows of it.

**Resuming.** The replay's state after a batch (its schedule, the end of the emitted rows, and
where reading resumes) cannot be read back from the observations, and it no longer travels with
them in a commit. The replayer keeps it in `data/replayer-<project>.json`, beside its lock:

1. Before it ingests batch N, it writes the state after N to that file, keeping the state after
   N − 1.
2. On start, it folds the table until a fold finds nothing waiting, so whatever earlier runs
   stored is in the table.
3. It resumes from the state of the newest `batch_seq` in the table: N if the batch was stored,
   N − 1 if the run stopped before it was.

Within one run, an ingest that fails is retried with the same rows on the same handle, and the
writer stores them once. So no batch is skipped or there twice. The cost is a fold Task or two on
every start, and the replayer needs permission to run Tasks. The state ties a replay to the
machine that runs it, as the lock already does: only one replayer may write a project.

**Folding needs a Worker.** Fold Tasks run on the project's Worker pool. Without one, ingested
rows wait, and a start waits in step 2.

## Setup

You need [uv](https://docs.astral.sh/uv/), Node 20 or later, and a Spiral stack with
`Table.ingest` and the `spiral.table.fold@1` Task
([spiraldb/spiraldb#10431](https://github.com/spiraldb/spiraldb/pull/10431)), with a Worker for
the project.

### Configuration

The scripts take the project with `--project` or `AGENT_TRACES_PROJECT`, and the project that
holds the source with `--source-project` or `AGENT_TRACES_SOURCE_PROJECT` (by default the same
one). They talk to the stack that `SPIRAL__SERVER__URL` and `SPIRAL__SPFS__URL` name, or to the
hosted stack the `spiral` CLI is signed in to when those are unset.

No released `spiral-sdk` has `Table.ingest` yet. Until one does, point `SPIRAL_SDK` at the
`lang/python/spiral-sdk` directory of a spiraldb checkout that has it, with libspiral built, and
run the scripts through `./run.sh`, which installs that checkout in place of the released SDK:

```bash
export SPIRAL_SDK=~/Dev/spiraldb/spiraldb/lang/python/spiral-sdk
```

### On a local stack

These steps use the local stack of a spiraldb worktree (`just dev up`). Every step except the
export runs with the stack's environment:

```bash
eval "$(python3 <spiraldb-worktree>/tools/dev/stack.py env)"
export AGENT_TRACES_PROJECT=<project>
```

1. Copy a slice of the source. `export` reads hosted `agent-traces-560644`, so run it in a shell
   without the stack's environment, signed in with `spiral login`; it writes Parquet to `data/`,
   which git ignores. `load` creates `observations_by_arrival` and `session_windows` in the local
   project. 200,000 rows hold 379 sessions, about 76 minutes of replay a pass.

   ```bash
   ./run.sh replayer/copy_source.py export --rows 200000
   ```

   ```bash
   ./run.sh replayer/copy_source.py load
   ```

2. Create `observations_live` and its fold Automation:

   ```bash
   ./run.sh replayer/create_tables.py
   ```

3. Start the replayer, and leave it running:

   ```bash
   replayer/run_replayer.sh
   ```

4. The app reads through a ScanDAL server, which must include
   [spiraldb/spiraldb#10575](https://github.com/spiraldb/spiraldb/pull/10575) (on `develop` since
   2026-11-17): an older one fails a session page's reads about a minute after it opened them, on
   an expired storage grant. A local stack's object store is plain-HTTP `localhost`, which the
   server refuses as a custom endpoint. In a spiraldb worktree, set
   `refuse_custom_endpoints: false` in `apps/spiral-scandal-server/src/main.rs` for a local build
   only, `cargo build -p spiral-scandal-server`, and run it from `apps/spiral-scandal-server`,
   where it serves `http://localhost:4281`:

   ```bash
   SPIRALDB__SPFS_ENDPOINT=$SPIRAL__SPFS__URL SPIRALDB__CAPABILITY_ISSUER=$SPIRAL_AUTH_URL ../../target/debug/scandal
   ```

5. Register the app as an Application and install it for the project. On a local stack the API's
   token audience is its `127.0.0.1` address, and ScanDAL keeps the hosted audience:

   ```bash
   ./run.sh replayer/register_app.py \
     --api-url "http://127.0.0.1:${SPIRAL__SERVER__URL##*:}" --auth-url "$SPIRAL_AUTH_URL" \
     --scandal-url http://localhost:4281 --scandal-audience https://scandal.spiraldb.dev
   ```

   It writes `app/agent-traces-app.json` (ignored by git; `agent-traces-app.example.json` shows its
   shape). The app is served at `--origin`, by default `http://127.0.0.1:3100`, the only origin
   sign-in redirects to.

6. Run the app and open http://127.0.0.1:3100. Signing in shows the stack's consent page for the
   Application.

   ```bash
   cd app && npm install && npm run dev
   ```

### On a hosted stack

Ingest and fold Tasks are not deployed to hosted stacks yet. Once they are, the same steps work
with the hosted defaults: skip `load` and pass `--source-project agent-traces-560644` (or set
`AGENT_TRACES_SOURCE_PROJECT`), skip step 4, and run `register_app.py` without endpoint flags.

## Operating

- `./run.sh replayer/status.py` prints the table's rows and fold Tasks, and checks that the folded
  batches run from 0 without a gap and that no observation is there twice.
- Stop the replayer with SIGTERM; it finishes the current batch. A restart resumes the schedule
  exactly where it stopped, shifted by the time it was stopped.
- `./run.sh replayer/create_tables.py --reset` drops the table, its Automation and the resume
  state, and creates the table again, for a fresh replay.

## Known gaps

- The app's first load aggregates the whole table, and an aggregate keeps at most 100,000
  sessions exactly; it drops the rest. That is fine for a local slice, but a hosted replay passes
  100,000 sessions in about two weeks, and reading every prompt for titles grows with it. A
  long-running deployment should bound the sessions list to a recent window.
- A session's harness is the least `service_name` among its rows, and its model the greatest
  `provided_model_name`: aggregates offer min and max, not the most common value. SWE-chat's
  `unknown` sorts after every harness name, so the app shows a named one when a session has one.
- Nothing compacts the table. Folds keep it to one sorted file a minute, but over hours reads slow
  down until maintenance merges files. A maintenance Automation is not scheduled here.
