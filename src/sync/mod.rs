//! Background IMAP sync. Runs on the Tokio runtime, never on the UI thread:
//! keeps the local cache in step with the server, and sends the changes made
//! in BlitzMail (read flags, archiving, copies of sent mail) back to it. The
//! UI learns about new mail through [`SyncEvent`]s and only ever reads the
//! cache. Sending itself is SMTP: see [`send`].
//!
//! One loop per account: connect, sign in, send the outbox, sync the folders,
//! then wait in IDLE until the server reports news or the UI queues changes.
//! Lost connections are retried with growing pauses; a refused password asks
//! the UI for a new one.
//!
//! Big mailboxes are downloaded in rounds, newest mail first, with the inbox
//! and the outbox handled between rounds, and within a daily volume (see
//! [`Limits`]). Everything noteworthy goes to the diagnostic log, without
//! addresses or mail content.

mod connection;
mod download;
mod mailboxes;
mod outbox;
mod parse;
mod send;
mod structure;

#[cfg(test)]
mod fake_server;
#[cfg(test)]
mod fake_smtp;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use async_imap::extensions::idle::IdleResponse;
use async_imap::imap_proto::{MailboxDatum, Response, Status};
use async_imap::types::{Fetch, Flag};
use chrono::{Local, Utc};
use futures_util::TryStreamExt;
use log::{info, warn};
use tokio::sync::{Notify, mpsc};

use connection::Session;
pub use connection::Transport;
pub use download::Downloads;
use mailboxes::{Listed, Mailboxes};
pub use outbox::{Outbox, OutboxEvent, UNDO_DELAY};
pub use send::{Mailer, SendError, SmtpServer};

use crate::credentials::Credentials;
use crate::db::{ChangeKind, Database, PendingChange, SyncedMail};
use crate::diagnostics::{format_bytes, redact};
use crate::models::attachment::NewAttachment;
use crate::models::{Folder, ListHeaders, MailId};

/// New mail is downloaded newest first in batches of this many, so the list
/// fills while a large mailbox is still downloading.
const BATCH: usize = 50;
/// At most this much of each message is downloaded: plenty for any text,
/// without big attachments.
pub(crate) const MAX_MESSAGE_BYTES: u32 = 256 * 1024;
/// Read flags are refreshed for this many of the newest cached mails.
const FLAG_REFRESH: usize = 500;
/// Mails cached before attachments were known get their structure in
/// rounds of this many (it is small: no content).
const STRUCTURES_PER_ROUND: usize = 500;
/// Every folder is synced this often; the inbox also on every IDLE wake-up.
const FULL_SYNC_EVERY: Duration = Duration::from_secs(10 * 60);
/// Without IDLE, the inbox is checked this often.
const POLL_EVERY: Duration = Duration::from_secs(2 * 60);
/// A command taking longer than this counts as a lost connection.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(90);
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(5 * 60);

/// Gmail's "All Mail" without what Inbox, Sent and Drafts show: the mail
/// Gmail calls archived. Tried in order; the first one the server accepts
/// and gets right (see [`SHOWN_ELSEWHERE`]) is used.
const GMAIL_ARCHIVED: [&str; 2] = [
    r#"NOT X-GM-LABELS "\\Inbox" NOT X-GM-LABELS "\\Sent" NOT X-GM-LABELS "\\Draft" NOT DRAFT"#,
    r#"X-GM-RAW "-in:inbox -in:sent -in:drafts""#,
];
/// Gmail labels of mail that the other folders show.
const SHOWN_ELSEWHERE: [&str; 3] = ["\\Inbox", "\\Sent", "\\Draft"];
/// How many results of a Gmail archive search are checked by their labels.
const LABEL_SAMPLE: usize = 20;

/// What the Archive folder shows of its mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveView {
    /// Everything in it.
    Plain,
    /// Gmail's All Mail, archived mail only; which search does that is not
    /// known yet.
    GmailUnchecked,
    /// Gmail's All Mail, archived mail only, found by this search.
    Gmail(&'static str),
}

/// How much the engine downloads, and how fast.
#[derive(Clone, Copy, Debug)]
struct Limits {
    /// Mails per folder and round. A big folder fills over many rounds,
    /// newest mail first; between rounds the inbox is checked and local
    /// changes go out.
    per_round: usize,
    /// Bytes per day (UTC). Providers lock IMAP accounts that download too
    /// much (Gmail: about 2.5 GB a day). Once this is reached, only new inbox
    /// mail comes in, and older mail waits for the next day.
    per_day: u64,
    /// Breather between rounds.
    pause: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_round: 200,
            per_day: 1024 * 1024 * 1024,
            pause: Duration::from_millis(500),
        }
    }
}

/// What the engine tells the UI.
#[derive(Clone, Debug, PartialEq)]
pub enum SyncEvent {
    /// For the status bar.
    Status(String),
    /// Mails were added, removed or changed. Cached copies of the listed ones
    /// are out of date.
    MailChanged(Vec<MailId>),
    /// There is no (working) password; `reason` says why if it isn't simply
    /// the first sign-in.
    NeedsPassword { reason: Option<String> },
    /// An OAuth2 account needs the browser sign-in (first, or again).
    NeedsOAuth { reason: Option<String> },
}

enum Command {
    SignIn(String),
    /// The browser sign-in of an OAuth2 account is done.
    SignedIn,
}

/// What the engine signs in with.
#[derive(Clone)]
enum Secret {
    Password(String),
    /// An OAuth2 access token (XOAUTH2).
    Token(String),
}

