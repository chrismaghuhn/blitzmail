-- Step 4: replying and sending.

-- Reply-To and References of downloaded mail, so that replies go where the
-- sender wants them and stay in their thread. `reply_to` is encoded like
-- `recipients`; `refs` holds Message-IDs (without <>) separated by spaces.
-- NULL for demo mail and mail cached before this migration.
ALTER TABLE mails ADD COLUMN reply_to TEXT;
ALTER TABLE mails ADD COLUMN refs TEXT;

-- Sent mail waiting for its copy in the server's Sent mailbox (IMAP APPEND).
CREATE TABLE sent_copies (
    id INTEGER PRIMARY KEY,
    mail_id INTEGER NOT NULL REFERENCES mails (id) ON DELETE CASCADE,
    raw BLOB NOT NULL
) STRICT;
