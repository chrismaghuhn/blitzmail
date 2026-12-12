-- Where a mail sorts in the list: its date, or the time it came back from
-- a snooze or a reminder (then it is on top).
ALTER TABLE mails ADD COLUMN sort_date INTEGER;
UPDATE mails SET sort_date = date;
CREATE TRIGGER mails_sort_date AFTER INSERT ON mails WHEN NEW.sort_date IS NULL
BEGIN
    UPDATE mails SET sort_date = NEW.date WHERE id = NEW.id;
END;

-- Snoozed until this time (Unix seconds): out of the inbox until then.
ALTER TABLE mails ADD COLUMN snoozed_until INTEGER;
-- A reminder came due without a reply: the conversation shows in the inbox
-- even if this mail lives elsewhere (e.g. in Sent).
ALTER TABLE mails ADD COLUMN reminded INTEGER NOT NULL DEFAULT 0 CHECK (reminded IN (0, 1));

-- Mailing-list headers (List-Id, List-Unsubscribe, List-Unsubscribe-Post)
-- and the domains whose DKIM signature the user's own mail server verified
-- (its Authentication-Results). `headers_known`: looked for already; mail
-- cached before gets them when needed.
ALTER TABLE mails ADD COLUMN list_id TEXT;
ALTER TABLE mails ADD COLUMN unsubscribe TEXT;
ALTER TABLE mails ADD COLUMN unsubscribe_post TEXT;
ALTER TABLE mails ADD COLUMN dkim_domains TEXT;
ALTER TABLE mails ADD COLUMN headers_known INTEGER NOT NULL DEFAULT 0
    CHECK (headers_known IN (0, 1));

-- "Remind me if no reply": by conversation (thread key). `since` is the
-- newest message then; a later one from someone else is the reply.
CREATE TABLE reminders (
    thread INTEGER PRIMARY KEY,
    due    INTEGER NOT NULL,
    since  INTEGER NOT NULL
) STRICT;

-- The list sorts by sort_date now and leaves snoozed mail out (snoozed mail
-- is always in the inbox: moving it ends the snooze).
DROP INDEX mails_alone_by_folder_and_date;
DROP INDEX mails_threaded_by_folder;
CREATE INDEX mails_alone_by_folder_and_sort ON mails (folder, sort_date DESC, id DESC)
    WHERE thread_id IS NULL AND snoozed_until IS NULL;
CREATE INDEX mails_threaded_by_folder_and_sort
    ON mails (folder, thread_id, sort_date DESC, id DESC)
    WHERE thread_id IS NOT NULL AND snoozed_until IS NULL;
CREATE INDEX mails_snoozed ON mails (snoozed_until) WHERE snoozed_until IS NOT NULL;
CREATE INDEX mails_reminded ON mails (sort_date) WHERE reminded = 1;