/// The UI's side of the engine. When every handle and the event receiver are
/// gone, the engine stops.
#[derive(Clone)]
pub struct SyncHandle {
    commands: mpsc::UnboundedSender<Command>,
    wake: Arc<Notify>,
}

impl SyncHandle {
    /// Local changes are waiting in the outbox: send them now.
    pub fn changes_queued(&self) {
        self.wake.notify_one();
    }

    /// Signs in with the password the user typed. It goes into the keychain
    /// once the server accepts it.
    pub fn sign_in(&self, password: String) {
        let _ = self.commands.send(Command::SignIn(password));
        self.wake.notify_one();
    }

    /// The browser sign-in (OAuth2) is done: try again.
    pub fn signed_in(&self) {
        let _ = self.commands.send(Command::SignedIn);
        self.wake.notify_one();
    }
}

/// A handle with no engine behind it, for UI tests.
#[cfg(test)]
pub struct TestSync {
    commands: mpsc::UnboundedReceiver<Command>,
}

#[cfg(test)]
impl TestSync {
    pub fn new() -> (SyncHandle, TestSync) {
        let (commands, receiver) = mpsc::unbounded_channel();
        let handle = SyncHandle {
            commands,
            wake: Arc::new(Notify::new()),
        };
        (handle, TestSync { commands: receiver })
    }

    /// The password the UI signed in with, if it did.
    pub fn password(&mut self) -> Option<String> {
        match self.commands.try_recv() {
            Ok(Command::SignIn(password)) => Some(password),
            Ok(Command::SignedIn) | Err(_) => None,
        }
    }

    /// Whether the UI reported a finished browser sign-in.
    pub fn signed_in(&mut self) -> bool {
        matches!(self.commands.try_recv(), Ok(Command::SignedIn))
    }
}

/// Where and as whom to sync.
#[derive(Clone, Debug)]
pub struct Account {
    pub host: String,
    pub port: u16,
    pub transport: Transport,
    pub username: String,
    /// Sign in with OAuth2 instead of a password.
    pub oauth: Option<crate::oauth::OAuthClient>,
}

/// Starts syncing `account` into `db` on `runtime`.
pub fn start(
    account: Account,
    db: Database,
    runtime: &tokio::runtime::Handle,
) -> (SyncHandle, mpsc::UnboundedReceiver<SyncEvent>) {
    spawn(account, Limits::default(), db, runtime)
}

fn spawn(
    account: Account,
    limits: Limits,
    db: Database,
    runtime: &tokio::runtime::Handle,
) -> (SyncHandle, mpsc::UnboundedReceiver<SyncEvent>) {
    let (commands_sender, commands) = mpsc::unbounded_channel();
    let (events, event_receiver) = mpsc::unbounded_channel();
    let wake = Arc::new(Notify::new());
    let engine = Engine {
        credentials: Credentials::imap(&account.username, &account.host),
        account,
        limits,
        db,
        events,
        commands,
        wake: wake.clone(),
        password: None,
        oauth_refused: None,
        keychain_read: false,
        password_saved: false,
        retry: RETRY_FIRST,
        limit_noted_on: None,
        archive_view: ArchiveView::Plain,
    };
    runtime.spawn(engine.run());
    let handle = SyncHandle {
        commands: commands_sender,
        wake,
    };
    (handle, event_receiver)
}

/// Why a session ended.
enum Stop {
    /// The UI is gone.
    Closed,
    /// The server refused the password.
    SignIn(String),
    /// Anything else: retry later.
    Failed(anyhow::Error),
}

struct Engine {
    account: Account,
    limits: Limits,
    db: Database,
    credentials: Credentials,
    events: mpsc::UnboundedSender<SyncEvent>,
    commands: mpsc::UnboundedReceiver<Command>,
    wake: Arc<Notify>,
    password: Option<String>,
    /// The server refused the OAuth2 token: ask for the browser sign-in.
    oauth_refused: Option<String>,
    keychain_read: bool,
    password_saved: bool,
    retry: Duration,
    /// The day the daily limit was last reported, to report it once a day.
    limit_noted_on: Option<String>,
    archive_view: ArchiveView,
}

