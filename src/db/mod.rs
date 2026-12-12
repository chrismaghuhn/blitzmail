//! Local mail cache: SQLite (via sqlx) with an FTS5 full-text index.
//!
//! The UI reads only from here, so scrolling and opening mails never wait on
//! the network. The sync engine will write into the same tables; triggers keep
//! the search index up to date whoever writes (see `migrations/`).

mod attachments;
mod bodies;
mod inbox_zero;
mod outbox;
mod search;
mod sent;
mod storage;
mod sync_store;
mod threads;

pub use attachments::AttachmentSource;
pub use bodies::MailContent;
pub use inbox_zero::UnsubscribeInfo;
pub use outbox::{DraftId, Outgoing, OutgoingId, OutgoingState, SavedDraft};
pub use storage::{Pending, Storage};
pub use sync_store::{ChangeKind, PendingChange, SyncedMail};

use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use chrono::{DateTime, Local, TimeZone};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{QueryBuilder, Sqlite};

use crate::models::{
    Contact, Folder, FolderCounts, MailId, MailSummary, Member, NewMail, preview_of,
};
use search::{Scope, Search};

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!();

/// Length of the stored one-line preview.
const PREVIEW_CHARS: usize = 140;

#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// Opens (or creates) the cache file and brings its schema up to date.
    pub async fn open(path: &Path) -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        Self::migrate(pool).await
    }

    /// A private in-memory database, for tests.
    #[cfg(test)]
    pub async fn open_in_memory() -> Result<Self> {
        let options = SqliteConnectOptions::new().in_memory(true);
        // Each connection would get its own in-memory database: keep exactly one.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(options)
            .await?;
        Self::migrate(pool).await
    }

    async fn migrate(pool: SqlitePool) -> Result<Self> {
        MIGRATOR
            .run(&pool)
            .await
            .context("updating the database schema")?;
        Ok(Self { pool })
    }

    /// Stores mails in one transaction. The search index follows via triggers.
    pub async fn insert(&self, mails: &[NewMail]) -> Result<()> {
        // 9 columns per row keeps a statement well below SQLite's variable limit.
        const ROWS_PER_STATEMENT: usize = 500;

        let mut transaction = self.pool.begin().await?;
        for chunk in mails.chunks(ROWS_PER_STATEMENT) {
            let mut insert = QueryBuilder::<Sqlite>::new(
                "INSERT INTO mails \
                 (folder, from_name, from_email, recipients, subject, preview, body, date, unread) ",
            );
            insert.push_values(chunk, |mut row, mail| {
                row.push_bind(mail.folder.key())
                    .push_bind(mail.from.name.clone())
                    .push_bind(mail.from.email.clone())
                    .push_bind(encode_contacts(&mail.to))
                    .push_bind(mail.subject.clone())
                    .push_bind(preview_of(&mail.body, PREVIEW_CHARS))
                    .push_bind(mail.body.clone())
                    .push_bind(mail.date.timestamp())
                    .push_bind(mail.unread);
            });
            insert.build().execute(&mut *transaction).await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    /// Number of cached mails across all folders.
    pub async fn count(&self) -> Result<usize> {
        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM mails")
            .fetch_one(&self.pool)
            .await?;
        Ok(count as usize)
    }

    /// Ids of the mails in `folder` that match `query`, newest first. An empty
    /// query (or one without letters or digits) lists the whole folder. Only
    /// ids: the list fetches [`Self::summaries`] for the rows it shows.
    pub async fn list_ids(&self, folder: Folder, query: &str) -> Result<Vec<MailId>> {
        let search = Search::parse(query);
        let folder = match search.scope {
            None => Some(folder),
            Some(Scope::Folder(folder)) => Some(folder),
            Some(Scope::All) => None,
        };
        // Snoozed mail is out of every list but its own (`is:snoozed`).
        let snoozed = if search.snoozed == Some(true) {
            " AND m.snoozed_until IS NOT NULL"
        } else {
            " AND m.snoozed_until IS NULL"
        };
        // One row per conversation: its newest matching mail. Mails of their
        // own conversation (most) come straight from an index; only real
        // conversations are grouped.
        let mut sql =
            QueryBuilder::<Sqlite>::new("SELECT id FROM (SELECT m.id, m.sort_date FROM mails m ");
        push_filters(&mut sql, &search, folder);
        sql.push(" AND m.thread_id IS NULL").push(snoozed).push(
            " UNION ALL SELECT id, sort_date FROM (SELECT m.id, m.sort_date, \
                 ROW_NUMBER() OVER (PARTITION BY m.thread_id ORDER BY m.sort_date DESC, m.id DESC) \
                 AS place FROM mails m ",
        );
        push_filters(&mut sql, &search, folder);
        sql.push(" AND m.thread_id IS NOT NULL")
            .push(snoozed)
            .push(") WHERE place = 1");
        // Reminders that came due without a reply show in the inbox, even
        // for a conversation that lives in Sent.
        if folder == Some(Folder::Inbox) && search.snoozed != Some(true) {
            sql.push(" UNION ALL SELECT m.id, m.sort_date FROM mails m ");
            push_filters(&mut sql, &search, None);
            sql.push(" AND m.reminded = 1 AND m.folder != 'inbox'");
        }
        sql.push(") ORDER BY sort_date DESC, id DESC");
        let ids: Vec<i64> = sql.build_query_scalar().fetch_all(&self.pool).await?;
        Ok(ids.into_iter().map(MailId).collect())
    }

    /// The list rows of the given mails, in no particular order. Unknown ids
    /// are left out.
    pub async fn summaries(&self, ids: &[MailId]) -> Result<Vec<MailSummary>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = QueryBuilder::<Sqlite>::new(
            "SELECT id, folder, from_name, from_email, recipients, subject, preview, date, unread, \
             flagged, has_attachments, thread_id, reminded FROM mails WHERE id IN (",
        );
        let mut list = query.separated(", ");
        for id in ids {
            list.push_bind(id.0);
        }
        list.push_unseparated(")");
        let rows: Vec<SummaryRow> = query.build_query_as().fetch_all(&self.pool).await?;
        let keys: Vec<i64> = rows.iter().map(SummaryRow::thread_key).collect();
        let mut summaries = rows
            .into_iter()
            .map(SummaryRow::into_summary)
            .collect::<Result<Vec<_>>>()?;
        self.add_threads(&mut summaries, &keys).await?;
        Ok(summaries)
    }

    /// [`Self::list_ids`] plus their summaries, in list order. For tests.
    #[cfg(test)]
    pub async fn list(&self, folder: Folder, query: &str) -> Result<Vec<MailSummary>> {
        let ids = self.list_ids(folder, query).await?;
        let order: std::collections::HashMap<MailId, usize> =
            ids.iter().enumerate().map(|(ix, id)| (*id, ix)).collect();
        let mut summaries = self.summaries(&ids).await?;
        summaries.sort_by_key(|summary| order[&summary.id]);
        Ok(summaries)
    }

    /// Bodies of the given mails; unknown ids are left out.
    #[cfg(test)]
    pub async fn bodies(&self, ids: &[MailId]) -> Result<Vec<(MailId, String)>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut query = QueryBuilder::<Sqlite>::new("SELECT id, body FROM mails WHERE id IN (");
        let mut list = query.separated(", ");
        for id in ids {
            list.push_bind(id.0);
        }
        list.push_unseparated(")");
        let rows: Vec<(i64, String)> = query.build_query_as().fetch_all(&self.pool).await?;
        Ok(rows
            .into_iter()
            .map(|(id, body)| (MailId(id), body))
            .collect())
    }

    pub async fn counts(&self) -> Result<[FolderCounts; Folder::ALL.len()]> {
        let rows: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT folder, COUNT(*), COALESCE(SUM(unread), 0) FROM mails GROUP BY folder",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut counts = [FolderCounts::default(); Folder::ALL.len()];
        for (key, total, unread) in rows {
            let folder = parse_folder(&key)?;
            counts[folder.index()] = FolderCounts {
                total: total as usize,
                unread: unread as usize,
            };
        }
        Ok(counts)
    }

    /// Moves a mail to another folder. `false` if it is unknown or already
    /// there. For a mail from the server, the move is queued for the sync.
    pub async fn move_to(&self, id: MailId, folder: Folder) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        // Moved, a mail is neither snoozed nor a reminder any more.
        let moved = sqlx::query(
            "UPDATE mails SET folder = ?1, snoozed_until = NULL, reminded = 0 \
             WHERE id = ?2 AND folder <> ?1",
        )
        .bind(folder.key())
        .bind(id.0)
        .execute(&mut *transaction)
        .await?
        .rows_affected()
            == 1;
        if moved {
            queue_change(&mut transaction, id, "move").await?;
        }
        transaction.commit().await?;
        Ok(moved)
    }

    /// Marks a mail as read. `false` if it is unknown or already read. For a
    /// mail from the server, the flag is queued for the sync.
    pub async fn mark_read(&self, id: MailId) -> Result<bool> {
        self.set_unread(id, false).await
    }

    /// Marks a mail read or unread. Returns whether that changed anything.
    pub async fn set_unread(&self, id: MailId, unread: bool) -> Result<bool> {
        self.set_flag(id, "unread", unread).await
    }

    /// Stars a mail or takes the star away. Returns whether that changed anything.
    pub async fn set_flagged(&self, id: MailId, flagged: bool) -> Result<bool> {
        self.set_flag(id, "flagged", flagged).await
    }

    /// Sets the 0/1 column `column` and queues the flags for the server.
    async fn set_flag(&self, id: MailId, column: &'static str, value: bool) -> Result<bool> {
        let mut transaction = self.pool.begin().await?;
        let mut update = QueryBuilder::<Sqlite>::new("UPDATE mails SET ");
        update
            .push(column)
            .push(" = ")
            .push_bind(value)
            .push(" WHERE id = ")
            .push_bind(id.0)
            .push(" AND ")
            .push(column)
            .push(" <> ")
            .push_bind(value);
        let changed = update
            .build()
            .execute(&mut *transaction)
            .await?
            .rows_affected()
            == 1;
        if changed {
            queue_change(&mut transaction, id, "flags").await?;
        }
        transaction.commit().await?;
        Ok(changed)
    }
}

