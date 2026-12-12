-- Local mail cache. The UI reads only from here; the sync engine writes to it.

CREATE TABLE mails (
    id         INTEGER PRIMARY KEY,
    folder     TEXT    NOT NULL CHECK (folder IN ('inbox', 'sent', 'archive', 'trash')),
    from_name  TEXT    NOT NULL,
    from_email TEXT    NOT NULL,
    -- "name<US>email" entries separated by <RS> (0x1F / 0x1E), see
    -- db::encode_contacts. The FTS tokenizer treats both as separators.
    recipients TEXT    NOT NULL,
    subject    TEXT    NOT NULL,
    -- One line of the body, so the list never has to load bodies.
    preview    TEXT    NOT NULL,
    body       TEXT    NOT NULL,
    -- Unix time in seconds.
    date       INTEGER NOT NULL,
    unread     INTEGER NOT NULL CHECK (unread IN (0, 1))
) STRICT;

-- The list loads only ids in display order: answered from this index alone.
CREATE INDEX mails_by_folder_and_date ON mails (folder, date DESC, id DESC);
-- Folder counts (total, unread) without touching the table.
CREATE INDEX mails_by_folder_and_unread ON mails (folder, unread);

-- Full-text index over everything searchable. Contentless: the text is stored
-- only in `mails`, and the triggers below keep the index in step with it, no
-- matter who writes (UI or sync engine).
CREATE VIRTUAL TABLE mails_fts USING fts5 (
    subject,
    sender,
    recipients,
    body,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE TRIGGER mails_fts_after_insert AFTER INSERT ON mails BEGIN
    INSERT INTO mails_fts (rowid, subject, sender, recipients, body)
    VALUES (new.id, new.subject, new.from_name || ' ' || new.from_email, new.recipients, new.body);
END;

CREATE TRIGGER mails_fts_after_delete AFTER DELETE ON mails BEGIN
    DELETE FROM mails_fts WHERE rowid = old.id;
END;

CREATE TRIGGER mails_fts_after_update
AFTER UPDATE OF subject, from_name, from_email, recipients, body ON mails BEGIN
    DELETE FROM mails_fts WHERE rowid = old.id;
    INSERT INTO mails_fts (rowid, subject, sender, recipients, body)
    VALUES (new.id, new.subject, new.from_name || ' ' || new.from_email, new.recipients, new.body);
END;
