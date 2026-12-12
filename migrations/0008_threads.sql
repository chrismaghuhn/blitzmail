-- Conversations: mails that refer to each other (References, In-Reply-To,
-- the same Message-ID) share a thread id, the id of one of them. NULL means
-- a conversation of its own; queries use COALESCE(thread_id, id).
ALTER TABLE mails ADD COLUMN thread_id INTEGER;
CREATE INDEX mails_by_thread ON mails (thread_id) WHERE thread_id IS NOT NULL;
-- The list reads mails of their own conversation (most) and the others
-- apart, each straight from an index.
CREATE INDEX mails_alone_by_folder_and_date ON mails (folder, date DESC, id DESC)
    WHERE thread_id IS NULL;
CREATE INDEX mails_threaded_by_folder ON mails (folder, thread_id, date DESC, id DESC)
    WHERE thread_id IS NOT NULL;

-- What each mail refers to, to find replies that arrived before the mail
-- they answer.
CREATE TABLE mail_refs (
    mail_id    INTEGER NOT NULL REFERENCES mails (id) ON DELETE CASCADE,
    message_id TEXT    NOT NULL
) STRICT;
CREATE INDEX mail_refs_by_message_id ON mail_refs (message_id);
CREATE INDEX mail_refs_by_mail ON mail_refs (mail_id);

-- One-time jobs done (e.g. grouping mail cached before conversations).
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;
