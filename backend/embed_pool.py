"""Embed the replay pool for similarity search: a vector for each user prompt and each session.

    embed_pool.py export [--source-project ID]          # the texts, from the pool to data/embeddings/
    embed_pool.py embed [--limit N]                      # their Vertex AI embeddings, beside them
    embed_pool.py load --project ID [--replace]          # the two tables and their Vector Indexes
    embed_pool.py search --project ID TEXT               # the prompts nearest TEXT, to check the index

The pool never changes, so its vectors are made once. They are keyed by the pool session's own ID,
which the live tables keep as `source_session_id`, and a prompt also by its `session_seq`, so a
match leads to every replay of its session. `prompt_embeddings` holds what users asked, one row a
prompt; `session_embeddings` holds one document a session: its AI title, its first prompt and
SWE-chat's intent and outcome. Harness context and utility commands are not embedded, as the app
does not count them as prompts.

`embed` calls Vertex AI's `gemini-embedding-001` with the operator's `gcloud` credentials, in the
Google Cloud project the app runs in. It embeds each distinct text once, keeps what it embedded in
`data/embeddings/cache.parquet` so a run that stops resumes where it stopped, and stores the
vectors L2-normalized. The texts hold real traces: they stay in `data/`, which git ignores.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import subprocess
import time
import urllib.error
import urllib.request
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pyarrow as pa
import pyarrow.parquet as pq
import spiral

from copy_source import append
from settings import BRANCH, add_project_arguments, client, log, root_names
from slices import slices

POOL = "observations_pool"
PROMPTS = "prompt_embeddings"
SESSIONS = "session_embeddings"
INDEXES = {PROMPTS: "prompt_search", SESSIONS: "session_search"}
DATA = Path(__file__).resolve().parents[1] / "data" / "embeddings"

MODEL = "gemini-embedding-001"
DIMENSIONS = 1024
# The model reads 2,048 tokens of a text; longer texts are cut here, and Vertex cuts what remains.
MAX_CHARS = 8_000
# A request's texts: Vertex limits how many and how long they are together.
BATCH_TEXTS, BATCH_CHARS = 64, 40_000
CONCURRENT_REQUESTS = 6
REQUEST_ATTEMPTS = 8
PUBLISH_ATTEMPTS = 20
# `slices` counts a vector as one value, but a segment holds 2^24 floats: 16 MiB keeps a slice of
# 1,024-float vectors near 4,000 rows, well inside both of its limits.
SLICE_BYTES = 16 * 1024 * 1024

# Prompts the app does not count as the user's own words (backend/src/rollup.rs, `is_boilerplate`).
INJECTED_TAGS = {"recommended_plugins", "environment_context", "instructions", "user_instructions", "system-reminder"}
UTILITY_COMMANDS = {
    "/model",
    "/clear",
    "/compact",
    "/config",
    "/cost",
    "/help",
    "/login",
    "/logout",
    "/status",
    "/resume",
    "/exit",
}
OPENINGS = ("# agents.md", "# claude.md", "caveat: the messages below")


# ---------- export ----------


def is_boilerplate(prompt: str) -> bool:
    """Whether `prompt` is harness context or a bare utility command, as the app reads it."""
    lower = prompt.lstrip().lower()
    if lower.startswith("<"):
        rest = lower[1:]
        tag = ""
        for ch in rest:
            if not (ch.isascii() and (ch.isalnum() or ch in "_-")):
                break
            tag += ch
        injected = tag in INJECTED_TAGS or (tag.startswith("local-command-") and len(tag) > len("local-command-"))
        if injected and rest[len(tag) :].startswith(">"):
            return True
    if lower.startswith(OPENINGS):
        return True
    command = tagged(prompt, "command-name")
    if command is None:
        return False
    args = tagged(prompt, "command-args") or ""
    return not args.strip() and command.strip() in UTILITY_COMMANDS


def tagged(text: str, tag: str) -> str | None:
    start = text.find(f"<{tag}>")
    if start < 0:
        return None
    start += len(tag) + 2
    end = text.find(f"</{tag}>", start)
    return text[start:end] if end >= 0 else None


def json_object(text: str | None) -> dict:
    try:
        value = json.loads(text) if text else None
    except ValueError:
        return {}
    return value if isinstance(value, dict) else {}


def nonblank(value: object) -> str | None:
    return value if isinstance(value, str) and value.strip() else None


def export(source_project: str) -> None:
    """Write the prompts and the session documents to embed."""
    pool = client().project(source_project).branch(BRANCH).table(POOL)

    def named(name: str) -> spiral.Expression:
        return spiral.eq(spiral.column("name"), spiral.literal(name))

    prompts = pool.scan(["session_id", "session_seq", "pool_session", "input"], filter=named("user_prompt")).to_table()
    titles = pool.scan(["session_id", "session_seq", "output"], filter=named("ai_title")).to_table()
    spans = pool.scan(
        ["session_id", "pool_session", "attributes"],
        filter=spiral.and_(spiral.eq(spiral.column("type"), spiral.literal("SPAN")), named("session")),
    ).to_table()
    log(f"read {prompts.num_rows:,} prompts, {titles.num_rows:,} titles and {spans.num_rows:,} sessions")

    rows = []
    first: dict[str, tuple[int, str]] = {}
    for session, seq, pool_session, payload in zip(
        *(prompts[c].to_pylist() for c in prompts.column_names), strict=True
    ):
        text = nonblank(json_object(payload).get("content"))
        if text is None or is_boilerplate(text):
            continue
        rows.append(
            {"source_session_id": session, "session_seq": seq, "pool_session": pool_session, "text": text[:MAX_CHARS]}
        )
        if session not in first or seq < first[session][0]:
            first[session] = (seq, text)

    latest_title: dict[str, tuple[int, str]] = {}
    for session, seq, payload in zip(*(titles[c].to_pylist() for c in titles.column_names), strict=True):
        title = nonblank(json_object(json_object(payload).get("content")).get("aiTitle"))
        if title and (session not in latest_title or seq > latest_title[session][0]):
            latest_title[session] = (seq, title)

    sessions = []
    for session, pool_session, attributes in zip(*(spans[c].to_pylist() for c in spans.column_names), strict=True):
        found = json_object(attributes)
        parts = [
            latest_title.get(session, (0, None))[1],
            first.get(session, (0, None))[1],
            (f"Intent: {intent}" if (intent := nonblank(found.get("summary_intent"))) else None),
            (f"Outcome: {outcome}" if (outcome := nonblank(found.get("summary_outcome"))) else None),
        ]
        document = "\n\n".join(part.strip() for part in parts if part)
        if document:
            sessions.append(
                {
                    "source_session_id": session,
                    "pool_session": pool_session,
                    "title": latest_title.get(session, (0, None))[1],
                    "text": document[:MAX_CHARS],
                }
            )

    DATA.mkdir(parents=True, exist_ok=True)
    pq.write_table(pa.Table.from_pylist(rows), DATA / "prompts.parquet")
    pq.write_table(pa.Table.from_pylist(sessions), DATA / "sessions.parquet")
    chars = sum(len(r["text"]) for r in rows) + sum(len(s["text"]) for s in sessions)
    log(f"wrote {len(rows):,} prompts and {len(sessions):,} session documents, {chars:,} characters, to {DATA}")


# ---------- embed ----------


class Vertex:
    """Vertex AI embeddings with the operator's gcloud credentials, refreshed before they expire."""

    def __init__(self, project: str, region: str) -> None:
        self.url = (
            f"https://{region}-aiplatform.googleapis.com/v1/projects/{project}/locations/{region}"
            f"/publishers/google/models/{MODEL}:predict"
        )
        self.token, self.token_at = "", 0.0

    def bearer(self) -> str:
        if time.monotonic() - self.token_at > 30 * 60:
            self.token = subprocess.run(
                ["gcloud", "auth", "print-access-token"], check=True, capture_output=True, text=True
            ).stdout.strip()
            self.token_at = time.monotonic()
        return self.token

    def embed(self, texts: list[str], task: str) -> list[list[float]]:
        body = json.dumps(
            {
                "instances": [{"content": t, "task_type": task} for t in texts],
                "parameters": {"outputDimensionality": DIMENSIONS, "autoTruncate": True},
            }
        ).encode()
        for attempt in range(1, REQUEST_ATTEMPTS + 1):
            request = urllib.request.Request(
                self.url,
                data=body,
                method="POST",
                headers={"Authorization": f"Bearer {self.bearer()}", "Content-Type": "application/json"},
            )
            try:
                with urllib.request.urlopen(request, timeout=120) as response:
                    predictions = json.load(response)["predictions"]
                return [normalized(p["embeddings"]["values"]) for p in predictions]
            except urllib.error.HTTPError as error:
                retryable = error.code in (429, 500, 502, 503, 504)
                if not retryable or attempt == REQUEST_ATTEMPTS:
                    raise RuntimeError(f"Vertex AI answered {error.code}: {error.read()[:300]!r}") from error
            except (urllib.error.URLError, TimeoutError):
                if attempt == REQUEST_ATTEMPTS:
                    raise
            time.sleep(min(60.0, 2.0**attempt))
        raise AssertionError("unreachable")


