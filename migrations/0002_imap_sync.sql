-- IMAP sync: where each cached mail lives on the server, which server mailbox
-- backs each folder, and the changes made here that still have to reach the
-- server.

-- Server location of a mail. Demo mail has neither; a mail that was just moved
-- has its new mailbox but no uid until the next sync of that mailbox finds it
-- again by Message-ID.
ALTER TABLE mails ADD COLUMN mailbox TEXT;
ALTER TABLE mails ADD COLUMN uid INTEGER;
ALTER TABLE mails ADD COLUMN message_id TEXT;

CREATE UNIQUE INDEX mails_by_server_location ON mails (mailbox, uid) WHERE uid IS NOT NULL;
CREATE INDEX mails_by_message_id ON mails (message_id) WHERE message_id IS NOT NULL;

-- The server mailbox behind each folder, and its UIDVALIDITY: when that
-- changes, every cached uid of the mailbox is void.
CREATE TABLE mailboxes (
    folder       TEXT    PRIMARY KEY CHECK (folder IN ('inbox', 'sent', 'archive', 'trash')),
    name         TEXT    NOT NULL,
    uid_validity INTEGER NOT NULL
) STRICT;

-- Changes made in BlitzMail, in order, until the server has them. A move goes
-- to the mail's current folder; "seen" sets \Seen where the mail lives.
CREATE TABLE pending_changes (
    id      INTEGER PRIMARY KEY,
    mail_id INTEGER NOT NULL REFERENCES mails (id) ON DELETE CASCADE,
    change  TEXT    NOT NULL CHECK (change IN ('seen', 'move'))
) STRICT;
