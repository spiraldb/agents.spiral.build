"""Print what `observations_live` holds on `main`, how its folds have gone, and whether it is whole.

Rows show up here only once a fold has appended them. Each batch is one segment, so the folded
batches run from 0 without a gap, and no observation is there twice.
"""

from __future__ import annotations

import argparse
from collections import Counter

import pyarrow.compute as pc

from automations import FOLD
from settings import BRANCH, LIVE, add_project_arguments, client


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    add_project_arguments(parser)
    args = parser.parse_args()

    spiral_client = client()
    table = spiral_client.project(args.project).branch(BRANCH).table(LIVE)
    scan = table.scan(columns=["batch_seq", "id"])
    rows = scan.to_table()
    tasks = Counter(
        str(task.status)
        for task in spiral_client.tasks.list_tasks_items(
            args.project, resource_id=table.resource_id, task_spec_name=FOLD.name
        )
    )
    folds = ", ".join(f"{n} {status}" for status, n in sorted(tasks.items())) or "none"
    print(f"{LIVE}: {rows.num_rows:,} rows in {len(scan.splits())} splits; folds: {folds}")
    if not rows.num_rows:
        return
    newest = pc.max(rows["batch_seq"]).as_py()
    batches = pc.count_distinct(rows["batch_seq"]).as_py()
    repeated = rows.num_rows - pc.count_distinct(rows["id"]).as_py()
    print(f"batches 0-{newest}: {batches:,} present, {newest + 1 - batches:,} missing; {repeated:,} repeated IDs")


if __name__ == "__main__":
    main()
