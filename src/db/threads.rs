//! Conversations. A mail joins the conversation of a mail it refers to
//! (References, In-Reply-To), of a mail referring to it (a reply that came
//! first), or of a copy of it (same Message-ID, e.g. in Sent and the
//! archive); conversations it connects become one. The thread id is the id
//! of one of its mails; NULL means a conversation of its own.

use std::collections::HashMap;

use anyhow::Result;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::{Database, SummaryRow, decode_references};
use crate::models::{Folder, MailId, MailSummary, Member};

/// The thread key of a mail row.
pub(super) const THREAD_KEY: &str = "COALESCE(m.thread_id, m.id)";

/// Puts a just stored mail into its conversation (see the module docs).
pub(super) async fn join_thread(
    connection: &mut SqliteConnection,
    id: MailId,
    message_id: Option<&str>,
    references: &[String],
) -> Result<()> {
    for reference in references {
        sqlx::query("INSERT INTO mail_refs (mail_id, message_id) VALUES (?1, ?2)")
            .bind(id.0)
            .bind(reference)
            .execute(&mut *connection)
            .await?;
    }
    let mut keys: Vec<i64> = Vec::new();
    if !references.is_empty() {
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT DISTINCT COALESCE(thread_id, id) FROM mails WHERE id != ",
        );
        query.push_bind(id.0).push(" AND message_id IN (");
        let mut list = query.separated(", ");
        for reference in references {
            list.push_bind(reference);
        }
        list.push_unseparated(")");
        keys.extend(
            query
                .build_query_scalar::<i64>()
                .fetch_all(&mut *connection)
                .await?,
        );
    }
    if let Some(message_id) = message_id {
        let replies: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT COALESCE(m.thread_id, m.id) FROM mail_refs r \
             JOIN mails m ON m.id = r.mail_id WHERE r.message_id = ?1 AND m.id != ?2 \
             UNION SELECT COALESCE(thread_id, id) FROM mails WHERE message_id = ?1 AND id != ?2",
        )
        .bind(message_id)
        .bind(id.0)
        .fetch_all(&mut *connection)
        .await?;
        keys.extend(replies);
    }
    keys.sort_unstable();
    keys.dedup();
    let Some(&target) = keys.first() else {
        return Ok(());
    };
    // Every mail of a conversation of several has a thread id (the list
    // takes NULL for "alone"), the first one too.
    sqlx::query("UPDATE mails SET thread_id = ?2 WHERE id = ?1 OR (id = ?2 AND thread_id IS NULL)")
        .bind(id.0)
        .bind(target)
        .execute(&mut *connection)
        .await?;
    for &other in &keys[1..] {
        sqlx::query("UPDATE mails SET thread_id = ?1 WHERE thread_id = ?2 OR id = ?2")
            .bind(target)
            .bind(other)
            .execute(&mut *connection)
            .await?;
    }
    // New mail wakes a snoozed conversation and ends a due reminder's stay
    // in the inbox list.
    sqlx::query(
        "UPDATE mails SET snoozed_until = NULL, reminded = 0 WHERE thread_id = ?1 AND id != ?2 \
         AND (snoozed_until IS NOT NULL OR reminded = 1)",
    )
    .bind(target)
    .bind(id.0)
    .execute(&mut *connection)
    .await?;
    Ok(())
}