/// Queues a change for the sync engine, unless the mail exists only here
/// (demo mail) or the same change is already waiting.
async fn queue_change(
    transaction: &mut sqlx::Transaction<'_, Sqlite>,
    id: MailId,
    change: &'static str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO pending_changes (mail_id, change) \
         SELECT id, ?2 FROM mails WHERE id = ?1 AND mailbox IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM pending_changes WHERE mail_id = ?1 AND change = ?2)",
    )
    .bind(id.0)
    .bind(change)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// `[JOIN fts] WHERE …` for a search, for mails `m`.
fn push_filters(sql: &mut QueryBuilder<Sqlite>, search: &Search, folder: Option<Folder>) {
    match &search.fts {
        Some(fts) => {
            sql.push("JOIN mails_fts f ON f.rowid = m.id WHERE mails_fts MATCH ")
                .push_bind(fts.clone());
        }
        None => {
            sql.push("WHERE 1 = 1");
        }
    }
    if let Some(folder) = folder {
        sql.push(" AND m.folder = ").push_bind(folder.key());
    }
    if let Some(unread) = search.unread {
        sql.push(" AND m.unread = ").push_bind(unread);
    }
    if let Some(starred) = search.starred {
        sql.push(" AND m.flagged = ").push_bind(starred);
    }
    if let Some(attachments) = search.attachments {
        sql.push(" AND m.has_attachments = ").push_bind(attachments);
    }
    match search.newsletter {
        Some(true) => {
            sql.push(" AND (m.list_id IS NOT NULL OR m.unsubscribe IS NOT NULL)");
        }
        Some(false) => {
            sql.push(" AND m.list_id IS NULL AND m.unsubscribe IS NULL");
        }
        None => {}
    }
    if let Some(before) = search.before {
        sql.push(" AND m.date < ").push_bind(before);
    }
    if let Some(after) = search.after {
        sql.push(" AND m.date >= ").push_bind(after);
    }
}

