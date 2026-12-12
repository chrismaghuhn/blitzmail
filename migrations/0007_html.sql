-- HTML mail: the HTML part, shown by the reading pane's own renderer. The
-- plain-text body stays for search, previews and replies.
ALTER TABLE mails ADD COLUMN html TEXT;
-- Whether the HTML part was looked for. Mail cached before this version (and
-- with a place on the server) looks for it when it is opened.
ALTER TABLE mails ADD COLUMN html_known INTEGER NOT NULL DEFAULT 0
    CHECK (html_known IN (0, 1));

-- Senders whose mail may load remote images (by address, lower case).
CREATE TABLE image_senders (
    email TEXT PRIMARY KEY
) STRICT;
