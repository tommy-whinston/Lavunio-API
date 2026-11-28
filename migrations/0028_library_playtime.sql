-- The old schema allowed more than one install row per user/mode.
-- Keep the newest row before adding the key used by the sync upsert.
DELETE FROM installs a
USING installs b
WHERE a.ctid < b.ctid
  AND a.user_id = b.user_id
  AND a.mode_id = b.mode_id;

CREATE UNIQUE INDEX IF NOT EXISTS installs_user_mode_idx
    ON installs (user_id, mode_id);

CREATE TABLE IF NOT EXISTS play_sessions (
    id UUID PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    mode_id UUID NOT NULL REFERENCES modes(id) ON DELETE CASCADE,
    session_id UUID NOT NULL,
    seconds BIGINT NOT NULL CHECK (seconds > 0),
    started_at TIMESTAMPTZ,
    ended_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (user_id, session_id)
);

CREATE INDEX IF NOT EXISTS play_sessions_user_mode_idx
    ON play_sessions (user_id, mode_id, ended_at DESC);
