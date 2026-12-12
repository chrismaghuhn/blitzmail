-- Stars, and an outbox that sends flags as they are.

-- Starred mail: IMAP \Flagged, which Gmail shows as a star.
ALTER TABLE mails ADD COLUMN flagged INTEGER NOT NULL DEFAULT 0 CHECK (flagged IN (0, 1));

-- The outbox gets "flags" instead of "seen": it brings \Seen and \Flagged on
-- the server in line with the mail's local state, whatever happened locally
-- in between (read, unread, starred, undone). "move" still moves the mail to
-- the mailbox of its local folder. SQLite can't change a CHECK constraint,
-- hence the new table.
CREATE TABLE pending_changes_new (
    id      INTEGER PRIMARY KEY,
    mail_id INTEGER NOT NULL REFERENCES mails (id) ON DELETE CASCADE,
    change  TEXT    NOT NULL CHECK (change IN ('flags', 'move'))
) STRICT;
INSERT INTO pending_changes_new (id, mail_id, change)
    SELECT id, mail_id, CASE change WHEN 'seen' THEN 'flags' ELSE change END
    FROM pending_changes;
DROP TABLE pending_changes;
ALTER TABLE pending_changes_new RENAME TO pending_changes;
