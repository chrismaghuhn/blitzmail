//! The database side of the IMAP sync: server locations of cached mails, the
//! mailbox behind each folder, and the outbox of local changes.
//!
//! Local changes win until the server has them: a mail with a pending change
//! is neither updated nor removed by what the server reports.

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use sqlx::Row;

use super::attachments::replace_attachments;
use super::{Database, encode_contacts, encode_references};
use crate::models::attachment::NewAttachment;
use crate::models::{Contact, Folder, ListHeaders, MailId, NewMail, preview_of};

/// A message as downloaded from the server.
#[derive(Clone, Debug)]
pub struct SyncedMail {
    pub uid: u32,
    /// Message-IDs here are without angle brackets.
    pub message_id: Option<String>,
    /// Where replies should go, if not to the sender.
    pub reply_to: Vec<Contact>,
    /// The thread the message belongs to, oldest first.
    pub references: Vec<String>,
    /// Starred (`\Flagged`).
    pub flagged: bool,
    /// From the server's BODYSTRUCTURE; `None` if it wasn't fetched.
    pub attachments: Option<Vec<NewAttachment>>,
    /// The HTML part, if the message has one.
    pub html: Option<String>,
    pub headers: ListHeaders,
    pub mail: NewMail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    /// Give the mail `\Seen` and `\Flagged` as it has them locally.
    Flags,
    /// Move the mail to the mailbox of its (local) folder.
    Move,
}

/// A local change that still has to reach the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingChange {
    pub id: i64,
    pub mail: MailId,
    pub kind: ChangeKind,
    /// Where the mail is on the server now; `uid` is unknown right after a move.
    pub mailbox: Option<String>,
    pub uid: Option<u32>,
    /// The mail's local folder: where a move goes.
    pub folder: Folder,
    /// The mail's local state, for [`ChangeKind::Flags`].
    pub unread: bool,
    pub flagged: bool,
}