impl Database {
    /// Groups mail cached before conversations existed, once: everything is
    /// read, grouped in memory and written back in one transaction, which
    /// holds back the sync meanwhile. Returns how many mails got a thread.
    pub async fn build_threads_once(&self) -> Result<usize> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let done: Option<String> =
            sqlx::query_scalar("SELECT value FROM meta WHERE key = 'threads_built'")
                .fetch_optional(&mut *transaction)
                .await?;
        if done.is_some() {
            return Ok(0);
        }
        let rows: Vec<(i64, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT id, message_id, refs FROM mails")
                .fetch_all(&mut *transaction)
                .await?;
        let mut groups = Groups::default();
        let mut by_message_id: HashMap<&str, i64> = HashMap::new();
        for (id, message_id, _) in &rows {
            groups.add(*id);
            if let Some(message_id) = message_id {
                match by_message_id.get(message_id.as_str()) {
                    Some(&first) => groups.join(first, *id),
                    None => {
                        by_message_id.insert(message_id, *id);
                    }
                }
            }
        }
        sqlx::query("DELETE FROM mail_refs")
            .execute(&mut *transaction)
            .await?;
        for (id, _, refs) in &rows {
            for reference in decode_references(refs.as_deref()) {
                if let Some(&other) = by_message_id.get(reference.as_str()) {
                    groups.join(*id, other);
                }
                sqlx::query("INSERT INTO mail_refs (mail_id, message_id) VALUES (?1, ?2)")
                    .bind(id)
                    .bind(&reference)
                    .execute(&mut *transaction)
                    .await?;
            }
        }
        let mut threaded = 0;
        for (id, _, _) in &rows {
            let root = groups.root(*id);
            let thread = (groups.size(root) > 1).then_some(groups.smallest(root));
            if thread.is_some() {
                threaded += 1;
            }
            sqlx::query("UPDATE mails SET thread_id = ?2 WHERE id = ?1")
                .bind(id)
                .bind(thread)
                .execute(&mut *transaction)
                .await?;
        }
        sqlx::query("INSERT INTO meta (key, value) VALUES ('threads_built', '1')")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(threaded)
    }

    /// All messages of a mail's conversation, oldest first. Trash only
    /// counts when the mail itself is there.
    pub async fn conversation(&self, id: MailId) -> Result<Vec<MailSummary>> {
        let rows: Vec<SummaryRow> = sqlx::query_as(
            "SELECT m.id, m.folder, m.from_name, m.from_email, m.recipients, m.subject, \
             m.preview, m.date, m.unread, m.flagged, m.has_attachments, m.thread_id, m.reminded \
             FROM mails m, mails me WHERE me.id = ?1 \
             AND (m.thread_id = COALESCE(me.thread_id, me.id) \
                  OR m.id = COALESCE(me.thread_id, me.id) OR m.id = me.id) \
             AND (m.folder != 'trash' OR me.folder = 'trash' OR m.id = me.id) \
             ORDER BY m.date, m.id",
        )
        .bind(id.0)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(SummaryRow::into_summary).collect()
    }

    /// Fills in the conversation of list rows: their members in the row's
    /// folder (newest first) and the conversation's size.
    pub(super) async fn add_threads(
        &self,
        summaries: &mut [MailSummary],
        keys: &[i64],
    ) -> Result<()> {
        // Every key: a row of its own conversation may still be the one
        // others point at. In chunks, below SQLite's variable limit.
        let mut by_key: HashMap<i64, Vec<(i64, String, bool, bool)>> = HashMap::new();
        for chunk in keys.chunks(4_000) {
            let mut query = QueryBuilder::<Sqlite>::new(format!(
                "SELECT m.id, {THREAD_KEY}, m.folder, m.unread, m.flagged FROM mails m \
                 WHERE m.thread_id IN ("
            ));
            let mut list = query.separated(", ");
            for key in chunk {
                list.push_bind(key);
            }
            list.push_unseparated(") OR m.id IN (");
            let mut list = query.separated(", ");
            for key in chunk {
                list.push_bind(key);
            }
            list.push_unseparated(") ORDER BY m.date DESC, m.id DESC");
            let rows: Vec<(i64, i64, String, bool, bool)> =
                query.build_query_as().fetch_all(&self.pool).await?;
            for (id, key, folder, unread, flagged) in rows {
                by_key
                    .entry(key)
                    .or_default()
                    .push((id, folder, unread, flagged));
            }
        }
        for (summary, key) in summaries.iter_mut().zip(keys) {
            let Some(mails) = by_key.get(key) else {
                continue;
            };
            let folder = summary.folder.key();
            summary.members = mails
                .iter()
                .filter(|(_, mail_folder, _, _)| mail_folder == folder)
                .map(|&(id, _, unread, flagged)| Member {
                    id: MailId(id),
                    unread,
                    flagged,
                })
                .collect();
            if summary.members.is_empty() {
                summary.members.push(Member {
                    id: summary.id,
                    unread: summary.unread,
                    flagged: summary.flagged,
                });
            }
            summary.thread_size = mails
                .iter()
                .filter(|(_, mail_folder, _, _)| {
                    mail_folder != Folder::Trash.key() || folder == Folder::Trash.key()
                })
                .count()
                .max(1);
            summary.unread = summary.members.iter().any(|member| member.unread);
            summary.flagged = summary.members.iter().any(|member| member.flagged);
        }
        Ok(())
    }

