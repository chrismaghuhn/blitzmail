//! The outbox worker: sends what is due, one message after another. Every
//! message waits a few seconds first, so it can be taken back ("undo send");
//! some wait until a time the user chose ("send later"); one that found no
//! connection tries again later, soon at first, then every 15 minutes.
//! The queue lives in the database, so nothing is lost when BlitzMail quits.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Local};
use log::{info, warn};
use tokio::sync::{Notify, mpsc};

use super::{Mailer, SendError};
use crate::db::{Database, OutgoingId};
use crate::diagnostics::redact;

/// How long a message waits before it goes: the time to take it back.
pub const UNDO_DELAY: Duration = Duration::from_secs(10);
/// The longest wait between two tries without a connection.
const MAX_RETRY: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Debug, PartialEq)]
pub enum OutboxEvent {
    Sent {
        id: OutgoingId,
        subject: String,
        note: String,
    },
    /// No connection (or a server that can't take it now): tries again at
    /// `at`.
    Retrying {
        id: OutgoingId,
        subject: String,
        at: DateTime<Local>,
        reason: String,
    },
    /// Refused: the user has to look at it. `password`: the server wants a
    /// (different) password.
    Failed {
        id: OutgoingId,
        subject: String,
        reason: String,
        password: bool,
    },
}

/// Wakes the worker when the queue changed. Cheap to clone.
#[derive(Clone)]
pub struct Outbox {
    wake: Arc<Notify>,
    events: Arc<Mutex<Option<mpsc::UnboundedReceiver<OutboxEvent>>>>,
}

impl Outbox {
    /// Starts the worker on `runtime`.
    pub fn start(db: Database, mailer: Mailer, runtime: &tokio::runtime::Handle) -> Self {
        let wake = Arc::new(Notify::new());
        let (sender, events) = mpsc::unbounded_channel();
        runtime.spawn(run(db, mailer, wake.clone(), sender));
        Self {
            wake,
            events: Arc::new(Mutex::new(Some(events))),
        }
    }

    /// Without a worker: the queue fills, nothing goes (UI tests).
    #[cfg(test)]
    pub fn idle() -> Self {
        Self {
            wake: Arc::new(Notify::new()),
            events: Arc::new(Mutex::new(None)),
        }
    }

    /// The queue changed: look again.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// What the worker reports; there is one receiver, for the window.
    pub fn take_events(&self) -> Option<mpsc::UnboundedReceiver<OutboxEvent>> {
        self.events.lock().ok()?.take()
    }
}

async fn run(
    db: Database,
    mailer: Mailer,
    wake: Arc<Notify>,
    events: mpsc::UnboundedSender<OutboxEvent>,
) {
    // Left "sending" by a crash: try again.
    if let Err(error) = db.resume_outgoing().await {
        warn!("outbox: {error:#}");
    }
    loop {
        let next = match db.next_outgoing().await {
            Ok(next) => next,
            Err(error) => {
                warn!("outbox: {error:#}");
                tokio::time::sleep(Duration::from_secs(30)).await;
                continue;
            }
        };
        let Some(message) = next else {
            wake.notified().await;
            continue;
        };
        let now = Local::now();
        if message.send_at > now {
            let wait = (message.send_at - now).to_std().unwrap_or_default();
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = wake.notified() => {}
            }
            continue;
        }
        match db.claim_outgoing(message.id, now).await {
            Ok(true) => {}
            // Taken back or moved meanwhile.
            Ok(false) => continue,
            Err(error) => {
                warn!("outbox: {error:#}");
                continue;
            }
        }
        let subject = message.draft.subject.clone();
        let result = mailer.send(&message.draft, None).result().await;
        let event = match result {
            Ok(note) => {
                if let Err(error) = db.remove_outgoing(message.id).await {
                    warn!("outbox: sent, but still listed: {error:#}");
                }
                info!("outbox: message sent");
                OutboxEvent::Sent {
                    id: message.id,
                    subject,
                    note,
                }
            }
            Err(SendError::Offline(reason)) => {
                let at = Local::now() + retry_after(message.attempts + 1);
                info!("outbox: will retry ({})", redact(&reason));
                if let Err(error) = db.retry_outgoing(message.id, at, &reason).await {
                    warn!("outbox: {error:#}");
                }
                OutboxEvent::Retrying {
                    id: message.id,
                    subject,
                    at,
                    reason,
                }
            }
            Err(error) => {
                let reason = error.to_string();
                warn!("outbox: not sent ({})", redact(&reason));
                if let Err(error) = db.fail_outgoing(message.id, &reason).await {
                    warn!("outbox: {error:#}");
                }
                OutboxEvent::Failed {
                    id: message.id,
                    subject,
                    password: matches!(error, SendError::Password(_)),
                    reason,
                }
            }
        };
        let _ = events.send(event);
    }
}

/// 30 seconds after the first failed try, doubling up to 15 minutes.
fn retry_after(attempts: u32) -> chrono::Duration {
    let seconds = 30u64 << attempts.saturating_sub(1).min(10);
    chrono::Duration::from_std(Duration::from_secs(seconds).min(MAX_RETRY))
        .unwrap_or(chrono::Duration::minutes(15))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_back_off_up_to_a_quarter_hour() {
        let minutes: Vec<f64> = (1..=8)
            .map(|attempt| retry_after(attempt).num_seconds() as f64 / 60.0)
            .collect();
        assert_eq!(minutes, [0.5, 1.0, 2.0, 4.0, 8.0, 15.0, 15.0, 15.0]);
    }
}