#[derive(sqlx::FromRow)]
struct SummaryRow {
    id: i64,
    folder: String,
    from_name: String,
    from_email: String,
    recipients: String,
    subject: String,
    preview: String,
    date: i64,
    unread: bool,
    flagged: bool,
    has_attachments: bool,
    thread_id: Option<i64>,
    reminded: bool,
}

impl SummaryRow {
    fn thread_key(&self) -> i64 {
        self.thread_id.unwrap_or(self.id)
    }

    fn into_summary(self) -> Result<MailSummary> {
        Ok(MailSummary {
            members: vec![Member {
                id: MailId(self.id),
                unread: self.unread,
                flagged: self.flagged,
            }],
            thread_size: 1,
            reminded: self.reminded,
            id: MailId(self.id),
            folder: parse_folder(&self.folder)?,
            from: Contact::new(self.from_name, self.from_email),
            to: decode_contacts(&self.recipients),
            subject: self.subject,
            preview: self.preview,
            date: local_time(self.date),
            unread: self.unread,
            flagged: self.flagged,
            has_attachments: self.has_attachments,
        })
    }
}

fn parse_folder(key: &str) -> Result<Folder> {
    Folder::from_key(key).ok_or_else(|| anyhow!("unknown folder {key:?} in the database"))
}