impl Engine {
    async fn run(mut self) {
        loop {
            let secret = match &self.account.oauth {
                Some(oauth) => self.token(oauth.clone()).await.map(Secret::Token),
                None => self.password().await.map(Secret::Password),
            };
            let Some(secret) = secret else {
                return;
            };
            match self.session(&secret).await {
                Stop::Closed => {
                    info!("sync stopped: the window is closed");
                    return;
                }
                Stop::SignIn(message) if self.account.oauth.is_some() => {
                    warn!("OAuth2 sign-in refused: {}", redact(&message));
                    if let Some(oauth) = &self.account.oauth {
                        oauth.forget_access_token();
                    }
                    self.oauth_refused = Some(format!("Sign-in failed: {message}"));
                }
                Stop::SignIn(message) => {
                    warn!("sign-in refused: {}", redact(&message));
                    self.password = None;
                    self.emit(SyncEvent::NeedsPassword {
                        reason: Some(format!("Sign-in failed: {message}")),
                    });
                }
                Stop::Failed(error) => {
                    let retry = self.retry;
                    warn!(
                        "connection lost: {}; retrying in {} s",
                        redact(&format!("{error:#}")),
                        retry.as_secs()
                    );
                    self.status(format!(
                        "Offline: {error:#} · retrying in {} s",
                        retry.as_secs()
                    ));
                    tokio::select! {
                        _ = tokio::time::sleep(retry) => {}
                        _ = self.wake.notified() => {}
                        _ = self.events.closed() => return,
                    }
                    self.retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
    }

    /// An OAuth2 access token: renewed with the refresh token in the
    /// keychain, or after the user signed in in the browser. `None` once
    /// the UI is gone.
    async fn token(&mut self, oauth: crate::oauth::OAuthClient) -> Option<String> {
        loop {
            let reason = match self.oauth_refused.take() {
                Some(reason) => Some(reason),
                None => {
                    let client = oauth.clone();
                    match tokio::task::spawn_blocking(move || client.access_token()).await {
                        Ok(Ok(token)) => return Some(token),
                        Ok(Err(crate::oauth::TokenError::SignInNeeded(reason))) => {
                            info!("OAuth2: browser sign-in needed");
                            Some(reason)
                        }
                        Ok(Err(crate::oauth::TokenError::Failed(error))) => {
                            warn!("OAuth2: {}", redact(&format!("{error:#}")));
                            self.status(format!("Offline: {error:#}"));
                            tokio::select! {
                                _ = tokio::time::sleep(self.retry) => {}
                                _ = self.wake.notified() => {}
                                _ = self.events.closed() => return None,
                            }
                            self.retry = (self.retry * 2).min(RETRY_MAX);
                            continue;
                        }
                        Err(_) => return None,
                    }
                }
            };
            self.emit(SyncEvent::NeedsOAuth { reason });
            self.status("Not signed in");
            loop {
                tokio::select! {
                    command = self.commands.recv() => match command? {
                        Command::SignedIn => break,
                        Command::SignIn(_) => continue,
                    },
                    _ = self.events.closed() => return None,
                }
            }
        }
    }

    /// The password to sign in with: known already, from the keychain, or
    /// typed by the user. `None` once the UI is gone.
    async fn password(&mut self) -> Option<String> {
        if let Some(password) = &self.password {
            return Some(password.clone());
        }
        if !self.keychain_read {
            self.keychain_read = true;
            let credentials = self.credentials.clone();
            let saved = tokio::task::spawn_blocking(move || credentials.get()).await;
            match saved {
                Ok(Ok(Some(password))) => {
                    info!("IMAP password from the keychain");
                    self.password_saved = true;
                    self.password = Some(password.clone());
                    return Some(password);
                }
                Ok(Ok(None)) => {
                    info!("no IMAP password in the keychain yet: asking");
                    self.emit(SyncEvent::NeedsPassword { reason: None });
                }
                Ok(Err(error)) => {
                    warn!("keychain: {error:#}");
                    self.emit(SyncEvent::NeedsPassword {
                        reason: Some(format!("{error:#}")),
                    });
                }
                Err(error) => self.emit(SyncEvent::NeedsPassword {
                    reason: Some(error.to_string()),
                }),
            }
        }
        self.status("Not signed in");
        loop {
            tokio::select! {
                command = self.commands.recv() => {
                    let Command::SignIn(password) = command? else {
                        continue;
                    };
                    self.password_saved = false;
                    self.password = Some(password.clone());
                    return Some(password);
                }
                _ = self.events.closed() => return None,
            }
        }
    }

    async fn session(&mut self, secret: &Secret) -> Stop {
        let Account {
            host,
            port,
            transport,
            username,
            ..
        } = self.account.clone();
        self.status(format!("Connecting to {host}…"));
        info!("connecting to {host}:{port} ({transport:?})");
        let client = match connection::connect(&host, port, transport).await {
            Ok(client) => client,
            Err(error) => return Stop::Failed(error),
        };
        self.status("Signing in…");
        let signing_in = async {
            match secret {
                Secret::Password(password) => client.login(&username, password).await,
                Secret::Token(token) => {
                    let xoauth2 = crate::oauth::XOAuth2 {
                        user: username.clone(),
                        token: token.clone(),
                    };
                    client.authenticate("XOAUTH2", xoauth2).await
                }
            }
        };
        let session = match tokio::time::timeout(COMMAND_TIMEOUT, signing_in).await {
            Ok(Ok(session)) => session,
            Ok(Err((
                async_imap::error::Error::No(message) | async_imap::error::Error::Bad(message),
                _,
            ))) => return Stop::SignIn(message),
            Ok(Err((async_imap::error::Error::Validate(error), _))) => {
                return Stop::SignIn(error.to_string());
            }
            Ok(Err((error, _))) => return Stop::Failed(error.into()),
            Err(_) => return Stop::Failed(anyhow!("sign-in timed out")),
        };
        info!("signed in");
        self.retry = RETRY_FIRST;
        if let Secret::Password(password) = secret
            && !self.password_saved
        {
            self.password_saved = true;
            let (credentials, password) = (self.credentials.clone(), password.to_string());
            match tokio::task::spawn_blocking(move || credentials.set(&password)).await {
                Ok(Err(error)) => {
                    warn!("keychain: {error:#}");
                    self.status(format!("Signed in, but {error:#}"));
                }
                Ok(Ok(())) => info!("IMAP password saved in the keychain"),
                Err(_) => {}
            }
        }
        match self.sync_loop(session).await {
            Ok(()) => Stop::Closed,
            Err(error) => Stop::Failed(error),
        }
    }

    /// Syncs until the connection breaks (`Err`) or the UI is gone (`Ok`).
    async fn sync_loop(&mut self, mut session: Session) -> Result<()> {
        let capabilities = within(session.capabilities()).await?;
        let can_idle = capabilities.has_str("IDLE");
        let can_move = capabilities.has_str("MOVE");
        let supported: Vec<&str> = [
            "IDLE",
            "MOVE",
            "UIDPLUS",
            "SPECIAL-USE",
            "CONDSTORE",
            "X-GM-EXT-1",
        ]
        .into_iter()
        .filter(|name| capabilities.has_str(name))
        .collect();
        info!("server supports: {}", supported.join(" "));
        let mut mailboxes = discover(&mut session).await?;
        self.archive_view = if capabilities.has_str("X-GM-EXT-1") && mailboxes.archive_is_all_mail()
        {
            ArchiveView::GmailUnchecked
        } else {
            ArchiveView::Plain
        };
        let mut last_full_sync: Option<Instant> = None;
        // Mails per folder still to download.
        let mut waiting: HashMap<Folder, usize> = HashMap::new();

        loop {
            if self.events.is_closed() {
                let _ = within(session.logout()).await;
                return Ok(());
            }
            let mut changed = self
                .push_changes(&mut session, &mut mailboxes, can_move)
                .await?;
            if self.file_sent_copies(&mut session, &mut mailboxes).await? {
                changed.insert(Folder::Sent);
            }
            let full = last_full_sync.is_none_or(|at| at.elapsed() >= FULL_SYNC_EVERY);
            let downloading = self.bytes_left_today().await? > 0;
            let mut inbox = None;
            for folder in Folder::ALL {
                let behind = downloading && waiting.get(&folder).is_some_and(|&n| n > 0);
                let due = folder == Folder::Inbox || full || behind || changed.contains(&folder);
                if due && let Some(name) = mailboxes.get(folder) {
                    let synced = self.sync_folder(&mut session, folder, name).await?;
                    waiting.insert(folder, synced.waiting);
                    if folder == Folder::Inbox {
                        inbox = Some(synced.state);
                    }
                }
            }
            if full {
                last_full_sync = Some(Instant::now());
            }

            let behind: usize = waiting.values().sum();
            if behind > 0 && self.bytes_left_today().await? > 0 {
                // Another round soon: older mail keeps coming, and the outbox
                // and the inbox get their turn in between.
                self.status(format!("Downloading older mail · {} to go", count(behind)));
                tokio::select! {
                    _ = tokio::time::sleep(self.limits.pause) => {}
                    _ = self.wake.notified() => {}
                    _ = self.events.closed() => {}
                }
                continue;
            }
            let mut status = format!("Up to date · {}", Local::now().format("%H:%M"));
            if behind > 0 {
                status += &format!(
                    " · {} older mails follow tomorrow (daily download limit)",
                    count(behind)
                );
                self.note_limit(behind);
            }
            self.status(status);
            session = self.wait_for_changes(session, can_idle, inbox).await?;
        }
    }

    /// The uids the Archive folder shows. For Gmail's All Mail that is mail
    /// without the labels of Inbox, Sent and Drafts, if the server can tell;
    /// otherwise all of it. `exists` is the mailbox's size, for the log.
    async fn archive_uids(&mut self, session: &mut Session, exists: u32) -> Result<HashSet<u32>> {
        let queries: Vec<&'static str> = match self.archive_view {
            ArchiveView::Plain => Vec::new(),
            ArchiveView::Gmail(query) => vec![query],
            ArchiveView::GmailUnchecked => GMAIL_ARCHIVED.to_vec(),
        };
        for query in queries {
            let found = match uid_search(session, query).await {
                Ok(found) => found,
                Err(error) if is_refusal(&error) => {
                    warn!(
                        "Gmail: the server refused an archive search: {}",
                        redact(&format!("{error:#}"))
                    );
                    continue;
                }
                Err(error) => return Err(error),
            };
            if self.archive_view == ArchiveView::Gmail(query) {
                return Ok(found);
            }
            if only_archived(session, &found).await? {
                info!(
                    "Gmail: Archive shows All Mail without Inbox, Sent and Drafts: {} of {} mails",
                    count(found.len()),
                    count(exists as usize)
                );
                self.archive_view = ArchiveView::Gmail(query);
                return Ok(found);
            }
            warn!("Gmail: an archive search returned mail of other folders");
        }
        if self.archive_view != ArchiveView::Plain {
            warn!("Gmail: archived mail can't be told apart; Archive shows all of All Mail");
            self.archive_view = ArchiveView::Plain;
        }
        uid_search(session, "ALL").await
    }

    /// Bytes the daily limit still allows today.
    async fn bytes_left_today(&self) -> Result<u64> {
        let used = self.db.downloaded_on(&today()).await?;
        Ok(self.limits.per_day.saturating_sub(used))
    }

    /// Logs once a day that the limit held older mail back.
    fn note_limit(&mut self, behind: usize) {
        let today = today();
        if self.limit_noted_on.as_deref() != Some(today.as_str()) {
            info!(
                "daily download limit of {} reached; {} older mails follow tomorrow",
                format_bytes(self.limits.per_day),
                count(behind)
            );
            self.limit_noted_on = Some(today);
        }
    }

    /// Brings the cache of one folder in step with its mailbox: removes what
    /// the server no longer has, refreshes read flags, and downloads one
    /// round of missing mail, newest first (see [`Limits`]).
    async fn sync_folder(
        &mut self,
        session: &mut Session,
        folder: Folder,
        name: &str,
    ) -> Result<FolderSync> {
        let mailbox = within(session.select(name)).await?;
        let state = MailboxState::of(&mailbox);
        let voided = self
            .db
            .set_mailbox(folder, name, mailbox.uid_validity.unwrap_or(0))
            .await?;
        if !voided.is_empty() {
            warn!(
                "{}: the server renumbered the mailbox (UIDVALIDITY); {} cached mails dropped",
                folder.label(),
                voided.len()
            );
        }
        let mut changed = voided;
        let on_server = if folder == Folder::Archive {
            self.archive_uids(session, mailbox.exists).await?
        } else {
            uid_search(session, "ALL").await?
        };
        let cached = self.db.cached_uids(name).await?;

        let gone: Vec<u32> = cached
            .keys()
            .copied()
            .filter(|uid| !on_server.contains(uid))
            .collect();
        let removed = self.db.remove_uids(name, &gone).await?;
        let removed_count = removed.len();
        changed.extend(removed);

        let mut known: Vec<u32> = cached
            .keys()
            .copied()
            .filter(|uid| on_server.contains(uid))
            .collect();
        known.sort_unstable_by(|a, b| b.cmp(a));
        known.truncate(FLAG_REFRESH);
        let mut flags_changed = 0;
        if !known.is_empty() {
            let flags = fetch_flags(session, &known).await?;
            let updated = self.db.apply_flags(name, &flags).await?;
            flags_changed = updated.len();
            changed.extend(updated);
        }
        if !changed.is_empty() {
            self.emit(SyncEvent::MailChanged(changed));
        }

        let mut missing: Vec<u32> = on_server
            .iter()
            .copied()
            .filter(|uid| !cached.contains_key(uid))
            .collect();
        missing.sort_unstable_by(|a, b| b.cmp(a));
        // Mail newer than anything cached is new mail: in the inbox it comes
        // in even when the daily limit has been reached.
        let newest_cached = cached.keys().max().copied();
        let is_new_mail =
            |uid: u32| folder == Folder::Inbox && newest_cached.is_some_and(|newest| uid > newest);
        let round: Vec<u32> = missing
            .iter()
            .copied()
            .take(self.limits.per_round)
            .collect();
        let (mut downloaded, mut bytes) = (0, 0);
        for batch in round.chunks(BATCH) {
            let batch: Vec<u32> = if self.bytes_left_today().await? > 0 {
                batch.to_vec()
            } else {
                batch
                    .iter()
                    .copied()
                    .filter(|&uid| is_new_mail(uid))
                    .collect()
            };
            // Newest first: once nothing in a batch may come, nothing after it may.
            if batch.is_empty() {
                break;
            }
            if missing.len() > BATCH {
                self.status(format!(
                    "Downloading {} · {} to go",
                    folder.label(),
                    count(missing.len() - downloaded)
                ));
            }
            let (mails, size) = fetch_messages(session, &batch, folder).await?;
            self.db.store_synced(name, folder, &mails).await?;
            self.db.add_downloaded(&today(), size).await?;
            downloaded += batch.len();
            bytes += size;
            self.emit(SyncEvent::MailChanged(Vec::new()));
        }

        // A mail archived here whose copy in the archive mailbox was cached
        // already (BlitzMail before Gmail labels) is that copy.
        let orphans = self.db.drop_orphans(name).await?;
        if !orphans.is_empty() {
            info!(
                "{}: {} duplicates of cached mails dropped",
                folder.label(),
                orphans.len()
            );
            self.emit(SyncEvent::MailChanged(orphans));
        }

        // Mail cached before BlitzMail knew attachments: their structure.
        let mut unknown = self.db.count_unknown_structure(name).await?;
        if unknown > 0 {
            let uids = self
                .db
                .unknown_structure(name, STRUCTURES_PER_ROUND)
                .await?;
            let structures = fetch_structures(session, &uids).await?;
            let found = self.db.set_structures(name, &structures).await?;
            unknown = unknown.saturating_sub(structures.len());
            info!(
                "{}: attachments looked up for {} cached mails, {} with attachments, {} to go",
                folder.label(),
                structures.len(),
                found.len(),
                count(unknown)
            );
            if !found.is_empty() {
                self.emit(SyncEvent::MailChanged(found));
            }
        }

        // Mail cached before BlitzMail kept mailing-list headers.
        let mut headerless = self.db.count_unknown_headers(name).await?;
        if headerless > 0 {
            let uids = self.db.unknown_headers(name, STRUCTURES_PER_ROUND).await?;
            let found = fetch_headers(session, &uids).await?;
            self.db.set_headers_of(name, &found).await?;
            headerless = headerless.saturating_sub(found.len());
            let lists = found
                .iter()
                .filter(|(_, headers)| headers.list_id.is_some() || headers.unsubscribe.is_some())
                .count();
            info!(
                "{}: list headers looked up for {} cached mails, {lists} from lists, {} to go",
                folder.label(),
                found.len(),
                count(headerless)
            );
        }

        let waiting = missing.len() - downloaded + unknown + headerless;
        if removed_count + flags_changed + downloaded > 0 || waiting > 0 {
            info!(
                "{}: {} on the server, {} removed, {} read flags changed, {} downloaded ({}), {} waiting",
                folder.label(),
                count(on_server.len()),
                removed_count,
                flags_changed,
                downloaded,
                format_bytes(bytes),
                count(waiting)
            );
        }
        Ok(FolderSync { state, waiting })
    }

    /// Sends the outbox. Returns the folders mails were moved to: syncing
    /// them next finds the moved mails under their new uids.
    async fn push_changes(
        &mut self,
        session: &mut Session,
        mailboxes: &mut Mailboxes,
        can_move: bool,
    ) -> Result<HashSet<Folder>> {
        let mut moved_to = HashSet::new();
        let mut moved_mails = HashSet::new();
        let mut selected = None;
        let (mut flagged, mut moved, mut refused) = (0, 0, 0);
        for change in self.db.pending_changes().await? {
            // A mail moved a moment ago has no uid until its new mailbox is
            // synced; its other changes wait until then.
            let (Some(mailbox), Some(uid)) = (change.mailbox.clone(), change.uid) else {
                continue;
            };
            if moved_mails.contains(&change.mail) {
                continue;
            }
            let applied = self
                .apply_change(
                    session,
                    mailboxes,
                    can_move,
                    &mut selected,
                    &change,
                    &mailbox,
                    uid,
                )
                .await;
            match applied {
                Ok(Some(target)) => {
                    self.db.moved_on_server(change.mail, &target).await?;
                    moved_to.insert(change.folder);
                    moved_mails.insert(change.mail);
                    moved += 1;
                }
                Ok(None) if change.kind == ChangeKind::Flags => flagged += 1,
                Ok(None) => {}
                // The server said no (the mail is gone, say): drop the change
                // rather than retrying it forever.
                Err(error) if is_refusal(&error) => {
                    warn!(
                        "the server refused a change ({:?}): {}",
                        change.kind,
                        redact(&format!("{error:#}"))
                    );
                    refused += 1;
                    self.status(format!("The server refused a change: {error:#}"));
                }
                Err(error) => return Err(error),
            }
            self.db.complete_change(change.id).await?;
        }
        if flagged + moved + refused > 0 {
            info!("outbox: {flagged} flag changes, {moved} moved, {refused} refused");
        }
        Ok(moved_to)
    }

    /// Puts copies of sent mail into the Sent mailbox, creating one if the
    /// server has none. Gmail files sent mail itself; there the copies are
    /// skipped. Returns whether there was sent mail: syncing Sent next finds
    /// the server's copies and attaches them to the local mails.
    async fn file_sent_copies(
        &mut self,
        session: &mut Session,
        mailboxes: &mut Mailboxes,
    ) -> Result<bool> {
        let copies = self.db.sent_copies().await?;
        if copies.is_empty() {
            return Ok(false);
        }
        let server_files_them = files_sent_mail(&self.account.host);
        if server_files_them {
            info!(
                "{} sent mails: the server files them in Sent itself",
                copies.len()
            );
        }
        for copy in copies {
            if !server_files_them {
                let target = match mailboxes.get(Folder::Sent) {
                    Some(target) => target.to_string(),
                    None => {
                        info!("no Sent mailbox on the server: creating \"Sent\"");
                        within(session.create("Sent")).await?;
                        mailboxes.set(Folder::Sent, "Sent".into());
                        "Sent".to_string()
                    }
                };
                let appended =
                    within(session.append(&target, Some("(\\Seen)"), None, &copy.raw)).await;
                match appended {
                    Ok(()) => info!(
                        "sent mail filed in {target} ({})",
                        format_bytes(copy.raw.len() as u64)
                    ),
                    // Over quota, say: the mail stays in the local Sent only.
                    Err(error) if is_refusal(&error) => {
                        warn!(
                            "the server refused the copy in Sent: {}",
                            redact(&format!("{error:#}"))
                        );
                        self.status(format!("The server refused the copy in Sent: {error:#}"));
                    }
                    Err(error) => return Err(error),
                }
            }
            self.db.complete_sent_copy(copy.id).await?;
        }
        Ok(true)
    }

    /// Applies one change. Returns the target mailbox of a completed move.
    #[allow(clippy::too_many_arguments)]
    async fn apply_change(
        &mut self,
        session: &mut Session,
        mailboxes: &mut Mailboxes,
        can_move: bool,
        selected: &mut Option<String>,
        change: &PendingChange,
        mailbox: &str,
        uid: u32,
    ) -> Result<Option<String>> {
        match change.kind {
            ChangeKind::Flags => {
                select(session, selected, mailbox).await?;
                // As the mail is here: read or not, starred or not.
                let (mut add, mut remove) = (Vec::new(), Vec::new());
                if change.unread {
                    remove.push("\\Seen");
                } else {
                    add.push("\\Seen");
                }
                if change.flagged {
                    add.push("\\Flagged");
                } else {
                    remove.push("\\Flagged");
                }
                for (sign, flags) in [("+", add), ("-", remove)] {
                    if !flags.is_empty() {
                        let command =
                            format!("UID STORE {uid} {sign}FLAGS.SILENT ({})", flags.join(" "));
                        within(session.run_command_and_check_ok(command)).await?;
                    }
                }
                Ok(None)
            }
            ChangeKind::Move => {
                let target = match mailboxes.get(change.folder) {
                    Some(target) => target.to_string(),
                    // No archive or trash yet: the first move makes one.
                    None if matches!(change.folder, Folder::Archive | Folder::Trash) => {
                        let name = change.folder.label();
                        info!("no {name} mailbox on the server: creating \"{name}\"");
                        within(session.create(name)).await?;
                        mailboxes.set(change.folder, name.into());
                        name.to_string()
                    }
                    // The server has no such mailbox: the move stays local.
                    None => return Ok(None),
                };
                if target == mailbox {
                    return Ok(None);
                }
                select(session, selected, mailbox).await?;
                if can_move {
                    within(session.uid_mv(uid.to_string(), &target)).await?;
                } else {
                    within(session.uid_copy(uid.to_string(), &target)).await?;
                    let delete = format!("UID STORE {uid} +FLAGS.SILENT (\\Deleted)");
                    within(session.run_command_and_check_ok(delete)).await?;
                    within(session.run_command_and_check_ok("EXPUNGE")).await?;
                }
                Ok(Some(target))
            }
        }
    }

    /// Waits in the inbox for news from the server (IDLE), queued local
    /// changes, or the next full sync. Mail that arrived since the inbox was
    /// synced shows in the SELECT before IDLE (not again during it): then
    /// there is nothing to wait for.
    async fn wait_for_changes(
        &mut self,
        mut session: Session,
        can_idle: bool,
        synced_inbox: Option<MailboxState>,
    ) -> Result<Session> {
        let inbox = within(session.select("INBOX")).await?;
        if synced_inbox.is_some_and(|synced| synced != MailboxState::of(&inbox)) {
            return Ok(session);
        }
        if !can_idle {
            tokio::select! {
                _ = tokio::time::sleep(POLL_EVERY) => {}
                _ = self.wake.notified() => {}
                _ = self.events.closed() => {}
            }
            return Ok(session);
        }

        let mut idle = session.idle();
        within(idle.init()).await?;
        {
            let (wait, stop) = idle.wait_with_timeout(FULL_SYNC_EVERY);
            let mut wait = std::pin::pin!(wait);
            // Dropping the stop source ends the wait early.
            let mut stop = Some(stop);
            loop {
                tokio::select! {
                    response = &mut wait => {
                        let reason = match response? {
                            IdleResponse::NewData(_) => "the server reported news",
                            IdleResponse::Timeout => "time for a full sync",
                            IdleResponse::ManualInterrupt => "local changes or closing",
                        };
                        info!("IDLE ended: {reason}");
                        break;
                    }
                    _ = self.wake.notified(), if stop.is_some() => stop = None,
                    _ = self.events.closed(), if stop.is_some() => stop = None,
                }
            }
        }
        within(idle.done()).await
    }

    fn emit(&self, event: SyncEvent) {
        let _ = self.events.send(event);
    }

    fn status(&self, text: impl Into<String>) {
        self.emit(SyncEvent::Status(text.into()));
    }
}

/// What one folder sync left.
struct FolderSync {
    /// The mailbox as SELECT saw it, for [`Engine::wait_for_changes`].
    state: MailboxState,
    /// Mails still to download.
    waiting: usize,
}

/// The day the daily download limit counts for.
fn today() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

/// `48123` as `48,123`.
fn count(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// What SELECT says about a mailbox, enough to notice that mail came or went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MailboxState {
    exists: u32,
    uid_next: Option<u32>,
}

impl MailboxState {
    fn of(mailbox: &async_imap::types::Mailbox) -> Self {
        Self {
            exists: mailbox.exists,
            uid_next: mailbox.uid_next,
        }
    }
}

async fn discover(session: &mut Session) -> Result<Mailboxes> {
    let names: Vec<async_imap::types::Name> =
        within(async { session.list(Some(""), Some("*")).await?.try_collect().await }).await?;
    let listed: Vec<Listed> = names.iter().map(Listed::from_name).collect();
    let mailboxes = Mailboxes::from_list(&listed);
    let mapping: Vec<String> = Folder::ALL
        .into_iter()
        .map(|folder| {
            format!(
                "{} = {}",
                folder.label(),
                mailboxes.get(folder).unwrap_or("–")
            )
        })
        .collect();
    info!("{} mailboxes; {}", listed.len(), mapping.join(", "));
    Ok(mailboxes)
}

async fn select(session: &mut Session, selected: &mut Option<String>, mailbox: &str) -> Result<()> {
    if selected.as_deref() != Some(mailbox) {
        within(session.select(mailbox)).await?;
        *selected = Some(mailbox.to_string());
    }
    Ok(())
}

/// `(uid, seen, flagged)` of each of `uids`.
async fn fetch_flags(session: &mut Session, uids: &[u32]) -> Result<Vec<(u32, bool, bool)>> {
    let fetches: Vec<Fetch> = within(async {
        session
            .uid_fetch(uid_set(uids), "(UID FLAGS)")
            .await?
            .try_collect()
            .await
    })
    .await?;
    Ok(fetches
        .iter()
        .filter_map(|fetch| Some((fetch.uid?, is_seen(fetch), is_flagged(fetch))))
        .collect())
}

/// `UID SEARCH`, failing when the server answers NO or BAD. async-imap's own
/// returns no uids then, which would look like an empty mailbox and clear the
/// cache of the folder.
async fn uid_search(session: &mut Session, query: &str) -> Result<HashSet<u32>> {
    within(async {
        let tag = session.run_command(format!("UID SEARCH {query}")).await?;
        let mut uids = HashSet::new();
        loop {
            let Some(response) = session.read_response().await? else {
                return Err(async_imap::error::Error::ConnectionLost);
            };
            match response.parsed() {
                Response::MailboxData(MailboxDatum::Search(found)) => uids.extend(found),
                Response::Done {
                    tag: done,
                    status,
                    outcome,
                } if *done == tag => {
                    let text = || {
                        outcome
                            .information
                            .as_deref()
                            .unwrap_or_default()
                            .to_string()
                    };
                    return match status {
                        Status::Ok => Ok(uids),
                        Status::No => Err(async_imap::error::Error::No(text())),
                        _ => Err(async_imap::error::Error::Bad(text())),
                    };
                }
                // Mailbox news (EXISTS and the like): the next sync sees it.
                _ => {}
            }
        }
    })
    .await
}

/// The attachments of each of `uids`, from their BODYSTRUCTURE. Uids the
/// server doesn't answer for (gone in the meantime) count as having none,
/// so they aren't asked for again and again.
async fn fetch_structures(
    session: &mut Session,
    uids: &[u32],
) -> Result<Vec<(u32, Vec<NewAttachment>)>> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let fetches: Vec<Fetch> = within(async {
        session
            .uid_fetch(uid_set(uids), "(UID BODYSTRUCTURE)")
            .await?
            .try_collect()
            .await
    })
    .await?;
    let mut structures: HashMap<u32, Vec<NewAttachment>> = fetches
        .iter()
        .filter_map(|fetch| {
            let found = fetch.bodystructure().map(structure::attachments)?;
            Some((fetch.uid?, found))
        })
        .collect();
    Ok(uids
        .iter()
        .map(|uid| (*uid, structures.remove(uid).unwrap_or_default()))
        .collect())
}

/// The mailing-list headers of `uids` (from their header blocks); uids the
/// server doesn't know any more get none, so they aren't asked for again.
async fn fetch_headers(session: &mut Session, uids: &[u32]) -> Result<Vec<(u32, ListHeaders)>> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let fetches: Vec<Fetch> = within(async {
        session
            .uid_fetch(uid_set(uids), "(UID BODY.PEEK[HEADER])")
            .await?
            .try_collect()
            .await
    })
    .await?;
    let mut found: HashMap<u32, ListHeaders> = fetches
        .iter()
        .filter_map(|fetch| Some((fetch.uid?, parse::headers_of(fetch.header()?))))
        .collect();
    Ok(uids
        .iter()
        .map(|uid| (*uid, found.remove(uid).unwrap_or_default()))
        .collect())
}

