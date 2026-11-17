"""Print what the live tables hold on `main`, how their folds have gone, and whether they agree.

Rows show up here only once a fold has appended them, and each table folds on its own schedule.
The check compares the finished batches, those up to the newest folded `replay_progress` row:
once every table has folded them, the three tables agree on their row counts, and no
observation is there twice.
"""

from __future__ import annotations

import argparse
from collections import Counter

import pyarrow.compute as pc

from folds import FOLD
from replayer import last_progress
from settings import ACTIVITY, BRANCH, LIVE, LIVE_TABLES, PROGRESS, add_project_arguments, client


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    add_project_arguments(parser)
    args = parser.parse_args()

    spiral_client = client()
    head = spiral_client.project(args.project).branch(BRANCH)
    for name in LIVE_TABLES:
        table = head.table(name)
        scan = table.scan(columns=["batch_seq"])
        batches = scan.to_table()["batch_seq"]
        newest = pc.max(batches).as_py() if len(batches) else None
        tasks = Counter(
            str(task.status)
            for task in spiral_client.tasks.list_tasks_items(
                args.project, resource_id=table.resource_id, task_spec_name=FOLD.name
            )
        )
        folds = ", ".join(f"{n} {status}" for status, n in sorted(tasks.items())) or "none"
        print(f"{name}: {len(batches):,} rows in {len(scan.splits())} splits, newest batch {newest}; folds: {folds}")

    progress = last_progress(head)
    if progress is None:
        print("no batch has finished")
        return
    finished = progress["batch_seq"]
    progress_rows = head.table(PROGRESS).scan(columns=["batch_seq", "rows"]).to_table()
    live = head.table(LIVE).scan(columns=["batch_seq", "id"]).to_table()
    activity = head.table(ACTIVITY).scan(columns=["batch_seq", "events"]).to_table()
    live = live.filter(pc.less_equal(live["batch_seq"], finished))
    activity = activity.filter(pc.less_equal(activity["batch_seq"], finished))
    expected = pc.sum(progress_rows["rows"]).as_py()
    distinct = pc.count_distinct(progress_rows["batch_seq"]).as_py()
    print(
        f"batches 0-{finished} (pass {progress['replay_pass']}): {progress_rows.num_rows:,} progress rows for "
        f"{distinct:,} batches, {expected:,} rows by {PROGRESS}, "
        f"{live.num_rows:,} in {LIVE} ({live.num_rows - pc.count_distinct(live['id']).as_py():,} repeated IDs), "
        f"{pc.sum(activity['events']).as_py() or 0:,} events in {ACTIVITY}"
    )


if __name__ == "__main__":
    main()
