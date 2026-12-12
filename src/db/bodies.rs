//! What the reading pane shows of a mail: its text and HTML parts, and
//! which senders may load remote images.

use anyhow::Result;
use sqlx::{QueryBuilder, Sqlite};

use super::Database;
use crate::models::MailId;

/// A mail's content as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct MailContent {
    pub id: MailId,
    pub text: String,
    pub html: Option<String>,
    /// Whether the HTML part was looked for; if not and the mail is on the
    /// server, it is looked up there.
    pub html_known: bool,
    pub on_server: bool,
    /// The sender may load remote images.
    pub images_allowed: bool,
}

impl Database {
    /// Contents of the given mails; unknown ids are left out.
    pub async fn contents(&self, ids: &[MailId]) -> Result<Vec<MailContent>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT m.id, m.body, m.html, m.html_known, m.uid IS NOT NULL, s.email IS NOT NULL \
             FROM mails m LEFT JOIN image_senders s ON s.email = lower(m.from_email) \
             WHERE m.id IN (",
        );
        let mut list = query.separated(", ");
        for id in ids {
            list.push_bind(id.0);
        }
        list.push_unseparated(")");
        let rows: Vec<(i64, String, Option<String>, bool, bool, bool)> =
            query.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(
                |(id, text, html, html_known, on_server, images_allowed)| MailContent {
                    id: MailId(id),
                    text,
                    html,
                    html_known,
                    on_server,
                    images_allowed,
                },
            )
            .collect())
    }

    /// Records the HTML part found for a mail (`None`: it has none).
    pub async fn set_html(&self, id: MailId, html: Option<&str>) -> Result<()> {
        sqlx::query("UPDATE mails SET html = ?2, html_known = 1 WHERE id = ?1")
            .bind(id.0)
            .bind(html)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Forgets a mail's HTML part, as if cached before BlitzMail kept HTML.
    #[cfg(test)]
    pub async fn forget_html(&self, id: MailId) -> Result<()> {
        sqlx::query("UPDATE mails SET html = NULL, html_known = 0 WHERE id = ?1")
            .bind(id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Where a mail is on the server: (mailbox, uid).
    pub async fn mail_source(&self, id: MailId) -> Result<Option<(String, u32)>> {
        let row: Option<(Option<String>, Option<i64>)> =
            sqlx::query_as("SELECT mailbox, uid FROM mails WHERE id = ?1")
                .bind(id.0)
                .fetch_optional(&self.pool)
                .await?;
        Ok(match row {
            Some((Some(mailbox), Some(uid))) => Some((mailbox, uid as u32)),
            _ => None,
        })
    }

    /// Whether mail from this address may load remote images.
    #[cfg(test)]
    pub async fn images_allowed(&self, email: &str) -> Result<bool> {
        let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM image_senders WHERE email = ?1")
            .bind(email.trim().to_lowercase())
            .fetch_optional(&self.pool)
            .await?;
        Ok(found.is_some())
    }

    pub async fn allow_images(&self, email: &str) -> Result<()> {
        sqlx::query("INSERT OR IGNORE INTO image_senders (email) VALUES (?1)")
            .bind(email.trim().to_lowercase())
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::{database_with, mail};
    use crate::models::Folder;

    #[tokio::test]
    async fn contents_report_html_and_where_to_look_it_up() {
        let db = database_with(&[mail(Folder::Inbox, "a", 1)]).await;
        let id = db.list(Folder::Inbox, "").await.unwrap()[0].id;
        let content = db.contents(&[id, MailId(999)]).await.unwrap();
        assert_eq!(content.len(), 1);
        assert!(!content[0].html_known);
        assert!(!content[0].on_server, "demo mail is local");
        assert_eq!(db.mail_source(id).await.unwrap(), None);

        db.set_html(id, Some("<p>Hallo</p>")).await.unwrap();
        let content = db.contents(&[id]).await.unwrap().remove(0);
        assert_eq!(content.html.as_deref(), Some("<p>Hallo</p>"));
        assert!(content.html_known);

        assert!(!db.images_allowed("News@Example.com").await.unwrap());
        db.allow_images("news@example.com ").await.unwrap();
        db.allow_images("NEWS@example.com").await.unwrap();
        assert!(db.images_allowed("News@Example.com").await.unwrap());
        assert!(!content.images_allowed);
        let sender = db.list(Folder::Inbox, "").await.unwrap()[0]
            .from
            .email
            .clone();
        db.allow_images(&sender.to_uppercase()).await.unwrap();
        assert!(db.contents(&[id]).await.unwrap()[0].images_allowed);
    }
}
