//! Attachments in the cache: what each mail carries (its structure), and
//! where on the server an attachment's content is.

use anyhow::Result;
use sqlx::{QueryBuilder, Row, Sqlite, Transaction};

use super::Database;
use crate::models::MailId;
use crate::models::attachment::{Attachment, AttachmentId, NewAttachment};

/// An attachment and the server location of its mail, for downloading it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentSource {
    pub attachment: Attachment,
    pub mailbox: Option<String>,
    pub uid: Option<u32>,
}

/// Stores the attachments of `mail`, replacing what was known, and records
/// that its structure is known.
pub(super) async fn replace_attachments(
    transaction: &mut Transaction<'_, Sqlite>,
    mail: MailId,
    attachments: &[NewAttachment],
    structure_known: bool,
) -> Result<()> {
    sqlx::query("DELETE FROM attachments WHERE mail_id = ?1")
        .bind(mail.0)
        .execute(&mut **transaction)
        .await?;
    for attachment in attachments {
        sqlx::query(
            "INSERT INTO attachments \
             (mail_id, section, name, content_type, size, encoding, content_id, embedded) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .bind(mail.0)
        .bind(&attachment.section)
        .bind(&attachment.name)
        .bind(&attachment.content_type)
        .bind(i64::try_from(attachment.size).unwrap_or(i64::MAX))
        .bind(&attachment.encoding)
        .bind(&attachment.content_id)
        .bind(attachment.embedded)
        .execute(&mut **transaction)
        .await?;
    }
    let has_attachments = attachments.iter().any(|attachment| !attachment.embedded);
    sqlx::query("UPDATE mails SET has_attachments = ?2, structure_known = ?3 WHERE id = ?1")
        .bind(mail.0)
        .bind(has_attachments)
        .bind(structure_known)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

impl Database {
    /// The attachments of the given mails (embedded images included), by
    /// mail and part number.
    pub async fn attachments_of(&self, mails: &[MailId]) -> Result<Vec<Attachment>> {
        if mails.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT id, mail_id, section, name, content_type, size, encoding, content_id, \
             embedded FROM attachments WHERE mail_id IN (",
        );
        let mut list = query.separated(", ");
        for mail in mails {
            list.push_bind(mail.0);
        }
        list.push_unseparated(") ORDER BY mail_id, id");
        let rows = query.build().fetch_all(&self.pool).await?;
        Ok(rows.iter().map(attachment_from_row).collect())
    }

    /// An attachment with where its mail is on the server.
    pub async fn attachment_source(&self, id: AttachmentId) -> Result<Option<AttachmentSource>> {
        let row = sqlx::query(
            "SELECT a.id, a.mail_id, a.section, a.name, a.content_type, a.size, a.encoding, \
             a.content_id, a.embedded, m.mailbox, m.uid \
             FROM attachments a JOIN mails m ON m.id = a.mail_id WHERE a.id = ?1",
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| AttachmentSource {
            attachment: attachment_from_row(&row),
            mailbox: row.get("mailbox"),
            uid: row.get::<Option<i64>, _>("uid").map(|uid| uid as u32),
        }))
    }

    /// Uids in `mailbox` whose structure isn't known yet, newest first.
    pub async fn unknown_structure(&self, mailbox: &str, limit: usize) -> Result<Vec<u32>> {
        let uids: Vec<i64> = sqlx::query_scalar(
            "SELECT uid FROM mails WHERE mailbox = ?1 AND uid IS NOT NULL \
             AND structure_known = 0 ORDER BY uid DESC LIMIT ?2",
        )
        .bind(mailbox)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await?;
        Ok(uids.into_iter().map(|uid| uid as u32).collect())
    }

    pub async fn count_unknown_structure(&self, mailbox: &str) -> Result<usize> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mails WHERE mailbox = ?1 AND uid IS NOT NULL \
             AND structure_known = 0",
        )
        .bind(mailbox)
        .fetch_one(&self.pool)
        .await?;
        Ok(count as usize)
    }

    /// Gives `mail` these attachments, as if the server had reported them.
    #[cfg(test)]
    pub async fn attach(&self, mail: MailId, attachments: &[NewAttachment]) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        replace_attachments(&mut transaction, mail, attachments, true).await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Records the structures the server reported for mails in `mailbox`.
    /// Returns the mails that turned out to have attachments.
    pub async fn set_structures(
        &self,
        mailbox: &str,
        structures: &[(u32, Vec<NewAttachment>)],
    ) -> Result<Vec<MailId>> {
        let mut transaction = self.pool.begin().await?;
        let mut with_attachments = Vec::new();
        for (uid, attachments) in structures {
            let id: Option<i64> =
                sqlx::query_scalar("SELECT id FROM mails WHERE mailbox = ?1 AND uid = ?2")
                    .bind(mailbox)
                    .bind(i64::from(*uid))
                    .fetch_optional(&mut *transaction)
                    .await?;
            let Some(id) = id.map(MailId) else {
                continue;
            };
            replace_attachments(&mut transaction, id, attachments, true).await?;
            if attachments.iter().any(|attachment| !attachment.embedded) {
                with_attachments.push(id);
            }
        }
        transaction.commit().await?;
        Ok(with_attachments)
    }
}