fn local_time(timestamp: i64) -> DateTime<Local> {
    Local
        .timestamp_opt(timestamp, 0)
        .single()
        .unwrap_or_else(|| DateTime::UNIX_EPOCH.with_timezone(&Local))
}

const UNIT_SEPARATOR: char = '\u{1f}';
const RECORD_SEPARATOR: char = '\u{1e}';

/// Encodes recipients for the `recipients` column: `name<US>email` entries
/// joined by `<RS>`. Both separators are control characters, which never occur
/// in decoded header values (and are stripped here just in case).
fn encode_contacts(contacts: &[Contact]) -> String {
    let clean = |text: &str| text.replace([UNIT_SEPARATOR, RECORD_SEPARATOR], " ");
    contacts
        .iter()
        .map(|contact| {
            format!(
                "{}{UNIT_SEPARATOR}{}",
                clean(&contact.name),
                clean(&contact.email)
            )
        })
        .collect::<Vec<_>>()
        .join(&RECORD_SEPARATOR.to_string())
}

fn decode_contacts(text: &str) -> Vec<Contact> {
    text.split(RECORD_SEPARATOR)
        .filter(|entry| !entry.is_empty())
        .map(|entry| match entry.split_once(UNIT_SEPARATOR) {
            Some((name, email)) => Contact::new(name, email),
            None => Contact::new("", entry),
        })
        .collect()
}

/// Message-IDs for the `refs` column, separated by spaces; `None` for none.
fn encode_references(references: &[String]) -> Option<String> {
    let ids: Vec<&str> = references
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty() && !id.contains(char::is_whitespace))
        .collect();
    (!ids.is_empty()).then(|| ids.join(" "))
}

