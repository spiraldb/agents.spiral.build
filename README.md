# Agent Traces

A live replay of real coding-agent sessions into Spiral, and a browser app that watches them
arrive.

- `replayer/` turns the [SWE-chat](https://huggingface.co/datasets/SALT-NLP/SWE-chat) Claude Code
  and Codex sessions, mapped to an observation schema, into a stream that never stops. It ingests
  each batch into three tables, and fold Tasks append what it ingested.
- `app/` is a browser-only React app on `@spiraldb/sdk` and `@spiraldb/react`. It polls the
  branch head, reads only the rows each fold appended, and replays any session.

```
observations_by_arrival ──▶ replayer.py ──ingest──▶ segments ──fold Task, every 60 s──▶ observations_live
session_windows                                                                         session_activity_live
                                                                                        replay_progress ──▶ app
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

Every `--interval` (10 s) the rows due by then form one batch, which goes to three tables:

| Table | Rows |
| --- | --- |
| `observations_live` | the batch's observations: the source's columns, `replay_pass`, `source_session_id` and `batch_seq`; sorted by `session_id`, `observed_time` |
| `session_activity_live` | one rollup per session in the batch: counts, tokens, model, harness, title, first prompt |
| `replay_progress` | one row per batch: its size, where the replay is in the source, and the state a restart resumes from |

## Writing through ingest and folds

The replayer does not commit. `Table.ingest(rows)` stores the rows as one numbered segment of the
handle's writer and returns once they are durable: 0.06–0.1 s per batch on a local stack, where
committing similar batches took 1.7–2.9 s. It makes no version, so no read sees the rows yet.
Each table has an Automation that runs the `spiral.table.fold@1` Task every 60 s (the shortest
interval an Automation takes). A fold appends the segments waiting on `main` as one version, in
the table's sort order, so a table gains one sorted file a minute instead of one small file every
10 s.

That changes the design in four places.

**Rows arrive a fold later, table by table.** A batch is visible about a fold interval after it
was ingested, and the three tables fold independently, so for up to a minute a batch can be in
`observations_live` but not yet in `session_activity_live`, or the other way round. The app
measures "working now" and "the last full minute" from the newest folded event rather than the
clock, and its status line says when rows last arrived. Its activity ribbon keeps the clock, so
the fold lag shows as the empty strip at its right edge.

**Row IDs come from the fold.** Before, the replayer committed each batch itself, knew the row
IDs it wrote, and recorded each session's row-ID range in `session_activity_live`, so the app
read a session by range. Now a row has no ID until a fold appends it, and a fold numbers its rows
in the table's sort order, by session, not in the order they were ingested. What still holds is
that every fold numbers its rows above all earlier rows, so a reader that remembers the last row
ID it read sees every later row exactly once. The app therefore:

- reads a session by `session_id` alone, which the sort order makes cheap: each file's statistics
  rule out the files and zones without it;
- follows a session by reading its rows after the last row ID it saw, whenever the live view
  sees new rows of that session;
- fills its 15-minute event window with a filter on `observed_time`, which skips older folds'
  files by their statistics, and orders events by time rather than row ID.

`session_activity_live` lost `first_row_id` and `last_row_id`, and `replay_progress` lost
`live_first_row_id` and `live_last_row_id`; `committed_at` became `ingested_at`.

**Resuming cannot rely on one commit.** The batch, its rollups and its resume state used to land
in one commit, so the newest progress row was always consistent with the other tables. With
ingest, each table's segments are durable separately and invisible until folded, and a new process
cannot see the segments an earlier one left waiting. The replayer resumes like this:

1. Each batch ingests its observations and rollups first, and its progress row only after both
   are stored. A batch is finished once its progress row is stored.
2. On start, it folds every table until a fold finds nothing waiting, so whatever earlier runs
   stored is in the tables.
3. It resumes after the newest folded progress row, and deletes rows with a later `batch_seq`
   from `observations_live` and `session_activity_live`: those of a batch that stopped between
   its first segment and its progress row.

Within one run, an ingest that fails is retried with the same rows on the same handle, and the
writer stores them once. So no batch is skipped, half there or there twice. The cost is a few fold
Tasks on every start (seconds on a local stack), and the replayer needs permission to run Tasks.
Only one replayer may write a project: it holds `data/replayer-<project>.lock`, which guards one
machine only.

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

2. Create the live tables and their fold Automations:

   ```bash
   ./run.sh replayer/create_tables.py
   ```

3. Start the replayer, and leave it running:

   ```bash
   replayer/run_replayer.sh
   ```

4. The app reads through a ScanDAL server. A local stack's object store is plain-HTTP
   `localhost`, which the server refuses as a custom endpoint. In the spiraldb worktree, set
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

- `./run.sh replayer/status.py` prints each table's rows and fold Tasks, and checks that the
  finished batches agree across the three tables with no observation twice.
- Stop the replayer with SIGTERM to its Python process; it finishes the current batch. A restart
  resumes the schedule exactly where it stopped, shifted by the time it was stopped.
- `./run.sh replayer/create_tables.py --reset` drops the live tables and their Automations and
  creates them again, for a fresh replay.

## Known gaps

- Nothing compacts the live tables. Folds keep them to one sorted file a minute per table, but
  over hours reads slow down until maintenance merges them. A maintenance Automation is not
  scheduled here.
- A long-lived SDK Table handle's reads fail once its storage grant expires, about 70 s on a local
  stack ([spiraldb/spiraldb#10575](https://github.com/spiraldb/spiraldb/pull/10575)). The replayer
  opens the source again for every chunk it reads, and keeps long-lived handles only for
  ingesting.
