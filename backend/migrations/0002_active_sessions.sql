-- The replayer's setting is how many sessions play at once, not how many start a minute.

ALTER TABLE replayer_settings
    ADD COLUMN active_sessions integer NOT NULL DEFAULT 100
        CHECK (active_sessions >= 1 AND active_sessions <= 100000);

-- The sessions the rate kept playing at once, at the 40.5 minutes a session of the replay before
-- the pool lasted on average.
UPDATE replayer_settings
SET active_sessions = least(100000, greatest(1, round(sessions_per_minute * 40.5)));

ALTER TABLE replayer_settings DROP COLUMN sessions_per_minute;
