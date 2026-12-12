//! Sending mail over SMTP. Runs on the Tokio runtime like the sync.
//!
//! A sent message is filed in the local Sent folder right away. Its exact
//! bytes wait in the outbox until the sync engine has put a copy into the
//! server's Sent mailbox (IMAP APPEND); the next sync of that mailbox then
//! recognises the copy by its Message-ID. Without an account (demo mode)
//! nothing leaves the machine: the mail only lands in Sent.

use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Local};
use lettre::message::header::{self, ContentType};
use lettre::message::{Attachment as Attached, Mailbox, Mailboxes, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::Credentials as Login;
use lettre::transport::smtp::extension::ClientId;
use lettre::{Address, AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use log::{info, warn};
use tokio::sync::oneshot;

use super::{Downloads, SyncHandle, Transport};
use crate::credentials::Credentials;
use crate::db::{Pending, Storage};
use crate::diagnostics::{format_bytes, redact};
use crate::models::attachment::{NewAttachment, SEND_LIMIT, content_type_for};
use crate::models::draft::{Draft, DraftAttachment};
use crate::models::{Contact, Folder, MailId, NewMail};

/// Per connection attempt and SMTP command.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Where outgoing mail goes and as whom to sign in.
#[derive(Clone, Debug)]
pub struct SmtpServer {
    pub host: String,
    pub port: u16,
    pub transport: Transport,
    pub username: String,
}

/// Why a draft wasn't sent. Nothing was sent in any of these cases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// The draft needs fixing first, e.g. a recipient that isn't an address.
    Draft(String),
    /// The server wants a password, or another one; `reason` says why if
    /// none was known.
    Password(Option<String>),
    /// The server refused, or another problem that waiting won't fix.
    Failed(String),
    /// No connection, or the server can't take it right now: worth trying
    /// again later.
    Offline(String),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SendError::Draft(message)
            | SendError::Failed(message)
            | SendError::Offline(message) => f.write_str(message),
            SendError::Password(Some(reason)) => write!(f, "Sign-in failed: {reason}"),
            SendError::Password(None) => f.write_str("The mail server needs your password."),
        }
    }
}

/// Sends drafts as the account's owner. Cheap to clone.
#[derive(Clone)]
pub struct Mailer(Arc<Inner>);

struct Inner {
    from: Contact,
    storage: Storage,
    route: Route,
}

// One per mailer, behind its Arc: the size difference costs nothing.
#[allow(clippy::large_enum_variant)]
enum Route {
    /// Demo mode: sending only files the mail in Sent.
    Local,
    Smtp {
        server: SmtpServer,
        /// The SMTP password's keychain entry.
        credentials: Credentials,
        /// Tried when there is no SMTP password: most providers use the
        /// IMAP password for SMTP too.
        fallback: Option<Credentials>,
        runtime: tokio::runtime::Handle,
        /// Told about sent mail, to put its copy into the server's Sent.
        sync: Option<SyncHandle>,
        /// Fetches the attachments of forwarded mail.
        downloads: Downloads,
        /// Signs in with OAuth2 (XOAUTH2) instead of a password.
        oauth: Option<crate::oauth::OAuthClient>,
    },
}

/// What SMTP signs in with.
enum SmtpLogin {
    Password(String),
    Token(String),
}

impl Mailer {
    /// A mailer that sends nothing, for demo mode.
    pub fn local(from: Contact, storage: Storage) -> Self {
        Self(Arc::new(Inner {
            from,
            storage,
            route: Route::Local,
        }))
    }

    /// Sends through `server`. `imap_login` is the IMAP account's keychain
    /// entry, used when the SMTP login is the same and has no password of
    /// its own.
    pub fn smtp(
        from: Contact,
        server: SmtpServer,
        imap_login: Option<Credentials>,
        storage: Storage,
        runtime: tokio::runtime::Handle,
        sync: Option<SyncHandle>,
        downloads: Downloads,
    ) -> Self {
        let credentials = Credentials::smtp(&server.username, &server.host);
        Self(Arc::new(Inner {
            from,
            storage,
            route: Route::Smtp {
                server,
                credentials,
                fallback: imap_login,
                runtime,
                sync,
                downloads,
                oauth: None,
            },
        }))
    }

