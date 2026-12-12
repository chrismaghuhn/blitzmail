-- Messages on their way out: each waits a few seconds first (undo send),
-- some until a chosen time (send later); ones that found no connection
-- wait for the next try. The draft is stored as JSON.
CREATE TABLE outbox (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    kind     TEXT    NOT NULL,
    draft    TEXT    NOT NULL,
    -- Unix time in seconds.
    send_at  INTEGER NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    -- Why the last try failed.
    error    TEXT,
    state    TEXT    NOT NULL CHECK (state IN ('waiting', 'sending', 'failed'))
) STRICT;

-- Messages being written, saved as they change.
CREATE TABLE drafts (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    kind    TEXT    NOT NULL,
    draft   TEXT    NOT NULL,
    -- Unix time in seconds.
    updated INTEGER NOT NULL
) STRICT;