    /// Demo mode: mails with the same subject (replies included) form a
    /// conversation, so the demo shows some. Real mail is grouped by its
    /// references only.
    pub async fn thread_demo_by_subject(&self) -> Result<()> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let done: Option<String> =
            sqlx::query_scalar("SELECT value FROM meta WHERE key = 'threads_built'")
                .fetch_optional(&mut *transaction)
                .await?;
        if done.is_some() {
            return Ok(());
        }
        let rows: Vec<(i64, String)> = sqlx::query_as("SELECT id, subject FROM mails")
            .fetch_all(&mut *transaction)
            .await?;
        let mut first: HashMap<String, i64> = HashMap::new();
        for (id, subject) in rows {
            let key = crate::models::draft::base_subject(&subject).to_lowercase();
            match first.get(&key) {
                Some(&thread) => {
                    sqlx::query("UPDATE mails SET thread_id = ?2 WHERE id = ?1")
                        .bind(id)
                        .bind(thread)
                        .execute(&mut *transaction)
                        .await?;
                    sqlx::query("UPDATE mails SET thread_id = ?1 WHERE id = ?1")
                        .bind(thread)
                        .execute(&mut *transaction)
                        .await?;
                }
                None => {
                    first.insert(key, id);
                }
            }
        }
        // Newsletters for the split inbox: the demo senders that are lists.
        sqlx::query(
            "UPDATE mails SET list_id = '<' || from_email || '>', \
             unsubscribe = '<mailto:unsubscribe@example.org?subject=unsubscribe>', \
             headers_known = 1 \
             WHERE from_email IN ('newsletter@example.org', 'no-reply@example.com')",
        )
        .execute(&mut *transaction)
        .await?;
        sqlx::query("INSERT OR IGNORE INTO meta (key, value) VALUES ('threads_built', '1')")
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(())
    }
}

impl Database {
    /// Whether this cache belongs to the account `email`: marked so, or new
    /// (then it is marked), or an unmarked cache of an earlier version that
    /// holds that address's mail (then it is marked, too).
    pub async fn claim_for(&self, email: &str) -> Result<bool> {
        let owner: Option<String> =
            sqlx::query_scalar("SELECT value FROM meta WHERE key = 'account'")
                .fetch_optional(&self.pool)
                .await?;
        if let Some(owner) = owner {
            return Ok(owner.eq_ignore_ascii_case(email));
        }
        let theirs: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM mails) OR EXISTS (SELECT 1 FROM mails \
             WHERE lower(from_email) = lower(?1) OR lower(recipients) LIKE '%' || lower(?1) || '%')",
        )
        .bind(email)
        .fetch_one(&self.pool)
        .await?;
        if theirs {
            sqlx::query("INSERT OR REPLACE INTO meta (key, value) VALUES ('account', ?1)")
                .bind(email)
                .execute(&self.pool)
                .await?;
        }
        Ok(theirs)
    }

    /// Closes the connections (a cache that turned out to be another's).
    pub async fn close(&self) {
        self.pool.close().await;
    }
}