    /// Signs in with OAuth2 from now on (when given a client).
    pub fn with_oauth(self, client: Option<crate::oauth::OAuthClient>) -> Self {
        let Some(client) = client else {
            return self;
        };
        match Arc::try_unwrap(self.0) {
            Ok(mut inner) => {
                if let Route::Smtp { oauth, .. } = &mut inner.route {
                    *oauth = Some(client);
                }
                Self(Arc::new(inner))
            }
            Err(shared) => Self(shared),
        }
    }

    /// Whether drafts really leave the machine.
    pub fn is_local(&self) -> bool {
        matches!(self.0.route, Route::Local)
    }

    /// The account's address, which replies leave out.
    pub fn address(&self) -> &str {
        &self.0.from.email
    }

    /// Sends `draft`, signing in with `password` if given (then saving it in
    /// the keychain once it worked), else with the saved one. The result
    /// says what happened, for the status bar.
    /// What is wrong with a draft, before it is queued: recipients, the
    /// sender's address, the size of the attachments.
    pub fn check(&self, draft: &Draft) -> Result<(), SendError> {
        check(&self.0.from, draft)
    }

    pub fn send(&self, draft: &Draft, password: Option<String>) -> Sending {
        // What is wrong with the draft shows at once, before any file is read.
        if let Err(error) = check(&self.0.from, draft) {
            return Sending(State::Done(Err(error)));
        }
        match &self.0.route {
            Route::Local => {
                // Nothing goes out, so no file is read: Sent lists the names.
                let files: Vec<AttachedFile> = draft
                    .attachments
                    .iter()
                    .map(|attachment| AttachedFile::named(attachment.name(), attachment.size()))
                    .collect();
                let outgoing = match Outgoing::new(&self.0.from, draft, Local::now(), &files) {
                    Ok(outgoing) => outgoing,
                    Err(error) => return Sending(State::Done(Err(error))),
                };
                info!("demo mode: message filed in Sent, nothing sent");
                let pending = self.0.storage.run(move |db| async move {
                    db.store_sent(
                        &outgoing.mail,
                        &outgoing.message_id,
                        &outgoing.references,
                        None,
                        &outgoing.attachments,
                    )
                    .await
                });
                Sending(State::Local(pending))
            }
            Route::Smtp { runtime, .. } => {
                let (sender, receiver) = oneshot::channel();
                let mailer = self.clone();
                let draft = draft.clone();
                runtime.spawn(async move {
                    let result = async {
                        let files = mailer.attached_files(&draft).await?;
                        let outgoing = Outgoing::new(&mailer.0.from, &draft, Local::now(), &files)?;
                        mailer.deliver(outgoing, password).await
                    }
                    .await;
                    if let Err(error) = &result {
                        warn!("sending failed: {}", redact(&error.to_string()));
                    }
                    let _ = sender.send(result);
                });
                Sending(State::Remote(receiver))
            }
        }
    }

    /// The draft's attachments with their content: files read from disk,
    /// forwarded attachments downloaded (or taken from the cache).
    async fn attached_files(&self, draft: &Draft) -> Result<Vec<AttachedFile>, SendError> {
        let Route::Smtp { downloads, .. } = &self.0.route else {
            unreachable!("only SMTP mailers read attachments");
        };
        let mut files = Vec::new();
        for attachment in &draft.attachments {
            let name = attachment.name().to_string();
            let path = match attachment {
                DraftAttachment::File { path, .. } => path.clone(),
                DraftAttachment::Forwarded { id, .. } => {
                    downloads.file(*id).result().await.map_err(|error| {
                        SendError::Failed(format!(
                            "Couldn't get “{name}” from the forwarded mail: {error:#}"
                        ))
                    })?
                }
            };
            let content = tokio::fs::read(&path)
                .await
                .map_err(|error| SendError::Draft(format!("Couldn't read “{name}”: {error}")))?;
            files.push(AttachedFile {
                content_type: content_type_for(&name).to_string(),
                size: content.len() as u64,
                name,
                content,
            });
        }
        Ok(files)
    }