/// Whether the newest of `uids` carry none of the labels that put mail into
/// Inbox, Sent or Drafts: a check that a Gmail search did what it should.
async fn only_archived(session: &mut Session, uids: &HashSet<u32>) -> Result<bool> {
    let mut sample: Vec<u32> = uids.iter().copied().collect();
    sample.sort_unstable_by(|a, b| b.cmp(a));
    sample.truncate(LABEL_SAMPLE);
    if sample.is_empty() {
        return Ok(true);
    }
    let fetches: Vec<Fetch> = within(async {
        session
            .uid_fetch(uid_set(&sample), "(UID X-GM-LABELS)")
            .await?
            .try_collect()
            .await
    })
    .await?;
    Ok(fetches.len() == sample.len()
        && fetches.iter().all(|fetch| {
            fetch.gmail_labels().is_some_and(|labels| {
                !labels.iter().any(|label| {
                    SHOWN_ELSEWHERE
                        .iter()
                        .any(|elsewhere| label.eq_ignore_ascii_case(elsewhere))
                })
            })
        }))
}

/// Downloads and parses messages; also returns the bytes downloaded.
async fn fetch_messages(
    session: &mut Session,
    uids: &[u32],
    folder: Folder,
) -> Result<(Vec<SyncedMail>, u64)> {
    let query =
        format!("(UID FLAGS INTERNALDATE BODYSTRUCTURE BODY.PEEK[]<0.{MAX_MESSAGE_BYTES}>)");
    let fetches: Vec<Fetch> = within(async {
        session
            .uid_fetch(uid_set(uids), &query)
            .await?
            .try_collect()
            .await
    })
    .await?;
    let bytes = fetches
        .iter()
        .map(|fetch| fetch.body().map_or(0, <[u8]>::len) as u64)
        .sum();
    let mails = fetches
        .iter()
        .filter_map(|fetch| {
            let uid = fetch.uid?;
            let date = fetch.internal_date().map(|date| date.with_timezone(&Local));
            let raw = fetch.body().unwrap_or_default();
            let mut mail = parse::parse_message(uid, raw, folder, is_seen(fetch), date);
            mail.flagged = is_flagged(fetch);
            mail.attachments = fetch.bodystructure().map(structure::attachments);
            Some(mail)
        })
        .collect();
    Ok((mails, bytes))
}