fn attachment_from_row(row: &sqlx::sqlite::SqliteRow) -> Attachment {
    Attachment {
        id: AttachmentId(row.get("id")),
        mail: MailId(row.get("mail_id")),
        section: row.get("section"),
        name: row.get("name"),
        content_type: row.get("content_type"),
        size: row.get::<i64, _>("size").max(0) as u64,
        encoding: row.get("encoding"),
        content_id: row.get("content_id"),
        embedded: row.get("embedded"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db::sync_store::tests::synced;
    use crate::models::Folder;

    pub(crate) fn pdf(section: &str) -> NewAttachment {
        NewAttachment {
            section: Some(section.into()),
            name: "Rechnung.pdf".into(),
            content_type: "application/pdf".into(),
            size: 4000,
            encoding: "base64".into(),
            content_id: None,
            embedded: false,
        }
    }

    pub(crate) fn logo(section: &str) -> NewAttachment {
        NewAttachment {
            section: Some(section.into()),
            name: "logo.png".into(),
            content_type: "image/png".into(),
            size: 800,
            encoding: "base64".into(),
            content_id: Some("logo@example.com".into()),
            embedded: true,
        }
    }

    #[tokio::test]
    async fn synced_mail_keeps_its_attachments() {
        let db = Database::open_in_memory().await.unwrap();
        db.set_mailbox(Folder::Inbox, "INBOX", 1).await.unwrap();
        let with_pdf = crate::db::SyncedMail {
            attachments: Some(vec![pdf("2"), logo("3")]),
            ..synced(1, "Rechnung", false)
        };
        let only_logo = crate::db::SyncedMail {
            attachments: Some(vec![logo("2")]),
            ..synced(2, "Newsletter", false)
        };
        db.store_synced("INBOX", Folder::Inbox, &[with_pdf, only_logo])
            .await
            .unwrap();

        let rows = db.list(Folder::Inbox, "").await.unwrap();
        let rechnung = rows.iter().find(|m| m.subject == "Rechnung").unwrap();
        let newsletter = rows.iter().find(|m| m.subject == "Newsletter").unwrap();
        assert!(rechnung.has_attachments);
        assert!(
            !newsletter.has_attachments,
            "an embedded logo isn't an attachment"
        );
        let found = db.list(Folder::Inbox, "has:attachment").await.unwrap();
        assert_eq!(found.len(), 1);

        let attachments = db.attachments_of(&[rechnung.id]).await.unwrap();
        assert_eq!(attachments.len(), 2);
        assert_eq!(attachments[0].name, "Rechnung.pdf");
        assert_eq!(attachments[0].section.as_deref(), Some("2"));
        let source = db
            .attachment_source(attachments[0].id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source.mailbox.as_deref(), Some("INBOX"));
        assert_eq!(source.uid, Some(1));
        assert_eq!(db.count_unknown_structure("INBOX").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn structures_arrive_later_for_mail_cached_before() {
        let db = Database::open_in_memory().await.unwrap();
        db.set_mailbox(Folder::Inbox, "INBOX", 1).await.unwrap();
        db.store_synced(
            "INBOX",
            Folder::Inbox,
            &[synced(1, "a", false), synced(2, "b", false)],
        )
        .await
        .unwrap();
        assert_eq!(db.count_unknown_structure("INBOX").await.unwrap(), 2);
        assert_eq!(db.unknown_structure("INBOX", 1).await.unwrap(), [2]);

        let found = db
            .set_structures("INBOX", &[(2, vec![pdf("2")]), (1, Vec::new())])
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(db.count_unknown_structure("INBOX").await.unwrap(), 0);
        assert_eq!(
            db.list(Folder::Inbox, "has:attachment")
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