    async fn deliver(
        &self,
        outgoing: Outgoing,
        typed: Option<String>,
    ) -> Result<String, SendError> {
        let Route::Smtp {
            server,
            credentials,
            fallback,
            sync,
            oauth,
            ..
        } = &self.0.route
        else {
            unreachable!("only SMTP mailers deliver");
        };
        let (login, source) = match (oauth, &typed) {
            (Some(oauth), _) => {
                let client = oauth.clone();
                match tokio::task::spawn_blocking(move || client.access_token()).await {
                    Ok(Ok(token)) => (SmtpLogin::Token(token), "OAuth2 token"),
                    Ok(Err(crate::oauth::TokenError::SignInNeeded(reason))) => {
                        return Err(SendError::Failed(format!(
                            "Sign in again in the browser (BlitzMail asks): {reason}"
                        )));
                    }
                    Ok(Err(crate::oauth::TokenError::Failed(error))) => {
                        return Err(SendError::Offline(format!("{error:#}")));
                    }
                    Err(error) => return Err(SendError::Failed(error.to_string())),
                }
            }
            (None, Some(password)) => (SmtpLogin::Password(password.clone()), "typed password"),
            (None, None) => {
                let (password, source) = saved_password(credentials.clone(), fallback.clone())
                    .await
                    .ok_or(SendError::Password(None))?;
                (SmtpLogin::Password(password), source)
            }
        };
        let raw = outgoing.message.formatted();
        info!(
            "sending through {}:{} ({:?}) with the {source}: {} recipients, {}",
            server.host,
            server.port,
            server.transport,
            outgoing.mail.to.len(),
            format_bytes(raw.len() as u64)
        );
        submit(server, &login, outgoing.message.clone()).await?;
        info!("message accepted by the server");

        let mut note = "Message sent".to_string();
        if let Some(password) = typed {
            let credentials = credentials.clone();
            let saved = tokio::task::spawn_blocking(move || credentials.set(&password)).await;
            match saved {
                Ok(Err(error)) => {
                    warn!("keychain: {error:#}");
                    note = format!("Message sent, but {error:#}");
                }
                Ok(Ok(())) => info!("SMTP password saved in the keychain"),
                Err(_) => {}
            }
        }
        let stored = self
            .0
            .storage
            .run(move |db| async move {
                db.store_sent(
                    &outgoing.mail,
                    &outgoing.message_id,
                    &outgoing.references,
                    Some(&raw),
                    &outgoing.attachments,
                )
                .await
            })
            .result()
            .await;
        // The mail is out either way: never report a failure that would
        // make the user send it again.
        match stored {
            Ok(_) => {
                if let Some(sync) = sync {
                    sync.changes_queued();
                }
                Ok(note)
            }
            Err(error) => {
                warn!("sent, but not filed in Sent: {error:#}");
                Ok(format!("Message sent, but not filed in Sent: {error:#}"))
            }
        }
    }
}

/// A draft on its way. Await [`Sending::result`] from any executor.
#[must_use = "sending reports success or why it failed"]
pub struct Sending(State);

enum State {
    Done(Result<String, SendError>),
    Local(Pending<MailId>),
    Remote(oneshot::Receiver<Result<String, SendError>>),
}

impl Sending {
    /// What to tell the user on success.
    pub async fn result(self) -> Result<String, SendError> {
        match self.0 {
            State::Done(result) => result,
            State::Local(pending) => pending
                .result()
                .await
                .map(|_| "Demo mode: filed in Sent, nothing was sent".to_string())
                .map_err(|error| SendError::Failed(format!("{error:#}"))),
            State::Remote(receiver) => receiver.await.unwrap_or_else(|_| {
                Err(SendError::Failed(
                    "The background worker has stopped.".into(),
                ))
            }),
        }
    }
}

/// The saved SMTP password, else the IMAP one, and which it is.
async fn saved_password(
    credentials: Credentials,
    fallback: Option<Credentials>,
) -> Option<(String, &'static str)> {
    tokio::task::spawn_blocking(move || {
        let saved = credentials.get().ok().flatten();
        saved
            .map(|password| (password, "saved SMTP password"))
            .or_else(|| Some((fallback?.get().ok().flatten()?, "IMAP password")))
    })
    .await
    .ok()
    .flatten()
}