def normalized(values: list[float]) -> list[float]:
    norm = math.sqrt(sum(v * v for v in values)) or 1.0
    return [v / norm for v in values]


def key(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()


def batches(texts: list[str]) -> Iterator[list[str]]:
    batch: list[str] = []
    chars = 0
    for text in texts:
        if batch and (len(batch) == BATCH_TEXTS or chars + len(text) > BATCH_CHARS):
            yield batch
            batch, chars = [], 0
        batch.append(text)
        chars += len(text)
    if batch:
        yield batch


def embed(limit: int | None, project: str, region: str) -> None:
    """Embed every distinct text of the export once, and write each file's rows with their vectors."""
    vertex = Vertex(project, region)
    cache_path = DATA / "cache.parquet"
    cache: dict[str, list[float]] = {}
    if cache_path.exists():
        cached = pq.read_table(cache_path)
        cache = dict(zip(cached["key"].to_pylist(), cached["embedding"].to_pylist(), strict=True))
        log(f"{len(cache):,} texts already embedded")

    def save() -> None:
        pq.write_table(
            pa.table({"key": list(cache), "embedding": pa.array(list(cache.values()), vector_type())}), cache_path
        )

    for name in ("prompts", "sessions"):
        rows = pq.read_table(DATA / f"{name}.parquet")
        if limit is not None:
            rows = rows.slice(0, limit)
        texts = list(dict.fromkeys(t for t in rows["text"].to_pylist() if key(t) not in cache))
        log(f"{name}: {rows.num_rows:,} rows, {len(texts):,} distinct texts to embed")
        done = 0
        work = list(batches(texts))
        with ThreadPoolExecutor(CONCURRENT_REQUESTS) as pool:
            embedded = pool.map(lambda batch: vertex.embed(batch, "RETRIEVAL_DOCUMENT"), work)
            for batch, vectors in zip(work, embedded, strict=True):
                cache.update((key(t), v) for t, v in zip(batch, vectors, strict=True))
                done += len(batch)
                if done % 2_000 < len(batch) or done == len(texts):
                    log(f"  {done:,} / {len(texts):,}")
                    save()
        embedding = pa.array([cache[key(t)] for t in rows["text"].to_pylist()], vector_type())
        pq.write_table(rows.append_column("embedding", embedding), DATA / f"{name}_embedded.parquet")
    save()


def vector_type() -> pa.DataType:
    return pa.list_(pa.float32(), DIMENSIONS)


# ---------- load ----------


def publish(project: spiral.Project, message: str, change) -> spiral.BranchHead:
    """Publish `change(commit, head)` to the branch, starting again from its head when folds moved it."""
    for attempt in range(1, PUBLISH_ATTEMPTS + 1):
        head = project.branch(BRANCH)
        commit = head.commit(message)
        change(commit, head)
        try:
            return commit.publish()
        except spiral.BranchMoved:
            if attempt == PUBLISH_ATTEMPTS:
                raise
            log(f"  {BRANCH} moved; publishing again ({attempt}/{PUBLISH_ATTEMPTS})")
    raise AssertionError("unreachable")


def load(project_id: str, replace: bool) -> None:
    """Create both tables in `project_id`, their Vector Indexes over `embedding`, and build them."""
    spiral_client = client()
    project = spiral_client.project(project_id)
    existing = set(root_names(spiral_client, project_id, project.branch(BRANCH).commit_id))
    # A commit can drop a table but not a Vector Index, and an index over a dropped table is lost.
    if indexed := existing & set(INDEXES.values()):
        raise SystemExit(f"{project_id} already has {', '.join(sorted(indexed))}; delete them in Studio first")
    if (present := existing & {PROMPTS, SESSIONS}) and not replace:
        raise SystemExit(f"{project_id} already has {', '.join(sorted(present))}; pass --replace to rebuild")

    written = {}
    for table, name in ((PROMPTS, "prompts"), (SESSIONS, "sessions")):
        rows = pq.read_table(DATA / f"{name}_embedded.parquet")
        writer = project.table_writer(rows.schema)
        for part in slices(rows, max_bytes=SLICE_BYTES):
            append(writer, part)
        written[table] = writer.finish()
        log(f"wrote {table}: {rows.num_rows:,} rows")

    def tables(commit, head) -> None:
        for table, version in written.items():
            if table in existing:
                commit.drop_table(head.table(table))
            commit.create_table(table, version)

    log(f"published the tables in commit {publish(project, 'Load the embedding tables', tables).commit_id}")

    def indexes(commit, head) -> None:
        for table, index in INDEXES.items():
            commit.create_vector_index(index, project.create_vector_index(head.table(table), "embedding"))

    log(f"published the Vector Indexes in commit {publish(project, 'Index the embeddings', indexes).commit_id}")

    for index in INDEXES.values():
        task = project.branch(BRANCH).vector_index(index).refresh(mode="full")
        if task is None:
            log(f"a build of {index} is already waiting")
            continue
        log(f"building {index}…")
        log(f"built {index}: version {task.wait().versions[0].version_id}")


# ---------- search ----------


def search(project_id: str, text: str, limit: int, gcp_project: str, region: str) -> None:
    """Print the prompts nearest `text`, to check the prompt index."""
    query = Vertex(gcp_project, region).embed([text[:MAX_CHARS]], "RETRIEVAL_QUERY")[0]
    index = client().project(project_id).branch(BRANCH).vector_index(INDEXES[PROMPTS])
    results = index.search(query, limit=limit)
    page = results.page(0, len(results), columns=["source_session_id", "session_seq", "text"])
    for row in page.to_pylist():
        snippet = " ".join(row["text"].split())[:140]
        print(f"{row['source_session_id'][:8]} #{row['session_seq']:<5} {snippet}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    exporting = commands.add_parser("export", help="write the texts to embed")
    exporting.add_argument(
        "--source-project", default=os.environ.get("AGENT_TRACES_SOURCE_PROJECT", "agent-traces-560644")
    )
    for name, help_text in (("embed", "embed the exported texts"), ("search", "search the prompt index")):
        command = commands.add_parser(name, help=help_text)
        command.add_argument("--gcp-project", default=os.environ.get("GCP_PROJECT", "spiral-agent-traces"))
        command.add_argument("--region", default=os.environ.get("GCP_REGION", "us-east4"))
    commands.choices["embed"].add_argument("--limit", type=int, help="embed only the first N rows of each file")
    loading = commands.add_parser("load", help="create the tables and their Vector Indexes")
    add_project_arguments(loading)
    loading.add_argument("--replace", action="store_true", help="drop and recreate tables and indexes that exist")
    searching = commands.choices["search"]
    add_project_arguments(searching)
    searching.add_argument("text")
    searching.add_argument("--limit", type=int, default=10)
    args = parser.parse_args()

    if args.command == "export":
        export(args.source_project)
    elif args.command == "embed":
        embed(args.limit, args.gcp_project, args.region)
    elif args.command == "load":
        load(args.project, args.replace)
    elif args.command == "search":
        search(args.project, args.text, args.limit, args.gcp_project, args.region)


if __name__ == "__main__":
    main()
