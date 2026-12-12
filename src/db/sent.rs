//! The database side of writing mail: what a reply needs to know about the
//! original, and sent mail with its copy for the server's Sent mailbox.

use anyhow::Result;
use sqlx::Row;

use super::attachments::replace_attachments;
use super::{
    Database, PREVIEW_CHARS, decode_contacts, decode_references, encode_contacts,
    encode_references, local_time,
};
use crate::models::attachment::NewAttachment;
use crate::models::draft::Original;
use crate::models::{Contact, Folder, MailId, NewMail, preview_of};

/// A sent message whose copy still has to go into the server's Sent mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentCopy {
    pub id: i64,
    pub mail: MailId,
    /// The message exactly as sent.
    pub raw: Vec<u8>,
}

impl Database {
    /// Everything a reply to or forward of `id` needs; `None` if it's gone.
    pub async fn original(&self, id: MailId) -> Result<Option<Original>> {
        let row = sqlx::query(
            "SELECT from_name, from_email, reply_to, recipients, subject, date, body, \
             message_id, refs FROM mails WHERE id = ?1",
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| Original {
            from: Contact::new(
                row.get::<String, _>("from_name"),
                row.get::<String, _>("from_email"),
            ),
            reply_to: row
                .get::<Option<&str>, _>("reply_to")
                .map(decode_contacts)
                .unwrap_or_default(),
            recipients: decode_contacts(row.get("recipients")),
            subject: row.get("subject"),
            date: local_time(row.get("date")),
            body: row.get("body"),
            message_id: row.get("message_id"),
            references: decode_references(row.get("refs")),
        }))
    }

    /// Files a sent message in the Sent folder. With `raw`, it also waits for
    /// its copy in the server's Sent mailbox; once the server has one (by
    /// Message-ID), [`Database::store_synced`] attaches it to this mail, and
    /// its attachments get their server part numbers.
    pub async fn store_sent(
        &self,
        mail: &NewMail,
        message_id: &str,
        references: &[String],
        raw: Option<&[u8]>,
        attachments: &[NewAttachment],
    ) -> Result<MailId> {
        let mut transaction = self.pool.begin().await?;
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO mails (folder, from_name, from_email, recipients, subject, preview, \
             body, date, unread, message_id, refs) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10) RETURNING id",
        )
        .bind(Folder::Sent.key())
        .bind(&mail.from.name)
        .bind(&mail.from.email)
        .bind(encode_contacts(&mail.to))
        .bind(&mail.subject)
        .bind(preview_of(&mail.body, PREVIEW_CHARS))
        .bind(&mail.body)
        .bind(mail.date.timestamp())
        .bind(message_id)
        .bind(encode_references(references))
        .fetch_one(&mut *transaction)
        .await?;
        super::threads::join_thread(&mut transaction, MailId(id), Some(message_id), references)
            .await?;
        if let Some(raw) = raw {
            sqlx::query("INSERT INTO sent_copies (mail_id, raw) VALUES (?1, ?2)")
                .bind(id)
                .bind(raw)
                .execute(&mut *transaction)
                .await?;
        }
        if !attachments.is_empty() {
            replace_attachments(&mut transaction, MailId(id), attachments, false).await?;
        }
        transaction.commit().await?;
        Ok(MailId(id))
    }

    /// Copies waiting for the server, oldest first.
    pub async fn sent_copies(&self) -> Result<Vec<SentCopy>> {
        let rows: Vec<(i64, i64, Vec<u8>)> =
            sqlx::query_as("SELECT id, mail_id, raw FROM sent_copies ORDER BY id")
                .fetch_all(&self.pool)
                .await?;
        Ok(rows
            .into_iter()
            .map(|(id, mail, raw)| SentCopy {
                id,
                mail: MailId(mail),
                raw,
            })
            .collect())
    }

    /// The copy is on the server (or won't ever be).
    pub async fn complete_sent_copy(&self, copy: i64) -> Result<()> {
        sqlx::query("DELETE FROM sent_copies WHERE id = ?1")
            .bind(copy)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Local, TimeZone};

    use super::*;
    use crate::db::SyncedMail;
    use crate::db::sync_store::tests::synced;

    fn sent_mail() -> NewMail {
        NewMail {
            folder: Folder::Sent,
            from: Contact::new("Max", "max@example.com"),
            to: vec![Contact::new("", "erika@example.org")],
            subject: "Re: Lunch".into(),
            body: "Gladly.\n\n> Lunch?".into(),
            date: Local.timestamp_opt(1_800_000_000, 0).unwrap(),
            unread: false,
        }
    }

    #[tokio::test]
    async fn originals_carry_what_replies_need() {
        let db = Database::open_in_memory().await.unwrap();
        let mut mail = synced(5, "Lunch?", false);
        mail.reply_to = vec![Contact::new("List", "list@example.org")];
        mail.references = vec!["root@example.org".into(), "parent@example.org".into()];
        db.store_synced("INBOX", Folder::Inbox, &[mail.clone()])
            .await
            .unwrap();
        let id = db.cached_uids("INBOX").await.unwrap()[&5];

        let original = db.original(id).await.unwrap().unwrap();
        assert_eq!(original.from, mail.mail.from);
        assert_eq!(original.reply_to, mail.reply_to);
        assert_eq!(original.recipients, mail.mail.to);
        assert_eq!(original.subject, "Lunch?");
        assert_eq!(original.body, mail.mail.body);
        assert_eq!(original.message_id.as_deref(), Some("5@example.com"));
        assert_eq!(original.references, mail.references);
        assert_eq!(db.original(MailId(999)).await.unwrap(), None);
    }

    #[tokio::test]
    async fn sent_mail_waits_for_its_copy_and_is_not_stored_twice() {
        let db = Database::open_in_memory().await.unwrap();
        let refs = vec!["parent@example.org".to_string()];
        let id = db
            .store_sent(
                &sent_mail(),
                "new@example.com",
                &refs,
                Some(b"raw message"),
                &[],
            )
            .await
            .unwrap();
        let sent = db.list(Folder::Sent, "").await.unwrap();
        assert_eq!(sent.len(), 1);
        assert!(!sent[0].unread);
        let original = db.original(id).await.unwrap().unwrap();
        assert_eq!(original.references, refs);

        let copies = db.sent_copies().await.unwrap();
        assert_eq!(copies.len(), 1);
        assert_eq!(
            (copies[0].mail, copies[0].raw.as_slice()),
            (id, &b"raw message"[..])
        );
        db.complete_sent_copy(copies[0].id).await.unwrap();
        assert!(db.sent_copies().await.unwrap().is_empty());

        // The sync of the Sent mailbox finds the copy: it becomes this mail.
        let copy = SyncedMail {
            message_id: Some("new@example.com".into()),
            mail: NewMail {
                folder: Folder::Sent,
                ..sent_mail()
            },
            ..synced(12, "Re: Lunch", true)
        };
        db.store_synced("Sent", Folder::Sent, &[copy])
            .await
            .unwrap();
        assert_eq!(db.cached_uids("Sent").await.unwrap()[&12], id);
        assert_eq!(db.count().await.unwrap(), 1);
    }

    #[tokio::test]
    async fn mail_sent_to_oneself_still_arrives_in_the_inbox() {
        let db = Database::open_in_memory().await.unwrap();
        db.store_sent(&sent_mail(), "self@example.com", &[], None, &[])
            .await
            .unwrap();
        let arrived = SyncedMail {
            message_id: Some("self@example.com".into()),
            ..synced(3, "Re: Lunch", false)
        };
        db.store_synced("INBOX", Folder::Inbox, &[arrived])
            .await
            .unwrap();
        assert_eq!(db.list(Folder::Inbox, "").await.unwrap().len(), 1);
        assert_eq!(db.list(Folder::Sent, "").await.unwrap().len(), 1);
    }
}