/// One SMTP session: connect, sign in, send.
async fn submit(server: &SmtpServer, login: &SmtpLogin, message: Message) -> Result<(), SendError> {
    let builder = match server.transport {
        Transport::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&server.host),
        Transport::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&server.host),
        #[cfg(test)]
        Transport::Plain => Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(
            &server.host,
        )),
    }
    .map_err(|error| SendError::Failed(format!("Could not send: {error}")))?;
    let builder = match login {
        SmtpLogin::Password(password) => {
            builder.credentials(Login::new(server.username.clone(), password.clone()))
        }
        SmtpLogin::Token(token) => builder
            .credentials(Login::new(server.username.clone(), token.clone()))
            .authentication(vec![
                lettre::transport::smtp::authentication::Mechanism::Xoauth2,
            ]),
    };
    let transport = builder
        .port(server.port)
        // Not the machine's name: that would end up in every sent header.
        .hello_name(ClientId::Domain("localhost".into()))
        .timeout(Some(TIMEOUT))
        .build();
    transport.send(message).await.map(drop).map_err(classify)
}

/// Turns lettre's error into what the user can act on.
fn classify(error: lettre::transport::smtp::Error) -> SendError {
    // The server's own words, when it gave any.
    let detail = std::error::Error::source(&error)
        .map(|source| source.to_string())
        .unwrap_or_else(|| error.to_string());
    let code = error.status().map(|code| code.to_string());
    match code.as_deref() {
        // 535: wrong password; 534: e.g. Gmail's "app password required".
        Some("535" | "534") => SendError::Password(Some(detail)),
        _ if error.is_timeout() => {
            SendError::Offline("The mail server did not answer in time.".into())
        }
        _ if error.is_tls() => {
            SendError::Failed(format!("No secure connection to the mail server: {detail}"))
        }
        _ if error.is_permanent() => {
            SendError::Failed(format!("The mail server refused the message: {detail}"))
        }
        _ if error.is_transient() => SendError::Offline(format!(
            "The mail server can't take the message right now: {detail}"
        )),
        // No answer at all: no connection, the server down, DNS.
        _ if !error.is_response() && !error.is_client() => {
            SendError::Offline(format!("No connection to the mail server: {detail}"))
        }
        _ => SendError::Failed(format!("Could not send: {error}")),
    }
}

/// A file to attach, with what goes out.
struct AttachedFile {
    name: String,
    content_type: String,
    size: u64,
    content: Vec<u8>,
}

impl AttachedFile {
    /// Name and size only: for Sent when nothing is sent.
    fn named(name: &str, size: u64) -> Self {
        Self {
            name: name.to_string(),
            content_type: content_type_for(name).to_string(),
            size,
            content: Vec::new(),
        }
    }
}

/// What must hold before anything is read or sent: valid addresses, and
/// attachments small enough for mail servers.
fn check(from: &Contact, draft: &Draft) -> Result<(), SendError> {
    let to = parse_recipients("To", &draft.to)?;
    let cc = parse_recipients("Cc", &draft.cc)?;
    if to.is_empty() && cc.is_empty() {
        return Err(SendError::Draft("Add a recipient first.".into()));
    }
    from.email.parse::<Address>().map_err(|_| {
        SendError::Draft(format!(
            "Your address “{}” in config.toml is not an email address.",
            from.email
        ))
    })?;
    let total: u64 = draft.attachments.iter().map(DraftAttachment::size).sum();
    if total > SEND_LIMIT {
        return Err(SendError::Draft(format!(
            "The attachments are {} together; most mail servers take at most {}.",
            format_bytes(total),
            format_bytes(SEND_LIMIT)
        )));
    }
    Ok(())
}

/// A draft turned into a message, plus what the Sent folder shows of it.
struct Outgoing {
    message: Message,
    mail: NewMail,
    /// What the Sent folder lists as attached.
    attachments: Vec<NewAttachment>,
    /// Without angle brackets.
    message_id: String,
    references: Vec<String>,
}