#[cfg(test)]
impl Database {
    /// Makes these mails one conversation.
    pub async fn group(&self, ids: &[MailId]) -> Result<()> {
        let first = ids.iter().map(|id| id.0).min().unwrap_or_default();
        for id in ids {
            sqlx::query("UPDATE mails SET thread_id = ?2 WHERE id = ?1")
                .bind(id.0)
                .bind(first)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }
}

/// Union-find over mail ids.
#[derive(Default)]
struct Groups {
    parent: HashMap<i64, i64>,
    size: HashMap<i64, usize>,
    smallest: HashMap<i64, i64>,
}

impl Groups {
    fn add(&mut self, id: i64) {
        self.parent.entry(id).or_insert(id);
        self.size.entry(id).or_insert(1);
        self.smallest.entry(id).or_insert(id);
    }

    fn root(&mut self, id: i64) -> i64 {
        let mut root = id;
        while let Some(&parent) = self.parent.get(&root) {
            if parent == root {
                break;
            }
            root = parent;
        }
        // Path compression.
        let mut node = id;
        while node != root {
            let next = self.parent[&node];
            self.parent.insert(node, root);
            node = next;
        }
        root
    }

    fn join(&mut self, a: i64, b: i64) {
        let (a, b) = (self.root(a), self.root(b));
        if a == b {
            return;
        }
        let (big, small) = if self.size[&a] >= self.size[&b] {
            (a, b)
        } else {
            (b, a)
        };
        self.parent.insert(small, big);
        let size = self.size[&big] + self.size[&small];
        self.size.insert(big, size);
        let smallest = self.smallest[&big].min(self.smallest[&small]);
        self.smallest.insert(big, smallest);
    }

    fn size(&self, root: i64) -> usize {
        self.size[&root]
    }