impl Database {
    /// The server mailbox recorded for `folder`, with its UIDVALIDITY.
    #[cfg(test)]
    pub async fn mailbox(&self, folder: Folder) -> Result<Option<(String, u32)>> {
        let row: Option<(String, i64)> =
            sqlx::query_as("SELECT name, uid_validity FROM mailboxes WHERE folder = ?1")
                .bind(folder.key())
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|(name, validity)| (name, validity as u32)))
    }

    /// Records the server mailbox behind `folder`. If it replaces another one,
    /// or the UIDVALIDITY changed, the mails cached from the old one are void
    /// and removed. Returns their ids.
    pub async fn set_mailbox(
        &self,
        folder: Folder,
        name: &str,
        uid_validity: u32,
    ) -> Result<Vec<MailId>> {
        let mut transaction = self.pool.begin().await?;
        let previous: Option<(String, i64)> =
            sqlx::query_as("SELECT name, uid_validity FROM mailboxes WHERE folder = ?1")
                .bind(folder.key())
                .fetch_optional(&mut *transaction)
                .await?;
        if previous.as_ref() == Some(&(name.to_string(), i64::from(uid_validity))) {
            return Ok(Vec::new());
        }

        let mut removed = Vec::new();
        if let Some((old_name, _)) = previous {
            removed = sqlx::query_scalar("DELETE FROM mails WHERE mailbox = ?1 RETURNING id")
                .bind(&old_name)
                .fetch_all(&mut *transaction)
                .await?
                .into_iter()
                .map(MailId)
                .collect();
        }
        sqlx::query(
            "INSERT INTO mailboxes (folder, name, uid_validity) VALUES (?1, ?2, ?3) \
             ON CONFLICT (folder) DO UPDATE SET name = ?2, uid_validity = ?3",
        )
        .bind(folder.key())
        .bind(name)
        .bind(i64::from(uid_validity))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(removed)
    }

    /// The uids cached from `mailbox`, with their mail ids.
    pub async fn cached_uids(&self, mailbox: &str) -> Result<HashMap<u32, MailId>> {
        let rows: Vec<(i64, i64)> =
            sqlx::query_as("SELECT uid, id FROM mails WHERE mailbox = ?1 AND uid IS NOT NULL")
                .bind(mailbox)
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(uid, id)| (uid as u32, MailId(id)))
            .collect())
    }

    /// Stores downloaded messages. One that BlitzMail knows already, without
    /// its uid (same Message-ID), is attached to that mail instead of being
    /// stored twice: a mail moved here, or one sent from here.
    pub async fn store_synced(
        &self,
        mailbox: &str,
        folder: Folder,
        mails: &[SyncedMail],
    ) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        for synced in mails {
            if let Some(message_id) = &synced.message_id {
                let attached: Option<i64> = sqlx::query_scalar(
                    "UPDATE mails SET mailbox = ?2, uid = ?1, html = ?5, html_known = 1 \
                     WHERE id = (SELECT id FROM mails \
                     WHERE uid IS NULL AND message_id = ?3 \
                     AND (mailbox = ?2 OR (mailbox IS NULL AND folder = ?4)) LIMIT 1) \
                     RETURNING id",
                )
                .bind(i64::from(synced.uid))
                .bind(mailbox)
                .bind(message_id)
                .bind(folder.key())
                .bind(&synced.html)
                .fetch_optional(&mut *transaction)
                .await?;
                if let Some(id) = attached {
                    // The server's structure replaces what was known locally.
                    if let Some(attachments) = &synced.attachments {
                        replace_attachments(&mut transaction, MailId(id), attachments, true)
                            .await?;
                    }
                    continue;
                }
            }
            let mail = &synced.mail;
            let inserted: Option<i64> = sqlx::query_scalar(
                "INSERT INTO mails (folder, from_name, from_email, recipients, subject, preview, \
                 body, date, unread, mailbox, uid, message_id, reply_to, refs, flagged, html, \
                 html_known, list_id, unsubscribe, unsubscribe_post, dkim_domains, headers_known) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, 1, \
                 ?17, ?18, ?19, ?20, 1) \
                 ON CONFLICT (mailbox, uid) WHERE uid IS NOT NULL DO NOTHING RETURNING id",
            )
            .bind(folder.key())
            .bind(&mail.from.name)
            .bind(&mail.from.email)
            .bind(encode_contacts(&mail.to))
            .bind(&mail.subject)
            .bind(preview_of(&mail.body, super::PREVIEW_CHARS))
            .bind(&mail.body)
            .bind(mail.date.timestamp())
            .bind(mail.unread)
            .bind(mailbox)
            .bind(i64::from(synced.uid))
            .bind(&synced.message_id)
            .bind((!synced.reply_to.is_empty()).then(|| encode_contacts(&synced.reply_to)))
            .bind(encode_references(&synced.references))
            .bind(synced.flagged)
            .bind(&synced.html)
            .bind(&synced.headers.list_id)
            .bind(&synced.headers.unsubscribe)
            .bind(&synced.headers.unsubscribe_post)
            .bind(&synced.headers.dkim)
            .fetch_optional(&mut *transaction)
            .await?;
            if let Some(id) = inserted {
                super::threads::join_thread(
                    &mut transaction,
                    MailId(id),
                    synced.message_id.as_deref(),
                    &synced.references,
                )
                .await?;
                if let Some(attachments) = &synced.attachments {
                    replace_attachments(&mut transaction, MailId(id), attachments, true).await?;
                }
            }
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Applies the server's flags: `(uid, seen, flagged)`. Mails with a
    /// pending change keep their local state. Returns the ids that changed.
    pub async fn apply_flags(
        &self,
        mailbox: &str,
        flags: &[(u32, bool, bool)],
    ) -> Result<Vec<MailId>> {
        let mut transaction = self.pool.begin().await?;
        let mut changed = Vec::new();
        for &(uid, seen, flagged) in flags {
            let id: Option<i64> = sqlx::query_scalar(
                "UPDATE mails SET unread = ?3, flagged = ?4 \
                 WHERE mailbox = ?1 AND uid = ?2 AND (unread <> ?3 OR flagged <> ?4) \
                 AND NOT EXISTS (SELECT 1 FROM pending_changes WHERE mail_id = mails.id) \
                 RETURNING id",
            )
            .bind(mailbox)
            .bind(i64::from(uid))
            .bind(!seen)
            .bind(flagged)
            .fetch_optional(&mut *transaction)
            .await?;
            changed.extend(id.map(MailId));
        }
        transaction.commit().await?;
        Ok(changed)
    }

    /// Removes mails the server no longer has, unless they have a pending
    /// change. Returns the ids removed.
    pub async fn remove_uids(&self, mailbox: &str, uids: &[u32]) -> Result<Vec<MailId>> {
        let mut transaction = self.pool.begin().await?;
        let mut removed = Vec::new();
        for &uid in uids {
            let id: Option<i64> = sqlx::query_scalar(
                "DELETE FROM mails WHERE mailbox = ?1 AND uid = ?2 \
                 AND NOT EXISTS (SELECT 1 FROM pending_changes WHERE mail_id = mails.id) \
                 RETURNING id",
            )
            .bind(mailbox)
            .bind(i64::from(uid))
            .fetch_optional(&mut *transaction)
            .await?;
            removed.extend(id.map(MailId));
        }
        transaction.commit().await?;
        Ok(removed)
    }

    /// The outbox, oldest change first.
    pub async fn pending_changes(&self) -> Result<Vec<PendingChange>> {
        let rows = sqlx::query(
            "SELECT p.id, p.mail_id, p.change, m.mailbox, m.uid, m.folder, m.unread, m.flagged \
             FROM pending_changes p JOIN mails m ON m.id = p.mail_id ORDER BY p.id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let kind = match row.get::<&str, _>("change") {
                    "flags" => ChangeKind::Flags,
                    _ => ChangeKind::Move,
                };
                let folder: &str = row.get("folder");
                Ok(PendingChange {
                    id: row.get("id"),
                    mail: MailId(row.get("mail_id")),
                    kind,
                    mailbox: row.get("mailbox"),
                    uid: row.get::<Option<i64>, _>("uid").map(|uid| uid as u32),
                    folder: Folder::from_key(folder)
                        .ok_or_else(|| anyhow!("unknown folder {folder:?}"))?,
                    unread: row.get("unread"),
                    flagged: row.get("flagged"),
                })
            })
            .collect()
    }

    /// The server has the change: take it out of the outbox.
    pub async fn complete_change(&self, change: i64) -> Result<()> {
        sqlx::query("DELETE FROM pending_changes WHERE id = ?1")
            .bind(change)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Drops mails in `mailbox` that wait for their uid (moved or sent from
    /// here) while a cached mail there has the same Message-ID: that is the
    /// same message twice. Mails with a pending change stay. Returns the ids.
    pub async fn drop_orphans(&self, mailbox: &str) -> Result<Vec<MailId>> {
        let ids: Vec<i64> = sqlx::query_scalar(
            "DELETE FROM mails WHERE mailbox = ?1 AND uid IS NULL AND message_id IS NOT NULL \
             AND message_id IN \
                 (SELECT message_id FROM mails WHERE mailbox = ?1 AND uid IS NOT NULL) \
             AND NOT EXISTS (SELECT 1 FROM pending_changes WHERE mail_id = mails.id) \
             RETURNING id",
        )
        .bind(mailbox)
        .fetch_all(&self.pool)
        .await?;
        Ok(ids.into_iter().map(MailId).collect())
    }

    /// Bytes downloaded on `day` (YYYY-MM-DD).
    pub async fn downloaded_on(&self, day: &str) -> Result<u64> {
        let bytes: Option<i64> = sqlx::query_scalar("SELECT bytes FROM downloads WHERE day = ?1")
            .bind(day)
            .fetch_optional(&self.pool)
            .await?;
        Ok(bytes.map_or(0, |bytes| bytes.max(0) as u64))
    }

    /// Adds to the bytes downloaded on `day`; earlier days are forgotten.
    pub async fn add_downloaded(&self, day: &str, bytes: u64) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM downloads WHERE day <> ?1")
            .bind(day)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "INSERT INTO downloads (day, bytes) VALUES (?1, ?2) \
             ON CONFLICT (day) DO UPDATE SET bytes = bytes + ?2",
        )
        .bind(day)
        .bind(i64::try_from(bytes).unwrap_or(i64::MAX))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// The server moved the mail to `mailbox`. Its new uid is found by the
    /// next sync of that mailbox (by Message-ID); a mail without Message-ID
    /// can't be recognised, so it is dropped here and downloaded again there.
    pub async fn moved_on_server(&self, mail: MailId, mailbox: &str) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("UPDATE mails SET mailbox = ?1, uid = NULL WHERE id = ?2")
            .bind(mailbox)
            .bind(mail.0)
            .execute(&mut *transaction)
            .await?;
        sqlx::query("DELETE FROM mails WHERE id = ?1 AND message_id IS NULL")
            .bind(mail.0)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::tests::mail;

    /// A downloaded inbox message with the given uid.
    pub(crate) fn synced(uid: u32, subject: &str, seen: bool) -> SyncedMail {
        let mut mail = mail(Folder::Inbox, subject, i64::from(uid));
        mail.unread = !seen;
        SyncedMail {
            uid,
            message_id: Some(format!("{uid}@example.com")),
            reply_to: Vec::new(),
            references: Vec::new(),
            flagged: false,
            attachments: None,
            html: None,
            headers: ListHeaders::default(),
            mail,
        }
    }

    async fn inbox_with(mails: &[SyncedMail]) -> Database {
        let db = Database::open_in_memory().await.unwrap();
        db.set_mailbox(Folder::Inbox, "INBOX", 7).await.unwrap();
        db.store_synced("INBOX", Folder::Inbox, mails)
            .await
            .unwrap();
        db
    }

    async fn id_of(db: &Database, uid: u32) -> MailId {
        db.cached_uids("INBOX").await.unwrap()[&uid]
    }

    #[tokio::test]
    async fn stores_and_finds_synced_mail() {
        let db = inbox_with(&[synced(1, "a", false), synced(2, "b", true)]).await;
        let cached = db.cached_uids("INBOX").await.unwrap();
        assert_eq!(cached.len(), 2);
        let inbox = db.list(Folder::Inbox, "").await.unwrap();
        assert_eq!(inbox.len(), 2);
        assert_eq!(db.counts().await.unwrap()[Folder::Inbox.index()].unread, 1);
        // Storing the same uid again changes nothing.
        db.store_synced("INBOX", Folder::Inbox, &[synced(1, "a", false)])
            .await
            .unwrap();
        assert_eq!(db.count().await.unwrap(), 2);
    }

    #[tokio::test]
    async fn local_changes_queue_only_for_server_mail() {
        let db = inbox_with(&[synced(1, "a", false)]).await;
        db.insert(&[mail(Folder::Inbox, "demo", 5)]).await.unwrap();
        let server_mail = id_of(&db, 1).await;
        let demo = db.list(Folder::Inbox, "demo").await.unwrap()[0].id;

        assert!(db.mark_read(server_mail).await.unwrap());
        assert!(db.mark_read(demo).await.unwrap());
        assert!(db.move_to(server_mail, Folder::Archive).await.unwrap());
        assert!(db.move_to(demo, Folder::Archive).await.unwrap());

        let changes = db.pending_changes().await.unwrap();
        let kinds: Vec<_> = changes.iter().map(|c| (c.mail, c.kind)).collect();
        assert_eq!(
            kinds,
            [
                (server_mail, ChangeKind::Flags),
                (server_mail, ChangeKind::Move)
            ]
        );
        assert_eq!(changes[1].mailbox.as_deref(), Some("INBOX"));
        assert_eq!(changes[1].uid, Some(1));
        assert_eq!(changes[1].folder, Folder::Archive);
    }

    #[tokio::test]
    async fn server_flags_and_removals_respect_pending_changes() {
        let db = inbox_with(&[synced(1, "a", false), synced(2, "b", false)]).await;
        let (a, b) = (id_of(&db, 1).await, id_of(&db, 2).await);
        db.mark_read(a).await.unwrap(); // pending until the server has it

        let changed = db
            .apply_flags("INBOX", &[(1, false, false), (2, true, false)])
            .await
            .unwrap();
        assert_eq!(changed, [b], "a keeps its local read state");
        assert!(
            db.apply_flags("INBOX", &[(2, true, false)])
                .await
                .unwrap()
                .is_empty()
        );

        let removed = db.remove_uids("INBOX", &[1, 2]).await.unwrap();
        assert_eq!(removed, [b], "a has a pending change");
        db.complete_change(db.pending_changes().await.unwrap()[0].id)
            .await
            .unwrap();
        assert_eq!(db.remove_uids("INBOX", &[1]).await.unwrap(), [a]);
    }

    #[tokio::test]
    async fn moved_mail_is_recognised_in_its_new_mailbox() {
        let db = inbox_with(&[synced(1, "a", true)]).await;
        let a = id_of(&db, 1).await;
        db.move_to(a, Folder::Archive).await.unwrap();
        let change = db.pending_changes().await.unwrap().remove(0);

        db.moved_on_server(a, "Archive").await.unwrap();
        db.complete_change(change.id).await.unwrap();
        assert!(db.cached_uids("INBOX").await.unwrap().is_empty());

        // The archive sync sees the same message under its new uid.
        let mut in_archive = synced(40, "a", true);
        in_archive.message_id = Some("1@example.com".into());
        db.store_synced("Archive", Folder::Archive, &[in_archive])
            .await
            .unwrap();
        assert_eq!(db.cached_uids("Archive").await.unwrap()[&40], a);
        assert_eq!(db.count().await.unwrap(), 1, "not stored twice");
    }

    #[tokio::test]
    async fn a_moved_mail_whose_copy_is_cached_becomes_that_copy() {
        // The inbox mail, and its copy in an all-mail archive (uid 40).
        let db = inbox_with(&[synced(1, "a", true)]).await;
        let a = id_of(&db, 1).await;
        db.set_mailbox(Folder::Archive, "All", 3).await.unwrap();
        let copy = SyncedMail {
            message_id: Some("1@example.com".into()),
            mail: NewMail {
                folder: Folder::Archive,
                ..synced(1, "a", true).mail
            },
            ..synced(40, "a", true)
        };
        db.store_synced("All", Folder::Archive, &[copy])
            .await
            .unwrap();

        db.move_to(a, Folder::Archive).await.unwrap();
        let change = db.pending_changes().await.unwrap().remove(0);
        assert!(
            db.drop_orphans("All").await.unwrap().is_empty(),
            "still pending"
        );
        db.moved_on_server(a, "All").await.unwrap();
        db.complete_change(change.id).await.unwrap();

        assert_eq!(db.drop_orphans("All").await.unwrap(), [a]);
        assert_eq!(db.list(Folder::Archive, "").await.unwrap().len(), 1);
        assert_eq!(db.count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn downloads_add_up_per_day() {
        let db = Database::open_in_memory().await.unwrap();
        assert_eq!(db.downloaded_on("2026-12-12").await.unwrap(), 0);
        db.add_downloaded("2026-12-12", 100).await.unwrap();
        db.add_downloaded("2026-12-12", 50).await.unwrap();
        assert_eq!(db.downloaded_on("2026-12-12").await.unwrap(), 150);
        // A new day starts from zero; the old one is gone.
        db.add_downloaded("2026-12-13", 7).await.unwrap();
        assert_eq!(db.downloaded_on("2026-12-13").await.unwrap(), 7);
        assert_eq!(db.downloaded_on("2026-12-12").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn new_uid_validity_voids_the_cache() {
        let db = inbox_with(&[synced(1, "a", false)]).await;
        let a = id_of(&db, 1).await;
        assert!(
            db.set_mailbox(Folder::Inbox, "INBOX", 7)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            db.set_mailbox(Folder::Inbox, "INBOX", 8).await.unwrap(),
            [a]
        );
        assert_eq!(db.count().await.unwrap(), 0);
        assert_eq!(
            db.mailbox(Folder::Inbox).await.unwrap(),
            Some(("INBOX".into(), 8))
        );
    }
}