impl Outgoing {
    fn new(
        from: &Contact,
        draft: &Draft,
        now: DateTime<Local>,
        files: &[AttachedFile],
    ) -> Result<Self, SendError> {
        let to = parse_recipients("To", &draft.to)?;
        let cc = parse_recipients("Cc", &draft.cc)?;
        if to.is_empty() && cc.is_empty() {
            return Err(SendError::Draft("Add a recipient first.".into()));
        }
        let address: Address = from.email.parse().map_err(|_| {
            SendError::Draft(format!(
                "Your address “{}” in config.toml is not an email address.",
                from.email
            ))
        })?;
        let name = from.name.trim();
        let sender = Mailbox::new((!name.is_empty()).then(|| name.to_string()), address);

        let subject = draft.subject.trim();
        let body = draft.body.trim_end();
        let message_id = new_message_id(&from.email);
        let mut builder = Message::builder()
            .from(sender)
            .subject(subject)
            .date(SystemTime::from(now))
            .message_id(Some(format!("<{message_id}>")))
            .user_agent("BlitzMail".into());
        if !to.is_empty() {
            builder = builder.mailbox(header::To::from(to.iter().cloned().collect::<Mailboxes>()));
        }
        if !cc.is_empty() {
            builder = builder.mailbox(header::Cc::from(cc.iter().cloned().collect::<Mailboxes>()));
        }
        if let Some(parent) = &draft.in_reply_to {
            builder = builder.in_reply_to(format!("<{parent}>"));
        }
        if !draft.references.is_empty() {
            let references: Vec<String> = draft
                .references
                .iter()
                .map(|id| format!("<{id}>"))
                .collect();
            builder = builder.references(references.join(" "));
        }
        let built = if files.is_empty() {
            builder
                .header(ContentType::TEXT_PLAIN)
                .body(body.to_string())
        } else {
            let text = SinglePart::builder()
                .header(ContentType::TEXT_PLAIN)
                .body(body.to_string());
            let mut mixed = MultiPart::mixed().singlepart(text);
            for file in files {
                let content_type = ContentType::parse(&file.content_type)
                    .unwrap_or_else(|_| ContentType::parse("application/octet-stream").unwrap());
                mixed = mixed.singlepart(
                    Attached::new(file.name.clone()).body(file.content.clone(), content_type),
                );
            }
            builder.multipart(mixed)
        };
        let message = built
            .map_err(|error| SendError::Draft(format!("The message can't be built: {error}")))?;

        let recipients = to
            .iter()
            .chain(&cc)
            .map(|mailbox| {
                Contact::new(
                    mailbox.name.clone().unwrap_or_default(),
                    mailbox.email.to_string(),
                )
            })
            .collect();
        Ok(Self {
            message,
            attachments: files
                .iter()
                .map(|file| NewAttachment {
                    section: None,
                    name: file.name.clone(),
                    content_type: file.content_type.clone(),
                    size: file.size,
                    // Until the server's copy tells the real part details.
                    encoding: "binary".into(),
                    content_id: None,
                    embedded: false,
                })
                .collect(),
            mail: NewMail {
                folder: Folder::Sent,
                from: from.clone(),
                to: recipients,
                subject: if subject.is_empty() {
                    "(no subject)".into()
                } else {
                    subject.to_string()
                },
                body: body.to_string(),
                date: now,
                unread: false,
            },
            message_id,
            references: draft.references.clone(),
        })
    }
}

/// Parses a typed recipient list (`Name <a@b.c>, d@e.f; …`); the error names
/// the first entry that isn't an address.
fn parse_recipients(field: &str, text: &str) -> Result<Vec<Mailbox>, SendError> {
    split_recipients(text)
        .into_iter()
        .map(|entry| {
            entry.parse::<Mailbox>().map_err(|_| {
                SendError::Draft(format!("{field}: “{entry}” is not an email address."))
            })
        })
        .collect()
}

/// Splits at commas and semicolons, except inside quotes and `<…>`.
fn split_recipients(text: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let (mut start, mut quoted, mut escaped, mut angle) = (0, false, false, false);
    for (ix, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' | ';' if !quoted && !angle => {
                entries.push(&text[start..ix]);
                start = ix + 1;
            }
            _ => {}
        }
    }
    entries.push(&text[start..]);
    entries
        .into_iter()
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect()
}