    fn smallest(&self, root: i64) -> i64 {
        self.smallest[&root]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SyncedMail;
    use crate::db::sync_store::tests::synced;

    fn reply(uid: u32, subject: &str, to: &[&str]) -> SyncedMail {
        let mut mail = synced(uid, subject, true);
        mail.references = to.iter().map(|id| id.to_string()).collect();
        mail
    }

    async fn store(db: &Database, mails: &[SyncedMail]) {
        db.store_synced("INBOX", Folder::Inbox, mails)
            .await
            .unwrap();
    }

    async fn rows(db: &Database) -> Vec<(String, usize, usize)> {
        db.list(Folder::Inbox, "")
            .await
            .unwrap()
            .into_iter()
            .map(|row| (row.subject, row.members.len(), row.thread_size))
            .collect()
    }

    #[tokio::test]
    async fn replies_join_their_conversation_in_any_order() {
        let db = Database::open_in_memory().await.unwrap();
        db.set_mailbox(Folder::Inbox, "INBOX", 7).await.unwrap();
        // A reply that arrives before the mail it answers, then that mail,
        // then a reply to the reply; and an unrelated mail.
        store(&db, &[reply(2, "Re: Plan", &["1@example.com"])]).await;
        store(
            &db,
            &[synced(1, "Plan", false), synced(5, "Anderes", false)],
        )
        .await;
        store(
            &db,
            &[reply(
                3,
                "Re: Re: Plan",
                &["1@example.com", "2@example.com"],
            )],
        )
        .await;
        let listed = rows(&db).await;
        // (In these fixtures a smaller uid is a newer mail.)
        assert_eq!(
            listed,
            [("Plan".to_string(), 3, 3), ("Anderes".to_string(), 1, 1)],
            "newest mail per conversation, members and size"
        );
        // The conversation, oldest first.
        let row = db.list(Folder::Inbox, "").await.unwrap()[0].clone();
        assert!(row.unread, "one of its mails is unread");
        let thread: Vec<String> = db
            .conversation(row.id)
            .await
            .unwrap()
            .into_iter()
            .map(|mail| mail.subject)
            .collect();
        assert_eq!(thread, ["Re: Re: Plan", "Re: Plan", "Plan"]);
        // Search finds a conversation by any of its mails.
        assert_eq!(
            db.list_ids(Folder::Inbox, "anderes").await.unwrap().len(),
            1
        );
        assert_eq!(db.list_ids(Folder::Inbox, "plan").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sent_replies_join_and_trash_stays_out() {
        let db = Database::open_in_memory().await.unwrap();
        db.set_mailbox(Folder::Inbox, "INBOX", 7).await.unwrap();
        store(&db, &[synced(1, "Frage", false)]).await;
        let mut answer = crate::db::tests::mail(Folder::Sent, "Re: Frage", 0);
        answer.date = chrono::Local::now();
        db.store_sent(
            &answer,
            "me1@example.com",
            &["1@example.com".to_string()],
            None,
            &[],
        )
        .await
        .unwrap();
        let row = db.list(Folder::Inbox, "").await.unwrap().remove(0);
        assert_eq!(
            (row.members.len(), row.thread_size),
            (1, 2),
            "the answer is in Sent"
        );
        let sent = db.list(Folder::Sent, "").await.unwrap().remove(0);
        assert_eq!(sent.thread_size, 2);
        let conversation = db.conversation(row.id).await.unwrap();
        assert_eq!(conversation.len(), 2);
        db.move_to(sent.id, Folder::Trash).await.unwrap();
        assert_eq!(db.conversation(row.id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn mail_cached_before_is_grouped_once() {
        let db = Database::open_in_memory().await.unwrap();
        db.set_mailbox(Folder::Inbox, "INBOX", 7).await.unwrap();
        store(
            &db,
            &[
                synced(1, "Plan", true),
                reply(2, "Re: Plan", &["1@example.com"]),
                synced(3, "Solo", true),
            ],
        )
        .await;
        // As an older version left it: no threads, no references table.
        sqlx::query("UPDATE mails SET thread_id = NULL")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM mail_refs")
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(rows(&db).await.len(), 3);
        assert_eq!(db.build_threads_once().await.unwrap(), 2);
        assert_eq!(rows(&db).await.len(), 2);
        assert_eq!(db.build_threads_once().await.unwrap(), 0, "only once");
        // A reply to the grouped conversation still finds it.
        store(&db, &[reply(4, "Re: Plan", &["2@example.com"])]).await;
        assert_eq!(
            rows(&db).await,
            [("Plan".to_string(), 3, 3), ("Solo".to_string(), 1, 1)]
        );
    }

    #[tokio::test]
    async fn caches_know_their_account() {
        let db = Database::open_in_memory().await.unwrap();
        assert!(
            db.claim_for("max@example.com").await.unwrap(),
            "new: claimed"
        );
        assert!(db.claim_for("MAX@example.com").await.unwrap());
        assert!(!db.claim_for("anna@example.com").await.unwrap());

        // An unmarked cache of an earlier version: only with that address's mail.
        let old =
            crate::db::tests::database_with(&[crate::db::tests::mail(Folder::Inbox, "x", 1)]).await;
        assert!(!old.claim_for("stranger@example.com").await.unwrap());
        assert!(
            old.claim_for("me@example.com").await.unwrap(),
            "addressed to it"
        );
    }

    #[test]
    fn groups_join_transitively() {
        let mut groups = Groups::default();
        for id in 1..=5 {
            groups.add(id);
        }
        groups.join(4, 2);
        groups.join(5, 4);
        let root = groups.root(5);
        assert_eq!(groups.root(2), root);
        assert_eq!((groups.size(root), groups.smallest(root)), (3, 2));
        assert_ne!(groups.root(1), root);
    }
}