fn decode_references(text: Option<&str>) -> Vec<String> {
    text.unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) use super::attachments::tests::{logo, pdf};

    use chrono::{Duration, Local};

    use super::*;

    /// A received mail `minutes_ago` minutes old.
    pub(crate) fn mail(folder: Folder, subject: &str, minutes_ago: i64) -> NewMail {
        NewMail {
            folder,
            from: Contact::new("Lena Hoffmann", "lena@example.com"),
            to: vec![Contact::new("Me", "me@example.com")],
            subject: subject.to_string(),
            body: format!("Body of {subject}"),
            date: Local::now() - Duration::minutes(minutes_ago),
            unread: true,
        }
    }

    pub(crate) async fn database_with(mails: &[NewMail]) -> Database {
        let db = Database::open_in_memory().await.unwrap();
        db.insert(mails).await.unwrap();
        db
    }

    fn subjects(summaries: &[MailSummary]) -> Vec<&str> {
        summaries
            .iter()
            .map(|summary| summary.subject.as_str())
            .collect()
    }

    #[tokio::test]
    async fn lists_folders_newest_first() {
        let db = database_with(&[
            mail(Folder::Inbox, "older", 30),
            mail(Folder::Inbox, "newer", 10),
            mail(Folder::Archive, "archived", 5),
        ])
        .await;

        let inbox = db.list(Folder::Inbox, "").await.unwrap();
        assert_eq!(subjects(&inbox), ["newer", "older"]);
        assert_eq!(
            inbox[0].from,
            Contact::new("Lena Hoffmann", "lena@example.com")
        );
        assert_eq!(inbox[0].to, [Contact::new("Me", "me@example.com")]);
        assert_eq!(inbox[0].preview, "Body of newer");
        assert!(inbox[0].unread);
        assert!(db.list(Folder::Sent, "").await.unwrap().is_empty());
        assert_eq!(db.count().await.unwrap(), 3);
    }

    #[tokio::test]
    async fn search_matches_word_prefixes_case_and_accent_insensitively() {
        let mut from_mueller = mail(Folder::Inbox, "Angebot", 1);
        from_mueller.from = Contact::new("Jörg Müller", "joerg@example.com");
        let db = database_with(&[
            mail(Folder::Inbox, "Rechnung Dezember", 2),
            mail(Folder::Inbox, "Rechnung November", 3),
            mail(Folder::Archive, "Rechnung Oktober", 4),
            from_mueller,
        ])
        .await;

        let search = async |query: &str| {
            let rows = db.list(Folder::Inbox, query).await.unwrap();
            subjects(&rows)
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            search("rech").await,
            ["Rechnung Dezember", "Rechnung November"]
        );
        assert_eq!(search("RECHNUNG dez").await, ["Rechnung Dezember"]);
        assert_eq!(search("muller").await, ["Angebot"]);
        assert_eq!(search("joerg@example").await, ["Angebot"]);
        assert_eq!(search("body of angebot").await, ["Angebot"]);
        assert!(search("oktober").await.is_empty(), "other folders stay out");
        assert!(search("gibt es nicht").await.is_empty());
        // FTS5 syntax in the input is taken literally instead of failing.
        assert!(search("\"AND OR* NEAR(").await.is_empty());
        assert_eq!(search("- !").await.len(), 3, "no searchable words");
    }

    #[tokio::test]
    async fn index_follows_deletes() {
        let db = database_with(&[mail(Folder::Inbox, "Mittagessen", 1)]).await;
        let indexed = async || {
            let (count,): (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM mails_fts WHERE mails_fts MATCH 'mittag*'")
                    .fetch_one(&db.pool)
                    .await
                    .unwrap();
            count
        };
        assert_eq!(indexed().await, 1);
        sqlx::query("DELETE FROM mails")
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            indexed().await,
            0,
            "the delete trigger removes the index entry"
        );
    }

    #[tokio::test]
    async fn moves_and_read_flags_update_counts() {
        let db = database_with(&[mail(Folder::Inbox, "a", 2), mail(Folder::Inbox, "b", 1)]).await;
        let inbox = db.list(Folder::Inbox, "").await.unwrap();
        let (b, a) = (inbox[0].id, inbox[1].id);

        assert!(db.mark_read(a).await.unwrap());
        assert!(!db.mark_read(a).await.unwrap());
        assert!(db.move_to(b, Folder::Archive).await.unwrap());
        assert!(!db.move_to(b, Folder::Archive).await.unwrap());

        let counts = db.counts().await.unwrap();
        assert_eq!(
            counts[Folder::Inbox.index()],
            FolderCounts {
                total: 1,
                unread: 0
            }
        );
        assert_eq!(
            counts[Folder::Archive.index()],
            FolderCounts {
                total: 1,
                unread: 1
            }
        );
        assert_eq!(counts[Folder::Trash.index()], FolderCounts::default());
        // The search index keeps working after a move.
        let archived = db.list(Folder::Archive, "body").await.unwrap();
        assert_eq!(subjects(&archived), ["b"]);
    }

    #[tokio::test]
    async fn loads_bodies_by_id() {
        let db = database_with(&[mail(Folder::Inbox, "a", 2), mail(Folder::Sent, "b", 1)]).await;
        let inbox = db.list(Folder::Inbox, "").await.unwrap()[0].id;
        let sent = db.list(Folder::Sent, "").await.unwrap()[0].id;

        let mut bodies = db.bodies(&[sent, inbox, MailId(999)]).await.unwrap();
        bodies.sort();
        assert_eq!(
            bodies,
            [
                (inbox, "Body of a".to_string()),
                (sent, "Body of b".to_string())
            ]
        );
        assert!(db.bodies(&[]).await.unwrap().is_empty());
    }

    #[test]
    fn contacts_survive_the_round_trip() {
        let contacts = vec![
            Contact::new("Lena Hoffmann", "lena@example.com"),
            Contact::new("", "noreply@example.com"),
            Contact::new("Odd\u{1e}Name", "odd@example.com"),
        ];
        let decoded = decode_contacts(&encode_contacts(&contacts));
        assert_eq!(decoded[..2], contacts[..2]);
        assert_eq!(decoded[2], Contact::new("Odd Name", "odd@example.com"));
        assert!(decode_contacts("").is_empty());
    }

    #[tokio::test]
    async fn search_operators_narrow_the_list() {
        let noon = |y, m, d| Local.with_ymd_and_hms(y, m, d, 12, 0, 0).unwrap();
        let angebot = NewMail {
            from: Contact::new("Anna Schmidt", "anna@example.org"),
            date: noon(2026, 1, 15),
            ..mail(Folder::Inbox, "Angebot Küche", 0)
        };
        let rechnung = NewMail {
            to: vec![Contact::new("Max Mustermann", "max@example.com")],
            date: noon(2025, 12, 20),
            unread: false,
            ..mail(Folder::Inbox, "Rechnung Januar", 0)
        };
        let alt = NewMail {
            date: noon(2025, 6, 1),
            ..mail(Folder::Archive, "Alte Rechnung", 0)
        };
        let db = database_with(&[angebot, rechnung, alt]).await;
        let inbox = async |query: &str| -> Vec<String> {
            let rows = db.list(Folder::Inbox, query).await.unwrap();
            rows.into_iter().map(|row| row.subject).collect()
        };

        assert_eq!(inbox("from:anna").await, ["Angebot Küche"]);
        assert_eq!(inbox("from:anna@example.org").await, ["Angebot Küche"]);
        assert_eq!(inbox("to:mustermann").await, ["Rechnung Januar"]);
        assert_eq!(inbox("subject:rech").await, ["Rechnung Januar"]);
        assert_eq!(inbox("is:unread").await, ["Angebot Küche"]);
        assert_eq!(inbox("is:read").await, ["Rechnung Januar"]);
        assert_eq!(inbox("before:2026-01-01").await, ["Rechnung Januar"]);
        assert_eq!(inbox("after:15.1.2026").await, ["Angebot Küche"]);
        assert_eq!(inbox("in:archive").await, ["Alte Rechnung"]);
        assert_eq!(
            inbox("rechnung in:all").await,
            ["Rechnung Januar", "Alte Rechnung"]
        );
        assert!(inbox("is:starred").await.is_empty());

        let angebot = db.list(Folder::Inbox, "angebot").await.unwrap()[0].id;
        assert!(db.set_flagged(angebot, true).await.unwrap());
        assert!(!db.set_flagged(angebot, true).await.unwrap(), "no change");
        assert_eq!(inbox("is:starred").await, ["Angebot Küche"]);
        assert!(db.summaries(&[angebot]).await.unwrap()[0].flagged);
    }

    #[tokio::test]
    async fn file_database_keeps_data_across_reopens() {
        let dir = std::env::temp_dir().join(format!("blitzmail-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("reopen.sqlite");
        let _ = std::fs::remove_file(&path);

        let db = Database::open(&path).await.unwrap();
        db.insert(&[mail(Folder::Inbox, "persisted", 1)])
            .await
            .unwrap();
        db.pool.close().await;

        let reopened = Database::open(&path).await.unwrap();
        let inbox = reopened.list(Folder::Inbox, "persisted").await.unwrap();
        assert_eq!(subjects(&inbox), ["persisted"]);
        reopened.pool.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Rough timings for a 50,000-mail cache on disk. Run with
    /// `cargo test --release -- --ignored --nocapture timings`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "benchmark"]
    async fn timings_for_50k_mails() {
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("blitzmail-bench-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(&dir.join("bench.sqlite")).await.unwrap();

        let start = Instant::now();
        let mails = crate::models::mock::generate(50_000);
        println!("generate 50k mails      {:>9.1?}", start.elapsed());
        let start = Instant::now();
        db.insert(&mails).await.unwrap();
        println!("insert + index them     {:>9.1?}", start.elapsed());

        // What a list load does: all ids, plus the summaries of a first page.
        for (label, query) in [
            ("load inbox", ""),
            ("inbox, people only", "is:personal"),
            ("search \"rechnung\"", "rechnung"),
            ("search \"re\"", "re"),
            ("search \"zzz\"", "zzz"),
        ] {
            let start = Instant::now();
            let ids = db.list_ids(Folder::Inbox, query).await.unwrap();
            let page = db.summaries(&ids[..ids.len().min(100)]).await.unwrap();
            println!(
                "{label:<22}  {:>9.1?}  {} ids, {} summaries",
                start.elapsed(),
                ids.len(),
                page.len()
            );
        }
        let ids = db.list_ids(Folder::Inbox, "").await.unwrap();
        let start = Instant::now();
        db.summaries(&ids).await.unwrap();
        println!(
            "all inbox summaries     {:>9.1?}  (not done anymore)",
            start.elapsed()
        );
        let start = Instant::now();
        db.counts().await.unwrap();
        println!("folder counts           {:>9.1?}", start.elapsed());
        let start = Instant::now();
        db.bodies(&ids[..4]).await.unwrap();
        println!("4 bodies                {:>9.1?}", start.elapsed());

        db.pool.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