/// A fresh Message-ID (without brackets) in the sender's domain.
fn new_message_id(from: &str) -> String {
    let domain = from
        .rsplit_once('@')
        .map(|(_, domain)| domain.trim())
        .filter(|domain| {
            !domain.is_empty()
                && domain
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
        .unwrap_or("blitzmail.invalid");
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    // RandomState is seeded randomly per process: unguessable and unique.
    let random = RandomState::new().hash_one(nanos);
    format!("{nanos:x}.{random:016x}@{domain}")
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn me() -> Contact {
        Contact::new("Max Mustermann", "max@example.com")
    }

    fn reply() -> Draft {
        Draft {
            to: "Erika Musterfrau <erika@example.org>".into(),
            cc: "\"Doe, John\" <john@example.net>; team@example.org,".into(),
            subject: "  Re: Grüße aus München ".into(),
            body: "Gerne!\n\n> Mittag?\n\n".into(),
            in_reply_to: Some("parent@example.org".into()),
            references: vec!["root@example.org".into(), "parent@example.org".into()],
            attachments: Vec::new(),
        }
    }

    fn formatted(outgoing: &Outgoing) -> String {
        String::from_utf8(outgoing.message.formatted()).unwrap()
    }

    #[test]
    fn replies_become_threaded_messages() {
        let now = Local.with_ymd_and_hms(2026, 12, 12, 9, 30, 0).unwrap();
        let outgoing = Outgoing::new(&me(), &reply(), now, &[]).unwrap();
        let raw = formatted(&outgoing);
        assert!(
            raw.contains("In-Reply-To: <parent@example.org>\r\n"),
            "{raw}"
        );
        assert!(
            raw.contains("References: <root@example.org> <parent@example.org>\r\n"),
            "{raw}"
        );
        assert!(
            raw.contains("Content-Type: text/plain; charset=utf-8\r\n"),
            "{raw}"
        );
        assert!(!raw.contains("Bcc"), "{raw}");
        assert!(outgoing.message_id.ends_with("@example.com"));

        // Names and subject are encoded where needed; read them back.
        let parsed =
            super::super::parse::parse_message(1, raw.as_bytes(), Folder::Sent, true, None);
        assert_eq!(parsed.mail.from, me());
        assert_eq!(
            parsed.mail.to,
            [
                Contact::new("Erika Musterfrau", "erika@example.org"),
                Contact::new("Doe, John", "john@example.net"),
                Contact::new("", "team@example.org"),
            ]
        );
        assert_eq!(parsed.mail.subject, "Re: Grüße aus München");
        assert_eq!(parsed.mail.body, "Gerne!\n\n> Mittag?");
        assert_eq!(parsed.mail.date, now);
        assert_eq!(
            parsed.message_id.as_deref(),
            Some(outgoing.message_id.as_str())
        );
        assert_eq!(
            parsed.references,
            ["root@example.org", "parent@example.org"]
        );

        // What the Sent folder shows.
        assert_eq!(outgoing.mail.subject, "Re: Grüße aus München");
        assert_eq!(outgoing.mail.to.len(), 3);
        assert_eq!(
            outgoing.mail.to[1],
            Contact::new("Doe, John", "john@example.net")
        );
        assert_eq!(outgoing.mail.date, now);
        assert!(!outgoing.mail.unread);
    }

    #[test]
    fn drafts_need_valid_recipients() {
        let mut draft = reply();
        draft.to = "erika@example.org, not an address".into();
        assert_eq!(
            check(&me(), &draft).err(),
            Some(SendError::Draft(
                "To: “not an address” is not an email address.".into()
            ))
        );
        let empty = Draft::default();
        assert_eq!(
            check(&me(), &empty).err(),
            Some(SendError::Draft("Add a recipient first.".into()))
        );
        let nobody = Contact::new("", "not configured");
        assert!(matches!(
            check(&nobody, &reply()),
            Err(SendError::Draft(message)) if message.contains("config.toml")
        ));
    }

    #[test]
    fn attachments_must_fit_mail_servers() {
        let file = |name: &str, size: u64| DraftAttachment::File {
            path: name.into(),
            name: name.into(),
            size,
        };
        let mut draft = reply();
        draft.attachments = vec![file("a.mov", 20 << 20), file("b.mov", 5 << 20)];
        assert_eq!(check(&me(), &draft), Ok(()));
        draft.attachments.push(file("c.txt", 1));
        assert!(matches!(
            check(&me(), &draft),
            Err(SendError::Draft(reason)) if reason.contains("25")
        ));
    }

    #[test]
    fn recipient_lists_split_outside_quotes() {
        assert_eq!(
            split_recipients("\"Doe, John\" <j@x.org>; a@x.org , ,\"Semi;colon\" <s@x.org>"),
            [
                "\"Doe, John\" <j@x.org>",
                "a@x.org",
                "\"Semi;colon\" <s@x.org>"
            ]
        );
        assert!(split_recipients("  ").is_empty());
    }

    #[test]
    fn message_ids_are_unique_and_in_the_senders_domain() {
        let a = new_message_id("max@example.com");
        let b = new_message_id("max@example.com");
        assert_ne!(a, b);
        assert!(a.ends_with("@example.com"));
        assert!(new_message_id("broken").ends_with("@blitzmail.invalid"));
    }
}
