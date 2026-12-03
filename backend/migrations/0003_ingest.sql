-- Keys that agents' OTLP exporters send, each able to append to one Project's tables. Only a
-- hash of the key is kept; the prefix names it in lists without revealing it.
CREATE TABLE ingest_keys (
    id text PRIMARY KEY,
    project_id text NOT NULL,
    prefix text NOT NULL,
    key_hash bytea NOT NULL UNIQUE,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_used_at timestamptz,
    revoked_at timestamptz
);
CREATE INDEX ingest_keys_project ON ingest_keys (project_id);

-- The next `batch_seq` of each Project's OTLP ingest: one per accepted request.
CREATE TABLE ingest_batches (
    project_id text PRIMARY KEY,
    next_batch bigint NOT NULL DEFAULT 0
);
