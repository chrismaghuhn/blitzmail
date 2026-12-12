-- Bytes downloaded from the IMAP server per day (UTC, YYYY-MM-DD), so that
-- the sync stays below the daily limits providers enforce (Gmail locks IMAP
-- for up to a day past about 2.5 GB). Survives restarts; only today is kept.
CREATE TABLE downloads (
    day TEXT PRIMARY KEY,
    bytes INTEGER NOT NULL
) STRICT;