fn is_seen(fetch: &Fetch) -> bool {
    fetch.flags().any(|flag| flag == Flag::Seen)
}

fn is_flagged(fetch: &Fetch) -> bool {
    fetch.flags().any(|flag| flag == Flag::Flagged)
}

/// An error for the log: its whole chain, with addresses taken out.
fn redact_error(error: &anyhow::Error) -> String {
    redact(&format!("{error:#}"))
}

/// Whether the provider puts mail sent over its SMTP server into the Sent
/// mailbox by itself, so that a copy from BlitzMail would be one too many.
fn files_sent_mail(imap_host: &str) -> bool {
    let host = imap_host.trim_end_matches('.').to_ascii_lowercase();
    host == "imap.gmail.com" || host == "imap.googlemail.com"
}

/// Runs an IMAP command with a time limit.
async fn within<T, E>(command: impl Future<Output = std::result::Result<T, E>>) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    match tokio::time::timeout(COMMAND_TIMEOUT, command).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err(anyhow!("the server stopped answering")),
    }
}

/// Whether the server turned a command down (as opposed to a broken
/// connection).
fn is_refusal(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<async_imap::error::Error>(),
        Some(async_imap::error::Error::No(_) | async_imap::error::Error::Bad(_))
    )
}

/// A compact IMAP sequence set: `1:3,7,9:10`.
fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts = Vec::new();
    let mut uids = sorted.into_iter().peekable();
    while let Some(start) = uids.next() {
        let mut end = start;
        while uids.peek() == Some(&(end + 1)) {
            end += 1;
            uids.next();
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}:{end}")
        });
    }
    parts.join(",")
}
