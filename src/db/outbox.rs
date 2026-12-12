//! The outbox (messages on their way out) and saved drafts.

use anyhow::{Context as _, Result};
use chrono::{DateTime, Local, TimeZone};

use super::Database;
use crate::models::draft::{Draft, DraftKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OutgoingId(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DraftId(pub i64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutgoingState {
    /// Goes out at `send_at`.
    Waiting,
    /// On its way to the server right now.
    Sending,
    /// Refused for good (or a password is needed): waits for the user.
    Failed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outgoing {
    pub id: OutgoingId,
    pub kind: DraftKind,
    pub draft: Draft,
    pub send_at: DateTime<Local>,
    pub attempts: u32,
    pub error: Option<String>,
    pub state: OutgoingState,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SavedDraft {
    pub id: DraftId,
    pub kind: DraftKind,
    pub draft: Draft,
    pub updated: DateTime<Local>,
}

type OutgoingRow = (i64, String, String, i64, i64, Option<String>, String);

fn outgoing_of(
    (id, kind, draft, send_at, attempts, error, state): OutgoingRow,
) -> Result<Outgoing> {
    Ok(Outgoing {
        id: OutgoingId(id),
        kind: serde_json::from_str(&kind).context("reading an outbox entry")?,
        draft: serde_json::from_str(&draft).context("reading an outbox entry")?,
        send_at: local(send_at),
        attempts: attempts as u32,
        error,
        state: match state.as_str() {
            "sending" => OutgoingState::Sending,
            "failed" => OutgoingState::Failed,
            _ => OutgoingState::Waiting,
        },
    })
}

fn local(seconds: i64) -> DateTime<Local> {
    Local
        .timestamp_opt(seconds, 0)
        .single()
        .unwrap_or_else(Local::now)
}

impl Database {
    /// Puts a message into the outbox, to go out at `send_at`.
    pub async fn enqueue(
        &self,
        kind: DraftKind,
        draft: &Draft,
        send_at: DateTime<Local>,
    ) -> Result<OutgoingId> {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO outbox (kind, draft, send_at, state) VALUES (?1, ?2, ?3, 'waiting') \
             RETURNING id",
        )
        .bind(serde_json::to_string(&kind)?)
        .bind(serde_json::to_string(draft)?)
        .bind(send_at.timestamp())
        .fetch_one(&self.pool)
        .await?;
        Ok(OutgoingId(id))
    }

    /// Everything in the outbox, soonest first.
    pub async fn outgoing(&self) -> Result<Vec<Outgoing>> {
        let rows: Vec<OutgoingRow> = sqlx::query_as(
            "SELECT id, kind, draft, send_at, attempts, error, state FROM outbox \
             ORDER BY send_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(outgoing_of).collect()
    }

    /// The waiting message that is due next.
    pub async fn next_outgoing(&self) -> Result<Option<Outgoing>> {
        let row: Option<OutgoingRow> = sqlx::query_as(
            "SELECT id, kind, draft, send_at, attempts, error, state FROM outbox \
             WHERE state = 'waiting' ORDER BY send_at, id LIMIT 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        row.map(outgoing_of).transpose()
    }

    /// Claims a waiting message for sending; `false` if it was taken back or
    /// is not due any more (moved later) meanwhile.
    pub async fn claim_outgoing(&self, id: OutgoingId, now: DateTime<Local>) -> Result<bool> {
        let claimed = sqlx::query(
            "UPDATE outbox SET state = 'sending' WHERE id = ?1 AND state = 'waiting' \
             AND send_at <= ?2",
        )
        .bind(id.0)
        .bind(now.timestamp())
        .execute(&self.pool)
        .await?;
        Ok(claimed.rows_affected() == 1)
    }

    /// Takes a message out of the outbox to edit it again; `None` if it is
    /// being sent (or gone) already.
    pub async fn take_outgoing(&self, id: OutgoingId) -> Result<Option<(DraftKind, Draft)>> {
        let row: Option<(String, String)> = sqlx::query_as(
            "DELETE FROM outbox WHERE id = ?1 AND state != 'sending' RETURNING kind, draft",
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?;
        row.map(|(kind, draft)| Ok((serde_json::from_str(&kind)?, serde_json::from_str(&draft)?)))
            .transpose()
    }

    /// Sent: gone from the outbox.
    pub async fn remove_outgoing(&self, id: OutgoingId) -> Result<()> {
        sqlx::query("DELETE FROM outbox WHERE id = ?1")
            .bind(id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// No connection: try again at `send_at`.
    pub async fn retry_outgoing(
        &self,
        id: OutgoingId,
        send_at: DateTime<Local>,
        error: &str,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE outbox SET state = 'waiting', send_at = ?2, attempts = attempts + 1, \
             error = ?3 WHERE id = ?1",
        )
        .bind(id.0)
        .bind(send_at.timestamp())
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Refused: waits for the user.
    pub async fn fail_outgoing(&self, id: OutgoingId, error: &str) -> Result<()> {
        sqlx::query(
            "UPDATE outbox SET state = 'failed', attempts = attempts + 1, error = ?2 WHERE id = ?1",
        )
        .bind(id.0)
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Sends a waiting or failed message now.
    pub async fn send_outgoing_now(&self, id: OutgoingId, now: DateTime<Local>) -> Result<()> {
        sqlx::query(
            "UPDATE outbox SET state = 'waiting', send_at = ?2 WHERE id = ?1 AND state != 'sending'",
        )
        .bind(id.0)
        .bind(now.timestamp())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// After a crash: messages left "sending" go out again.
    pub async fn resume_outgoing(&self) -> Result<()> {
        sqlx::query("UPDATE outbox SET state = 'waiting' WHERE state = 'sending'")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Saves a draft being written (a new one without `id`); returns its id.
    pub async fn save_draft(
        &self,
        id: Option<DraftId>,
        kind: DraftKind,
        draft: &Draft,
    ) -> Result<DraftId> {
        let now = Local::now().timestamp();
        let json = serde_json::to_string(draft)?;
        if let Some(id) = id {
            let updated = sqlx::query("UPDATE drafts SET draft = ?2, updated = ?3 WHERE id = ?1")
                .bind(id.0)
                .bind(&json)
                .bind(now)
                .execute(&self.pool)
                .await?;
            if updated.rows_affected() == 1 {
                return Ok(id);
            }
        }
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO drafts (kind, draft, updated) VALUES (?1, ?2, ?3) RETURNING id",
        )
        .bind(serde_json::to_string(&kind)?)
        .bind(json)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(DraftId(id))
    }

    pub async fn drafts(&self) -> Result<Vec<SavedDraft>> {
        let rows: Vec<(i64, String, String, i64)> =
            sqlx::query_as("SELECT id, kind, draft, updated FROM drafts ORDER BY updated DESC")
                .fetch_all(&self.pool)
                .await?;
        rows.into_iter()
            .map(|(id, kind, draft, updated)| {
                Ok(SavedDraft {
                    id: DraftId(id),
                    kind: serde_json::from_str(&kind)?,
                    draft: serde_json::from_str(&draft)?,
                    updated: local(updated),
                })
            })
            .collect()
    }

    pub async fn delete_draft(&self, id: DraftId) -> Result<()> {
        sqlx::query("DELETE FROM drafts WHERE id = ?1")
            .bind(id.0)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::models::attachment::AttachmentId;
    use crate::models::draft::DraftAttachment;

    fn draft() -> Draft {
        Draft {
            to: "anna@example.com".into(),
            subject: "Hallo".into(),
            body: "Text".into(),
            attachments: vec![DraftAttachment::Forwarded {
                id: AttachmentId(3),
                name: "a.pdf".into(),
                size: 10,
            }],
            ..Draft::default()
        }
    }

    #[tokio::test]
    async fn messages_wait_are_claimed_once_and_can_be_taken_back() {
        let db = Database::open_in_memory().await.unwrap();
        let now = Local::now();
        let later = db
            .enqueue(DraftKind::New, &draft(), now + Duration::hours(1))
            .await
            .unwrap();
        let soon = db.enqueue(DraftKind::Reply, &draft(), now).await.unwrap();
        let next = db.next_outgoing().await.unwrap().unwrap();
        assert_eq!((next.id, next.kind), (soon, DraftKind::Reply));
        assert_eq!(next.draft, draft(), "the draft survives the round trip");

        assert!(!db.claim_outgoing(later, now).await.unwrap(), "not due yet");
        assert!(db.claim_outgoing(soon, now).await.unwrap());
        assert!(!db.claim_outgoing(soon, now).await.unwrap(), "only once");
        assert_eq!(db.take_outgoing(soon).await.unwrap(), None, "being sent");

        assert_eq!(
            db.take_outgoing(later).await.unwrap(),
            Some((DraftKind::New, draft()))
        );
        db.retry_outgoing(soon, now, "no connection").await.unwrap();
        let retried = db.outgoing().await.unwrap().remove(0);
        assert_eq!(
            (retried.state, retried.attempts, retried.error.as_deref()),
            (OutgoingState::Waiting, 1, Some("no connection"))
        );
        db.fail_outgoing(soon, "refused").await.unwrap();
        assert_eq!(
            db.next_outgoing().await.unwrap(),
            None,
            "failed ones wait for the user"
        );
        db.send_outgoing_now(soon, now).await.unwrap();
        assert!(db.next_outgoing().await.unwrap().is_some());
        db.remove_outgoing(soon).await.unwrap();
        assert!(db.outgoing().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn drafts_save_update_and_go() {
        let db = Database::open_in_memory().await.unwrap();
        let id = db.save_draft(None, DraftKind::New, &draft()).await.unwrap();
        let mut changed = draft();
        changed.body = "Mehr Text".into();
        assert_eq!(
            db.save_draft(Some(id), DraftKind::New, &changed)
                .await
                .unwrap(),
            id
        );
        let saved = db.drafts().await.unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].draft.body, "Mehr Text");
        db.delete_draft(id).await.unwrap();
        assert!(db.drafts().await.unwrap().is_empty());
        // Saving a deleted draft makes a new one.
        assert_ne!(
            db.save_draft(Some(id), DraftKind::New, &draft())
                .await
                .unwrap(),
            id
        );
    }
}
