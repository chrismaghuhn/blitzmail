-- Attachments: what a mail carries besides its text, as the server describes
-- it (BODYSTRUCTURE). The content stays on the server until it is opened or
-- saved.
CREATE TABLE attachments (
    id           INTEGER PRIMARY KEY,
    mail_id      INTEGER NOT NULL REFERENCES mails (id) ON DELETE CASCADE,
    -- IMAP part number ("2", "1.3"); NULL while the mail exists only here
    -- (sent a moment ago, not found on the server yet).
    section      TEXT,
    name         TEXT    NOT NULL,
    content_type TEXT    NOT NULL,
    -- As sent: base64 makes that about a third more than the file.
    size         INTEGER NOT NULL,
    encoding     TEXT    NOT NULL,
    -- What HTML refers to with cid: (embedded images).
    content_id   TEXT,
    -- Part of the text (an embedded image) rather than attached to it.
    embedded     INTEGER NOT NULL CHECK (embedded IN (0, 1))
) STRICT;

CREATE INDEX attachments_by_mail ON attachments (mail_id);

-- Whether a mail has attachments (embedded images aside), for the list and
-- has:attachment; and whether its structure is known at all. Mail cached
-- before this has it fetched later, without the content.
ALTER TABLE mails ADD COLUMN has_attachments INTEGER NOT NULL DEFAULT 0
    CHECK (has_attachments IN (0, 1));
ALTER TABLE mails ADD COLUMN structure_known INTEGER NOT NULL DEFAULT 0
    CHECK (structure_known IN (0, 1));
