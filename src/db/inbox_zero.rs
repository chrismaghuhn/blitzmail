//! Snoozing, "remind me if no reply", and what unsubscribing needs.
//!
//! Snoozed mail leaves the inbox until its time, then comes back on top,
//! unread. A reminder that comes due without a reply brings its
//! conversation back the same way: its inbox or archived mail into the
//! inbox, or (a conversation only in Sent) the sent mail into the inbox
//! list until it is dismissed. New mail in a conversation wakes it and
//! dismisses its reminder. Snoozes and reminders are local: the server
//! keeps the mail where it is.

use anyhow::Result;
use chrono::{DateTime, Local};

use super::{Database, queue_change};
use crate::models::{ListHeaders, MailId};

/// What unsubscribing from a mail's list needs.
#[derive(Clone, Debug, PartialEq)]
pub struct UnsubscribeInfo {
    pub from_email: String,
    pub headers: ListHeaders,
    /// The headers were looked for (mail cached before: not yet).
    pub known: bool,
    pub on_server: bool,
}

impl Database {
    /// Snoozes mails until `until`.
    pub async fn snooze(&self, ids: &[MailId], until: DateTime<Local>) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        for id in ids {
            sqlx::query("UPDATE mails SET snoozed_until = ?2 WHERE id = ?1 AND folder = 'inbox'")
                .bind(id.0)
                .bind(until.timestamp())
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Ends a snooze early (undo).
    pub async fn unsnooze(&self, ids: &[MailId]) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        for id in ids {
            sqlx::query("UPDATE mails SET snoozed_until = NULL WHERE id = ?1")
                .bind(id.0)
                .execute(&mut *transaction)
                .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Asks to be reminded about a row's conversation at `due` unless
    /// someone other than `me` writes first.
    pub async fn set_reminder(&self, row: MailId, due: DateTime<Local>) -> Result<()> {
        sqlx::query(
            "INSERT INTO reminders (thread, due, since) \
             SELECT COALESCE(me.thread_id, me.id), ?2, \
                    (SELECT MAX(m.date) FROM mails m \
                     WHERE m.thread_id = COALESCE(me.thread_id, me.id) \
                        OR m.id = COALESCE(me.thread_id, me.id) OR m.id = me.id) \
             FROM mails me WHERE me.id = ?1 \
             ON CONFLICT (thread) DO UPDATE SET due = excluded.due, since = excluded.since",
        )
        .bind(row.0)
        .bind(due.timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// A reminded mail is done: out of the inbox list again.
    pub async fn dismiss_reminded(&self, id: MailId) -> Result<()> {
        sqlx::query("UPDATE mails SET reminded = 0 WHERE id = ?1")
            .bind(id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Wakes what is due at `now`: snoozes that ended and reminders without
    /// a reply from anyone but `me`. Returns the subjects that came back.
    pub async fn wake_due(&self, now: DateTime<Local>, me: &str) -> Result<Vec<String>> {
        let now = now.timestamp();
        let mut transaction = self.pool.begin().await?;
        let mut back = Vec::new();

        let woken: Vec<(i64, String)> = sqlx::query_as(
            "UPDATE mails SET snoozed_until = NULL, sort_date = ?1, unread = 1 \
             WHERE snoozed_until <= ?1 RETURNING id, subject",
        )
        .bind(now)
        .fetch_all(&mut *transaction)
        .await?;
        for (id, subject) in woken {
            queue_change(&mut transaction, MailId(id), "flags").await?;
            back.push(subject);
        }

        let due: Vec<(i64, i64)> =
            sqlx::query_as("SELECT thread, since FROM reminders WHERE due <= ?1")
                .bind(now)
                .fetch_all(&mut *transaction)
                .await?;
        for (thread, since) in due {
            sqlx::query("DELETE FROM reminders WHERE thread = ?1")
                .bind(thread)
                .execute(&mut *transaction)
                .await?;
            let replies: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM mails WHERE (thread_id = ?1 OR id = ?1) AND date > ?2 \
                 AND lower(from_email) != lower(?3)",
            )
            .bind(thread)
            .bind(since)
            .bind(me)
            .fetch_one(&mut *transaction)
            .await?;
            if replies > 0 {
                continue;
            }
            let kept: Option<(i64, String, String)> = sqlx::query_as(
                "SELECT id, folder, subject FROM mails WHERE (thread_id = ?1 OR id = ?1) \
                 AND folder IN ('inbox', 'archive') ORDER BY date DESC, id DESC LIMIT 1",
            )
            .bind(thread)
            .fetch_optional(&mut *transaction)
            .await?;
            match kept {
                Some((id, folder, subject)) => {
                    if folder == "archive" {
                        sqlx::query("UPDATE mails SET folder = 'inbox' WHERE id = ?1")
                            .bind(id)
                            .execute(&mut *transaction)
                            .await?;
                        queue_change(&mut transaction, MailId(id), "move").await?;
                    }
                    sqlx::query("UPDATE mails SET sort_date = ?2, unread = 1 WHERE id = ?1")
                        .bind(id)
                        .bind(now)
                        .execute(&mut *transaction)
                        .await?;
                    queue_change(&mut transaction, MailId(id), "flags").await?;
                    back.push(subject);
                }
                None => {
                    // Only in Sent (or Trash): the sent mail shows in the inbox.
                    let sent: Option<(i64, String)> = sqlx::query_as(
                        "SELECT id, subject FROM mails WHERE (thread_id = ?1 OR id = ?1) \
                         AND folder = 'sent' ORDER BY date DESC, id DESC LIMIT 1",
                    )
                    .bind(thread)
                    .fetch_optional(&mut *transaction)
                    .await?;
                    if let Some((id, subject)) = sent {
                        sqlx::query("UPDATE mails SET reminded = 1, sort_date = ?2 WHERE id = ?1")
                            .bind(id)
                            .bind(now)
                            .execute(&mut *transaction)
                            .await?;
                        back.push(subject);
                    }
                }
            }
        }
        transaction.commit().await?;
        Ok(back)
    }

    /// The mailing-list headers of a mail, and its sender.
    pub async fn unsubscribe_info(&self, id: MailId) -> Result<Option<UnsubscribeInfo>> {
        type Row = (
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            bool,
            bool,
        );
        let row: Option<Row> = sqlx::query_as(
            "SELECT from_email, list_id, unsubscribe, unsubscribe_post, dkim_domains, \
             headers_known, uid IS NOT NULL FROM mails WHERE id = ?1",
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(
            |(from_email, list_id, unsubscribe, unsubscribe_post, dkim, known, on_server)| {
                UnsubscribeInfo {
                    from_email,
                    headers: ListHeaders {
                        list_id,
                        unsubscribe,
                        unsubscribe_post,
                        dkim,
                    },
                    known,
                    on_server,
                }
            },
        ))
    }

    /// Records the list headers found for a mail.
    pub async fn set_headers(&self, id: MailId, headers: &ListHeaders) -> Result<()> {
        sqlx::query(
            "UPDATE mails SET list_id = ?2, unsubscribe = ?3, unsubscribe_post = ?4, \
             dkim_domains = ?5, headers_known = 1 WHERE id = ?1",
        )
        .bind(id.0)
        .bind(&headers.list_id)
        .bind(&headers.unsubscribe)
        .bind(&headers.unsubscribe_post)
        .bind(&headers.dkim)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Up to `limit` uids in `mailbox` whose list headers are unknown,
    /// newest first.
    pub async fn unknown_headers(&self, mailbox: &str, limit: usize) -> Result<Vec<u32>> {
        let uids: Vec<i64> = sqlx::query_scalar(
            "SELECT uid FROM mails WHERE mailbox = ?1 AND uid IS NOT NULL AND headers_known = 0 \
             ORDER BY uid DESC LIMIT ?2",
        )
        .bind(mailbox)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(uids.into_iter().map(|uid| uid as u32).collect())
    }

    pub async fn count_unknown_headers(&self, mailbox: &str) -> Result<usize> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM mails WHERE mailbox = ?1 AND uid IS NOT NULL AND headers_known = 0",
        )
        .bind(mailbox)
        .fetch_one(&self.pool)
        .await?;
        Ok(count as usize)
    }

    /// Forgets the list headers of every mail, as if cached before.
    #[cfg(test)]
    pub async fn forget_headers(&self) -> Result<()> {
        sqlx::query("UPDATE mails SET headers_known = 0, list_id = NULL, unsubscribe = NULL")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Records list headers by server location: `(uid, headers)`.
    pub async fn set_headers_of(&self, mailbox: &str, found: &[(u32, ListHeaders)]) -> Result<()> {
        let mut transaction = self.pool.begin().await?;
        for (uid, headers) in found {
            sqlx::query(
                "UPDATE mails SET list_id = ?3, unsubscribe = ?4, unsubscribe_post = ?5, \
                 dkim_domains = ?6, headers_known = 1 WHERE mailbox = ?1 AND uid = ?2",
            )
            .bind(mailbox)
            .bind(i64::from(*uid))
            .bind(&headers.list_id)
            .bind(&headers.unsubscribe)
            .bind(&headers.unsubscribe_post)
            .bind(&headers.dkim)
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::db::tests::{database_with, mail};
    use crate::models::Folder;

    async fn subjects(db: &Database, folder: Folder, query: &str) -> Vec<String> {
        db.list(folder, query)
            .await
            .unwrap()
            .into_iter()
            .map(|mail| mail.subject)
            .collect()
    }

    #[tokio::test]
    async fn snoozed_mail_leaves_the_inbox_and_comes_back_on_top_unread() {
        let db = database_with(&[
            mail(Folder::Inbox, "Neu", 1),
            mail(Folder::Inbox, "Alt", 50),
        ])
        .await;
        let old = db.list(Folder::Inbox, "").await.unwrap()[1].id;
        db.mark_read(old).await.unwrap();
        let now = Local::now();
        db.snooze(&[old], now + Duration::hours(2)).await.unwrap();
        assert_eq!(subjects(&db, Folder::Inbox, "").await, ["Neu"]);
        assert_eq!(subjects(&db, Folder::Inbox, "is:snoozed").await, ["Alt"]);

        assert!(
            db.wake_due(now, "me@example.com").await.unwrap().is_empty(),
            "not yet"
        );
        let back = db
            .wake_due(now + Duration::hours(3), "me@example.com")
            .await
            .unwrap();
        assert_eq!(back, ["Alt"]);
        let inbox = db.list(Folder::Inbox, "").await.unwrap();
        assert_eq!(inbox[0].subject, "Alt", "on top");
        assert!(inbox[0].unread);
    }

    #[tokio::test]
    async fn reminders_bring_unanswered_conversations_back() {
        let mut sent = mail(Folder::Sent, "Angebot", 30);
        sent.from = crate::models::Contact::new("Me", "me@example.com");
        let db = database_with(&[sent, mail(Folder::Archive, "Rechnung", 40)]).await;
        let offer = db.list(Folder::Sent, "").await.unwrap()[0].id;
        let invoice = db.list(Folder::Archive, "").await.unwrap()[0].id;
        let now = Local::now();
        db.set_reminder(offer, now + Duration::days(3))
            .await
            .unwrap();
        db.set_reminder(invoice, now + Duration::days(3))
            .await
            .unwrap();
        let back = db
            .wake_due(now + Duration::days(4), "me@example.com")
            .await
            .unwrap();
        assert_eq!(back.len(), 2);
        // The archived mail is back in the inbox; the sent one shows there
        // until it is dismissed.
        let mut inbox = subjects(&db, Folder::Inbox, "").await;
        inbox.sort();
        assert_eq!(inbox, ["Angebot", "Rechnung"]);
        assert_eq!(subjects(&db, Folder::Sent, "").await, ["Angebot"]);
        db.dismiss_reminded(offer).await.unwrap();
        assert_eq!(subjects(&db, Folder::Inbox, "").await, ["Rechnung"]);
    }

    #[tokio::test]
    async fn a_reply_cancels_the_reminder() {
        let db = database_with(&[mail(Folder::Inbox, "Frage", 30)]).await;
        let question = db.list(Folder::Inbox, "").await.unwrap()[0].id;
        let now = Local::now();
        db.set_reminder(question, now + Duration::days(1))
            .await
            .unwrap();
        // A reply from someone else, newer than when the reminder was set.
        let mut reply = mail(Folder::Inbox, "Re: Frage", 0);
        reply.date = now + Duration::hours(1);
        db.insert(&[reply]).await.unwrap();
        let replied = db.list(Folder::Inbox, "re").await.unwrap()[0].id;
        db.group(&[question, replied]).await.unwrap();
        let back = db
            .wake_due(now + Duration::days(2), "me@example.com")
            .await
            .unwrap();
        assert!(back.is_empty(), "answered: no reminder");
    }

    #[tokio::test]
    async fn newsletters_and_personal_mail_split() {
        let db = database_with(&[
            mail(Folder::Inbox, "Newsletter", 1),
            mail(Folder::Inbox, "Persönlich", 2),
        ])
        .await;
        let newsletter = db.list(Folder::Inbox, "").await.unwrap()[0].id;
        db.set_headers(
            newsletter,
            &ListHeaders {
                unsubscribe: Some("<https://example.com/u>".into()),
                ..ListHeaders::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            subjects(&db, Folder::Inbox, "is:newsletter").await,
            ["Newsletter"]
        );
        assert_eq!(
            subjects(&db, Folder::Inbox, "is:personal").await,
            ["Persönlich"]
        );
        let info = db.unsubscribe_info(newsletter).await.unwrap().unwrap();
        assert!(info.known && !info.on_server);
        assert_eq!(
            info.headers.unsubscribe.as_deref(),
            Some("<https://example.com/u>")
        );
    }
}
