-- The replayer's settings, its resume state and which backend holds the replay.

CREATE TABLE replayer_settings (
    project_id          text PRIMARY KEY,
    running             boolean NOT NULL DEFAULT false,
    sessions_per_minute double precision NOT NULL DEFAULT 5
        CHECK (sessions_per_minute > 0 AND sessions_per_minute <= 600),
    realtime_minutes    double precision NOT NULL DEFAULT 30
        CHECK (realtime_minutes >= 0 AND realtime_minutes <= 1440),
    revision            bigint NOT NULL DEFAULT 0,
    updated_at          timestamptz NOT NULL DEFAULT now(),
    updated_by          text
);

-- One row per batch: the replay's state after it, written before the batch is ingested.
CREATE TABLE replayer_batches (
    project_id  text NOT NULL,
    batch_seq   bigint NOT NULL,
    state       jsonb NOT NULL,
    rows        integer NOT NULL,
    taken_at    timestamptz NOT NULL,
    ingested_at timestamptz,
    PRIMARY KEY (project_id, batch_seq)
);

CREATE TABLE replayer_holders (
    project_id   text PRIMARY KEY,
    holder       text NOT NULL,
    revision     text,
    heartbeat_at timestamptz NOT NULL
);
