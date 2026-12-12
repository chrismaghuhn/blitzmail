//! The sync engine against [`FakeServer`]: real IMAP over localhost.

use std::time::Duration;

use chrono::Local;

use tokio::sync::mpsc::UnboundedReceiver;

use super::fake_server::{FakeMailbox, FakeServer, LabelSearch};
use super::fake_smtp::FakeSmtp;
use super::*;
use crate::credentials::{self, Credentials};
use crate::db::OutgoingState;
use crate::db::Storage;
use crate::models::Contact;
use crate::models::draft::{Draft, DraftAttachment, DraftKind};

const PASSWORD: &str = "secret";

fn message(n: u32, subject: &str) -> String {
    format!(
        "From: Lena Hoffmann <lena@example.com>\r\n\
         To: Max <max@example.com>\r\n\
         Subject: {subject}\r\n\
         Date: Fri, 11 Dec 2026 10:0{n}:00 +0100\r\n\
         Message-ID: <m{n}@example.com>\r\n\
         \r\n\
         Hallo, hier ist {subject}.\r\n"
    )
}

struct Harness {
    server: FakeServer,
    db: Database,
    handle: SyncHandle,
    events: UnboundedReceiver<SyncEvent>,
    credentials: Credentials,
}

impl Harness {
    /// Where this test's downloads go.
    fn attachment_cache(&self) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("blitzmail-cache-{}", self.server.port))
    }

    /// Downloads from the fake server into [`Harness::attachment_cache`].
    fn downloads(&self) -> Downloads {
        let port = self.server.port;
        let account = Account {
            host: "127.0.0.1".into(),
            port,
            transport: Transport::Plain,
            username: format!("max+{port}@example.com"),
            oauth: None,
        };
        let runtime = tokio::runtime::Handle::current();
        Downloads::start(account, self.db.clone(), self.attachment_cache(), &runtime)
    }
}

/// A server with three inbox mails ("Rechnung" and "Newsletter" unread), one
/// sent mail, and empty archive and trash.
async fn start(saved_password: Option<&str>) -> Harness {
    let mailboxes = vec![
        FakeMailbox::new("INBOX", None).with(&[
            (message(1, "Rechnung"), &[]),
            (message(2, "Mittagessen"), &["\\Seen"]),
            (message(3, "Newsletter"), &[]),
        ]),
        FakeMailbox::new("Sent", Some("\\Sent"))
            .with(&[(message(4, "Re: Mittagessen"), &["\\Seen"])]),
        FakeMailbox::new("Archive", Some("\\Archive")),
        FakeMailbox::new("Trash", Some("\\Trash")),
    ];
    start_with(mailboxes, Limits::default(), saved_password).await
}

/// An inbox of `count` mails, "Mail 1" (oldest) to "Mail {count}".
fn inbox_of(count: u32) -> Vec<FakeMailbox> {
    let mails: Vec<(String, &[&str])> = (1..=count)
        .map(|n| (message(n, &format!("Mail {n}")), &[][..]))
        .collect();
    vec![FakeMailbox::new("INBOX", None).with(&mails)]
}

async fn start_with(
    mailboxes: Vec<FakeMailbox>,
    limits: Limits,
    saved_password: Option<&str>,
) -> Harness {
    let server = FakeServer::start(PASSWORD, mailboxes).await;
    let db = Database::open_in_memory().await.unwrap();
    launch(server, db, limits, saved_password).await
}

/// Syncs `server` into `db`.
async fn launch(
    server: FakeServer,
    db: Database,
    limits: Limits,
    saved_password: Option<&str>,
) -> Harness {
    credentials::use_mock_keychain();
    // Every test signs in as its own user: they share one mock keychain.
    let username = format!("max+{}@example.com", server.port);
    let credentials = Credentials::imap(&username, "127.0.0.1");
    if let Some(password) = saved_password {
        credentials.set(password).unwrap();
    }
    let account = Account {
        host: "127.0.0.1".into(),
        port: server.port,
        transport: Transport::Plain,
        username,
        oauth: None,
    };
    let (handle, events) = spawn(
        account,
        limits,
        db.clone(),
        &tokio::runtime::Handle::current(),
    );
    Harness {
        server,
        db,
        handle,
        events,
        credentials,
    }
}

impl Harness {
    /// Waits up to 10 s for an event matching `wanted`, skipping others.
    async fn wait_for(&mut self, wanted: impl Fn(&SyncEvent) -> bool) -> SyncEvent {
        let events = &mut self.events;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let event = events.recv().await.expect("the engine stopped");
                if wanted(&event) {
                    return event;
                }
            }
        })
        .await
        .expect("timed out waiting for a sync event")
    }

    async fn synced(&mut self) {
        self.wait_for(
            |event| matches!(event, SyncEvent::Status(text) if text.starts_with("Up to date")),
        )
        .await;
    }

    /// Waits until the engine waits in IDLE: a change made now is news to it.
    async fn idling(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.server.read(|state| state.idling) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the engine never went into IDLE");
    }

    /// The status texts up to and including the next "Up to date".
    async fn statuses_until_synced(&mut self) -> Vec<String> {
        let mut statuses = Vec::new();
        loop {
            let event = self
                .wait_for(|event| matches!(event, SyncEvent::Status(_)))
                .await;
            let SyncEvent::Status(text) = event else {
                unreachable!()
            };
            let done = text.starts_with("Up to date");
            statuses.push(text);
            if done {
                return statuses;
            }
        }
    }

    async fn subjects(&self, folder: Folder) -> Vec<String> {
        let mails = self.db.list(folder, "").await.unwrap();
        mails.into_iter().map(|mail| mail.subject).collect()
    }

    async fn id_of(&self, subject: &str) -> MailId {
        let mails = self.db.list(Folder::Inbox, "").await.unwrap();
        mails
            .iter()
            .find(|mail| mail.subject == subject)
            .unwrap()
            .id
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_every_folder() {
    let mut harness = start(Some(PASSWORD)).await;
    harness.synced().await;

    assert_eq!(
        harness.subjects(Folder::Inbox).await,
        ["Newsletter", "Mittagessen", "Rechnung"]
    );
    assert_eq!(harness.subjects(Folder::Sent).await, ["Re: Mittagessen"]);
    let counts = harness.db.counts().await.unwrap();
    assert_eq!(counts[Folder::Inbox.index()].unread, 2);
    let bodies = harness
        .db
        .bodies(&[harness.id_of("Rechnung").await])
        .await
        .unwrap();
    assert_eq!(bodies[0].1, "Hallo, hier ist Rechnung.");
}

#[tokio::test(flavor = "multi_thread")]
async fn sends_read_flags_and_archiving_to_the_server() {
    let mut harness = start(Some(PASSWORD)).await;
    harness.synced().await;
    let rechnung = harness.id_of("Rechnung").await;
    let newsletter = harness.id_of("Newsletter").await;

    // What the UI does when the user opens one mail and archives another.
    harness.db.mark_read(rechnung).await.unwrap();
    harness
        .db
        .move_to(newsletter, Folder::Archive)
        .await
        .unwrap();
    harness.handle.changes_queued();
    harness.synced().await;

    harness.server.read(|state| {
        let inbox = state.mailboxes.iter().find(|m| m.name == "INBOX").unwrap();
        let rechnung = inbox.messages.iter().find(|m| m.uid == 1).unwrap();
        assert!(rechnung.flags.contains("\\Seen"));
        assert_eq!(inbox.subjects(), ["Rechnung", "Mittagessen"]);
        let archive = state
            .mailboxes
            .iter()
            .find(|m| m.name == "Archive")
            .unwrap();
        assert_eq!(archive.subjects(), ["Newsletter"]);
    });
    assert!(harness.db.pending_changes().await.unwrap().is_empty());
    // The archived mail is the same cached mail under its new uid, not a copy.
    let archived = harness.db.cached_uids("Archive").await.unwrap();
    assert_eq!(archived.values().copied().collect::<Vec<_>>(), [newsletter]);
    assert_eq!(harness.db.count().await.unwrap(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn big_folders_fill_in_rounds_newest_first() {
    let limits = Limits {
        per_round: 3,
        per_day: u64::MAX,
        pause: Duration::ZERO,
    };
    let mut harness = start_with(inbox_of(8), limits, Some(PASSWORD)).await;
    let statuses = harness.statuses_until_synced().await;
    let progress: Vec<&str> = statuses
        .iter()
        .map(String::as_str)
        .filter(|text| text.starts_with("Downloading older mail"))
        .collect();
    assert_eq!(
        progress,
        [
            "Downloading older mail · 5 to go",
            "Downloading older mail · 2 to go"
        ]
    );
    harness.server.read(|state| {
        let fetched: Vec<&[u32]> = state.fetched.iter().map(|(_, uids)| &uids[..]).collect();
        assert_eq!(fetched, [&[6, 7, 8][..], &[3, 4, 5], &[1, 2]]);
    });
    assert_eq!(harness.subjects(Folder::Inbox).await.len(), 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daily_limit_holds_older_mail_back_but_not_new_mail() {
    // Room for three mails a day, in rounds of two.
    let size = message(1, "Mail 1").len() as u64;
    let limits = Limits {
        per_round: 2,
        per_day: 3 * size,
        pause: Duration::ZERO,
    };
    let mut harness = start_with(inbox_of(8), limits, Some(PASSWORD)).await;
    let statuses = harness.statuses_until_synced().await;
    let last = statuses.last().unwrap();
    assert!(
        last.ends_with("· 4 older mails follow tomorrow (daily download limit)"),
        "{last}"
    );
    // Two rounds fit: the four newest are here.
    assert_eq!(
        harness.subjects(Folder::Inbox).await,
        ["Mail 8", "Mail 7", "Mail 6", "Mail 5"]
    );
    assert_eq!(harness.db.downloaded_on(&today()).await.unwrap(), 4 * size);

    // New mail still comes in; older mail still waits.
    harness
        .server
        .change(|state| state.mailbox("INBOX").add(message(9, "Mail 9"), &[]));
    harness.synced().await;
    assert_eq!(
        harness.subjects(Folder::Inbox).await,
        ["Mail 9", "Mail 8", "Mail 7", "Mail 6", "Mail 5"]
    );
}

/// A Gmail account: "Rechnung" (unread) and "Mittagessen" in the inbox, one
/// sent mail, and "Alt", archived. All Mail holds all four, with labels.
fn gmail_mailboxes() -> Vec<FakeMailbox> {
    let (rechnung, mittagessen) = (message(1, "Rechnung"), message(2, "Mittagessen"));
    let (reply, alt) = (message(4, "Re: Mittagessen"), message(5, "Alt"));
    let mut all_mail = FakeMailbox::new("[Gmail]/All Mail", Some("\\All"));
    all_mail.add_labeled(rechnung.clone(), &[], &["\\Inbox"]);
    all_mail.add_labeled(
        mittagessen.clone(),
        &["\\Seen"],
        &["\\Inbox", "\\Important"],
    );
    all_mail.add_labeled(reply.clone(), &["\\Seen"], &["\\Sent"]);
    all_mail.add_labeled(alt, &["\\Seen"], &["Reisen"]);
    vec![
        FakeMailbox::new("INBOX", None).with(&[(rechnung, &[]), (mittagessen, &["\\Seen"])]),
        FakeMailbox::new("[Gmail]/Sent Mail", Some("\\Sent")).with(&[(reply, &["\\Seen"])]),
        all_mail,
        FakeMailbox::new("[Gmail]/Trash", Some("\\Trash")),
    ]
}

async fn start_gmail(label_search: LabelSearch, db: Database) -> Harness {
    let server = FakeServer::start_gmail(PASSWORD, gmail_mailboxes(), label_search).await;
    launch(server, db, Limits::default(), Some(PASSWORD)).await
}

#[tokio::test(flavor = "multi_thread")]
async fn gmail_archive_holds_only_archived_mail() {
    let mut harness = start_gmail(
        LabelSearch::Works,
        Database::open_in_memory().await.unwrap(),
    )
    .await;
    harness.synced().await;
    assert_eq!(
        harness.subjects(Folder::Inbox).await,
        ["Mittagessen", "Rechnung"]
    );
    assert_eq!(harness.subjects(Folder::Sent).await, ["Re: Mittagessen"]);
    assert_eq!(harness.subjects(Folder::Archive).await, ["Alt"]);
    assert_eq!(harness.db.count().await.unwrap(), 4, "every mail once");

    // Archiving takes the inbox label away, and the mail stays one mail.
    let rechnung = harness.id_of("Rechnung").await;
    harness.db.move_to(rechnung, Folder::Archive).await.unwrap();
    harness.handle.changes_queued();
    harness.synced().await;
    harness.server.read(|state| {
        let inbox = state.mailboxes.iter().find(|m| m.name == "INBOX").unwrap();
        assert_eq!(inbox.subjects(), ["Mittagessen"]);
        let all_mail = state
            .mailboxes
            .iter()
            .find(|m| m.name == "[Gmail]/All Mail")
            .unwrap();
        assert_eq!(all_mail.messages.len(), 4, "moved, not copied");
        assert!(all_mail.messages[0].labels.is_empty());
    });
    assert_eq!(harness.subjects(Folder::Archive).await, ["Alt", "Rechnung"]);
    assert_eq!(harness.db.count().await.unwrap(), 4);
    let in_all_mail = harness.db.cached_uids("[Gmail]/All Mail").await.unwrap();
    assert_eq!(
        in_all_mail.get(&1),
        Some(&rechnung),
        "the same mail, now in All Mail"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn gmail_duplicates_from_before_are_cleaned_up() {
    // What BlitzMail cached before it knew labels: all of All Mail.
    let db = Database::open_in_memory().await.unwrap();
    db.set_mailbox(Folder::Archive, "[Gmail]/All Mail", 1)
        .await
        .unwrap();
    let cached: Vec<SyncedMail> = gmail_mailboxes()[2]
        .messages
        .iter()
        .map(|m| parse::parse_message(m.uid, m.raw.as_bytes(), Folder::Archive, true, None))
        .collect();
    db.store_synced("[Gmail]/All Mail", Folder::Archive, &cached)
        .await
        .unwrap();

    let mut harness = start_gmail(LabelSearch::Works, db).await;
    harness.synced().await;
    assert_eq!(harness.subjects(Folder::Archive).await, ["Alt"]);
    assert_eq!(harness.db.count().await.unwrap(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_working_label_search_the_gmail_archive_shows_all_mail() {
    for label_search in [LabelSearch::Refused, LabelSearch::Ignored] {
        let mut harness =
            start_gmail(label_search, Database::open_in_memory().await.unwrap()).await;
        harness.synced().await;
        // As before Gmail labels: everything, but synced all the same.
        assert_eq!(
            harness.subjects(Folder::Archive).await.len(),
            4,
            "{label_search:?}"
        );
        assert_eq!(harness.subjects(Folder::Inbox).await.len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn refused_searches_are_errors_not_empty_mailboxes() {
    let server = FakeServer::start(PASSWORD, inbox_of(3)).await;
    let client = connection::connect("127.0.0.1", server.port, Transport::Plain)
        .await
        .unwrap();
    let mut session = client
        .login("max@example.com", PASSWORD)
        .await
        .map_err(|(error, _)| error)
        .unwrap();
    session.select("INBOX").await.unwrap();

    let error = uid_search(&mut session, "BOGUS").await.unwrap_err();
    assert!(is_refusal(&error), "{error:#}");
    // async-imap's own search hides the refusal: no uids, as for an empty
    // mailbox. That is why the engine doesn't use it.
    assert!(session.uid_search("BOGUS").await.unwrap().is_empty());
    assert_eq!(uid_search(&mut session, "ALL").await.unwrap().len(), 3);
}

/// A plain mail, and "Rechnung" with a PDF ("%PDF-1.4\n") as part 2.
fn inbox_with_invoice() -> Vec<FakeMailbox> {
    let mut inbox = FakeMailbox::new("INBOX", None);
    inbox.add(message(1, "Hallo"), &[]);
    inbox.add_with_parts(
        message(2, "Rechnung"),
        INVOICE_STRUCTURE,
        &[("2", "JVBERi0x\r\nLjQK")],
    );
    vec![inbox]
}

const INVOICE_STRUCTURE: &str = r#"(("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 20 1 NIL NIL NIL)("APPLICATION" "PDF" ("NAME" "Rechnung.pdf") NIL NIL "BASE64" 14 NIL ("ATTACHMENT" ("FILENAME" "Rechnung.pdf")) NIL) "MIXED" ("BOUNDARY" "b") NIL NIL)"#;

async fn with_attachments(db: &Database) -> Vec<String> {
    let found = db.list(Folder::Inbox, "has:attachment").await.unwrap();
    found.into_iter().map(|mail| mail.subject).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn attachments_are_known_after_the_sync() {
    let mut harness = start_with(inbox_with_invoice(), Limits::default(), Some(PASSWORD)).await;
    harness.synced().await;
    assert_eq!(with_attachments(&harness.db).await, ["Rechnung"]);
    let rechnung = harness.id_of("Rechnung").await;
    let attachments = harness.db.attachments_of(&[rechnung]).await.unwrap();
    assert_eq!(attachments.len(), 1);
    assert_eq!(
        (
            attachments[0].name.as_str(),
            attachments[0].section.as_deref()
        ),
        ("Rechnung.pdf", Some("2"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mail_cached_before_gets_its_attachments_looked_up() {
    let server = FakeServer::start(PASSWORD, inbox_with_invoice()).await;
    let db = Database::open_in_memory().await.unwrap();
    db.set_mailbox(Folder::Inbox, "INBOX", 1).await.unwrap();
    let cached: Vec<SyncedMail> = [(1, "Hallo"), (2, "Rechnung")]
        .into_iter()
        .map(|(uid, subject)| {
            let raw = message(uid, subject);
            parse::parse_message(uid, raw.as_bytes(), Folder::Inbox, false, None)
        })
        .collect();
    db.store_synced("INBOX", Folder::Inbox, &cached)
        .await
        .unwrap();
    assert_eq!(db.count_unknown_structure("INBOX").await.unwrap(), 2);

    let mut harness = launch(server, db, Limits::default(), Some(PASSWORD)).await;
    harness.synced().await;
    assert_eq!(
        harness.db.count_unknown_structure("INBOX").await.unwrap(),
        0
    );
    assert_eq!(with_attachments(&harness.db).await, ["Rechnung"]);
    harness
        .server
        .read(|state| assert!(state.fetched.is_empty(), "nothing downloaded again"));
}

#[tokio::test(flavor = "multi_thread")]
async fn attachments_download_on_demand_into_the_cache() {
    let mut harness = start_with(inbox_with_invoice(), Limits::default(), Some(PASSWORD)).await;
    harness.synced().await;
    let rechnung = harness.id_of("Rechnung").await;
    let attachment = harness
        .db
        .attachments_of(&[rechnung])
        .await
        .unwrap()
        .remove(0);
    let cache = harness.attachment_cache();
    let runtime = tokio::runtime::Handle::current();
    let downloads = harness.downloads();

    let file = downloads.file(attachment.id).result().await.unwrap();
    assert_eq!(file.file_name().unwrap(), "Rechnung.pdf");
    assert_eq!(std::fs::read(&file).unwrap(), b"%PDF-1.4\n");
    #[cfg(windows)]
    {
        let mark = std::fs::read_to_string(format!("{}:Zone.Identifier", file.display()));
        assert!(
            mark.unwrap().contains("ZoneId=3"),
            "marked as from the internet"
        );
    }
    // Once more: from the cache, the server isn't asked again.
    assert_eq!(downloads.file(attachment.id).result().await.unwrap(), file);
    assert_eq!(harness.server.read(|state| state.parts_fetched), 1);

    let copy = cache.join("Kopie.pdf");
    downloads
        .save(attachment.id, copy.clone())
        .result()
        .await
        .unwrap();
    assert_eq!(std::fs::read(&copy).unwrap(), b"%PDF-1.4\n");

    // Without an account there is nothing to download from.
    let demo = Downloads::local(harness.db.clone(), cache.join("demo"), &runtime);
    let error = demo.file(attachment.id).result().await.unwrap_err();
    assert!(error.to_string().contains("demo"), "{error}");
    let _ = std::fs::remove_dir_all(&cache);
}

#[tokio::test(flavor = "multi_thread")]
async fn html_of_mail_cached_before_is_looked_up_on_the_server() {
    let mut inbox = FakeMailbox::new("INBOX", None);
    inbox.add(
        "From: News <news@example.com>\r\nSubject: Newsletter\r\nMessage-ID: <n1@example.com>\r\n\
         MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n\
         --b\r\nContent-Type: text/plain\r\n\r\nHallo\r\n\
         --b\r\nContent-Type: text/html\r\n\r\n<p>Hallo <b>HTML</b></p>\r\n--b--\r\n"
            .to_string(),
        &[],
    );
    let mut harness = start_with(vec![inbox], Limits::default(), Some(PASSWORD)).await;
    harness.synced().await;
    let id = harness.id_of("Newsletter").await;
    let stored = harness.db.contents(&[id]).await.unwrap().remove(0);
    assert!(
        stored.html.unwrap().contains("<b>HTML</b>"),
        "synced with its HTML"
    );

    // As if cached by an older version: the HTML is looked up when opened.
    harness.db.forget_html(id).await.unwrap();
    assert!(!harness.db.contents(&[id]).await.unwrap()[0].html_known);
    let html = harness.downloads().html(id).result().await.unwrap();
    assert!(html.unwrap().contains("<b>HTML</b>"));
    let stored = harness.db.contents(&[id]).await.unwrap().remove(0);
    assert!(stored.html_known && stored.html.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn list_headers_of_mail_cached_before_are_looked_up() {
    let mut inbox = FakeMailbox::new("INBOX", None);
    inbox.add(
        "From: News <news@example.com>\r\nSubject: Newsletter\r\nMessage-ID: <n1@example.com>\r\n\
         List-Unsubscribe: <https://example.com/u>\r\n\r\nHallo\r\n"
            .to_string(),
        &[],
    );
    inbox.add(message(2, "Persönlich"), &[]);
    let mut harness = start_with(vec![inbox], Limits::default(), Some(PASSWORD)).await;
    harness.synced().await;
    let newsletters = harness
        .db
        .list(Folder::Inbox, "is:newsletter")
        .await
        .unwrap();
    assert_eq!(newsletters.len(), 1, "known right away for new mail");

    harness.db.forget_headers().await.unwrap();
    assert!(
        harness
            .db
            .list(Folder::Inbox, "is:newsletter")
            .await
            .unwrap()
            .is_empty()
    );
    harness.handle.changes_queued();
    harness.synced().await;
    let newsletters = harness
        .db
        .list(Folder::Inbox, "is:newsletter")
        .await
        .unwrap();
    assert_eq!(
        newsletters[0].subject, "Newsletter",
        "looked up by the next round"
    );
    assert_eq!(
        harness
            .db
            .list(Folder::Inbox, "is:personal")
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn oauth_accounts_sign_in_in_the_browser_then_sync_with_xoauth2() {
    // The token endpoint renews with the refresh token; the IMAP server
    // takes that access token (and nothing else).
    let (token_url, _) = crate::oauth::tests::token_server(vec![(
        200,
        r#"{"access_token":"ya29.fresh","expires_in":3599}"#.into(),
    )]);
    let server = FakeServer::start("ya29.fresh", inbox_of(2)).await;
    let db = Database::open_in_memory().await.unwrap();
    let username = format!("oauth+{}@example.com", server.port);
    let oauth = crate::oauth::tests::client(&token_url, &username);
    let account = Account {
        host: "127.0.0.1".into(),
        port: server.port,
        transport: Transport::Plain,
        username: username.clone(),
        oauth: Some(oauth),
    };
    let (handle, events) = spawn(
        account,
        Limits::default(),
        db.clone(),
        &tokio::runtime::Handle::current(),
    );
    let mut harness = Harness {
        server,
        db,
        handle,
        events,
        credentials: Credentials::imap(&username, "127.0.0.1"),
    };
    // Nobody signed in yet: the window is asked for the browser sign-in.
    let asked = harness
        .wait_for(|event| matches!(event, SyncEvent::NeedsOAuth { .. }))
        .await;
    assert!(matches!(asked, SyncEvent::NeedsOAuth { .. }));
    // As if the browser sign-in stored its refresh token:
    Credentials::oauth(&username, &token_url)
        .set("refresh-1")
        .unwrap();
    harness.handle.signed_in();
    harness.synced().await;
    assert_eq!(harness.subjects(Folder::Inbox).await.len(), 2);
    assert!(
        harness.credentials.get().unwrap().is_none(),
        "no password was stored for an OAuth2 account"
    );
}

#[test]
fn counts_have_thousands_separators() {
    assert_eq!(count(7), "7");
    assert_eq!(count(999), "999");
    assert_eq!(count(48_123), "48,123");
    assert_eq!(count(1_234_567), "1,234,567");
}

#[tokio::test(flavor = "multi_thread")]
async fn stars_unread_and_deleting_reach_the_server_and_come_back() {
    let mut harness = start(Some(PASSWORD)).await;
    harness.synced().await;
    let mittagessen = harness.id_of("Mittagessen").await;
    let rechnung = harness.id_of("Rechnung").await;
    let newsletter = harness.id_of("Newsletter").await;

    harness.db.set_unread(mittagessen, true).await.unwrap();
    harness.db.set_flagged(rechnung, true).await.unwrap();
    harness.db.set_flagged(rechnung, false).await.unwrap();
    harness.db.set_flagged(rechnung, true).await.unwrap();
    assert_eq!(
        harness.db.pending_changes().await.unwrap().len(),
        2,
        "one flags change per mail, however often it changed"
    );
    harness.db.move_to(newsletter, Folder::Trash).await.unwrap();
    harness.handle.changes_queued();
    harness.synced().await;
    harness.server.read(|state| {
        let inbox = state.mailboxes.iter().find(|m| m.name == "INBOX").unwrap();
        let flags = |uid: u32| &inbox.messages.iter().find(|m| m.uid == uid).unwrap().flags;
        assert!(!flags(2).contains("\\Seen"), "Mittagessen unread again");
        assert!(flags(1).contains("\\Flagged"), "Rechnung starred");
        assert!(!flags(1).contains("\\Seen"), "and still unread");
        let trash = state.mailboxes.iter().find(|m| m.name == "Trash").unwrap();
        assert_eq!(trash.subjects(), ["Newsletter"]);
    });

    // A star from another client arrives, too.
    harness.idling().await;
    harness.server.change(|state| {
        let inbox = state.mailbox("INBOX");
        let mail = inbox.messages.iter_mut().find(|m| m.uid == 2).unwrap();
        mail.flags.insert("\\Flagged".into());
    });
    harness.synced().await;
    let starred = harness.db.list(Folder::Inbox, "is:starred").await.unwrap();
    let starred: Vec<&str> = starred.iter().map(|mail| mail.subject.as_str()).collect();
    assert_eq!(starred, ["Mittagessen", "Rechnung"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_makes_a_trash_mailbox_if_there_is_none() {
    let mut harness = start_with(inbox_of(2), Limits::default(), Some(PASSWORD)).await;
    harness.synced().await;
    let mail = harness.id_of("Mail 2").await;
    harness.db.move_to(mail, Folder::Trash).await.unwrap();
    harness.handle.changes_queued();
    harness.synced().await;
    harness.server.read(|state| {
        let trash = state.mailboxes.iter().find(|m| m.name == "Trash").unwrap();
        assert_eq!(trash.subjects(), ["Mail 2"]);
    });
    assert_eq!(harness.subjects(Folder::Trash).await, ["Mail 2"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn new_mail_arrives_through_idle() {
    let mut harness = start(Some(PASSWORD)).await;
    harness.synced().await;

    harness
        .server
        .change(|state| state.mailbox("INBOX").add(message(5, "Neue Mail"), &[]));
    harness.synced().await;
    assert_eq!(harness.subjects(Folder::Inbox).await[0], "Neue Mail");
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_from_other_clients_reach_the_cache() {
    let mut harness = start(Some(PASSWORD)).await;
    harness.synced().await;
    let newsletter = harness.id_of("Newsletter").await;
    let mittagessen = harness.id_of("Mittagessen").await;

    harness.server.change(|state| {
        let inbox = state.mailbox("INBOX");
        inbox.messages.retain(|message| message.uid != 2);
        let newsletter = inbox.messages.iter_mut().find(|m| m.uid == 3).unwrap();
        newsletter.flags.insert("\\Seen".into());
    });
    let changed = harness
        .wait_for(|event| matches!(event, SyncEvent::MailChanged(ids) if !ids.is_empty()))
        .await;
    let SyncEvent::MailChanged(mut ids) = changed else {
        unreachable!()
    };
    ids.sort();
    let mut expected = vec![newsletter, mittagessen];
    expected.sort();
    assert_eq!(ids, expected);
    harness.synced().await;
    assert_eq!(
        harness.subjects(Folder::Inbox).await,
        ["Newsletter", "Rechnung"]
    );
    assert_eq!(
        harness.db.counts().await.unwrap()[Folder::Inbox.index()].unread,
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_for_the_password_and_keeps_it_in_the_keychain() {
    let mut harness = start(None).await;
    let asked = harness
        .wait_for(|event| matches!(event, SyncEvent::NeedsPassword { .. }))
        .await;
    assert_eq!(asked, SyncEvent::NeedsPassword { reason: None });

    harness.handle.sign_in("wrong".into());
    let refused = harness
        .wait_for(|event| matches!(event, SyncEvent::NeedsPassword { .. }))
        .await;
    let SyncEvent::NeedsPassword {
        reason: Some(reason),
    } = refused
    else {
        panic!("expected a reason, got {refused:?}");
    };
    assert!(reason.contains("Sign-in failed"), "{reason}");
    assert_eq!(
        harness.credentials.get().unwrap(),
        None,
        "a wrong password isn't kept"
    );

    harness.handle.sign_in(PASSWORD.into());
    harness.synced().await;
    assert_eq!(
        harness.credentials.get().unwrap().as_deref(),
        Some(PASSWORD)
    );
    assert_eq!(harness.subjects(Folder::Inbox).await.len(), 3);
}

/// The account as the SMTP server knows it.
fn smtp_server(port: u16, username: &str) -> SmtpServer {
    SmtpServer {
        host: "127.0.0.1".into(),
        port,
        transport: Transport::Plain,
        username: username.into(),
    }
}

fn me() -> Contact {
    Contact::new("Max Mustermann", "max@example.com")
}

fn reply_to_rechnung() -> Draft {
    Draft {
        to: "Lena Hoffmann <lena@example.com>".into(),
        subject: "Re: Rechnung".into(),
        body: "Danke, ist bezahlt.\n\n> Hallo, hier ist Rechnung.".into(),
        in_reply_to: Some("m1@example.com".into()),
        references: vec!["m1@example.com".into()],
        ..Draft::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sent_mail_goes_out_by_smtp_and_into_the_servers_sent_mailbox() {
    let mut harness = start(Some(PASSWORD)).await;
    harness.synced().await;
    let username = format!("max+{}@example.com", harness.server.port);
    // Same login as IMAP, no SMTP password of its own: the IMAP one is used.
    let smtp = FakeSmtp::start(&username, PASSWORD).await;
    let runtime = tokio::runtime::Handle::current();
    let mailer = Mailer::smtp(
        me(),
        smtp_server(smtp.port, &username),
        Some(harness.credentials.clone()),
        Storage::start(harness.db.clone(), &runtime),
        runtime,
        Some(harness.handle.clone()),
        harness.downloads(),
    );

    let sent = mailer.send(&reply_to_rechnung(), None).result().await;
    assert_eq!(sent, Ok("Message sent".to_string()));
    let received = smtp.received();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].from, "max@example.com");
    assert_eq!(received[0].to, ["lena@example.com"]);
    assert!(
        received[0]
            .data
            .contains("In-Reply-To: <m1@example.com>\r\n")
    );

    // The engine files the copy and syncs Sent, where it meets the local mail.
    harness.synced().await;
    harness.server.read(|state| {
        let sent = state.mailboxes.iter().find(|m| m.name == "Sent").unwrap();
        assert_eq!(sent.subjects(), ["Re: Mittagessen", "Re: Rechnung"]);
        assert!(sent.messages[1].flags.contains("\\Seen"));
        // The very same message (SMTP adds a line break to end the data).
        assert_eq!(sent.messages[1].raw, received[0].data.trim_end());
    });
    assert_eq!(
        harness.subjects(Folder::Sent).await,
        ["Re: Rechnung", "Re: Mittagessen"]
    );
    assert_eq!(harness.db.cached_uids("Sent").await.unwrap().len(), 2);
    assert!(harness.db.sent_copies().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn forwards_carry_the_originals_attachments_and_new_files() {
    let mut harness = start_with(inbox_with_invoice(), Limits::default(), Some(PASSWORD)).await;
    harness.synced().await;
    let rechnung = harness.id_of("Rechnung").await;
    let invoice = harness
        .db
        .attachments_of(&[rechnung])
        .await
        .unwrap()
        .remove(0);
    let username = format!("max+{}@example.com", harness.server.port);
    let smtp = FakeSmtp::start(&username, PASSWORD).await;
    let runtime = tokio::runtime::Handle::current();
    let mailer = Mailer::smtp(
        me(),
        smtp_server(smtp.port, &username),
        Some(harness.credentials.clone()),
        Storage::start(harness.db.clone(), &runtime),
        runtime,
        None,
        harness.downloads(),
    );
    let cache = harness.attachment_cache();
    std::fs::create_dir_all(&cache).unwrap();
    let notes = cache.join("Notizen.txt");
    std::fs::write(&notes, "Bitte prüfen.").unwrap();
    let draft = Draft {
        to: "Anna <anna@example.com>".into(),
        subject: "Fwd: Rechnung".into(),
        body: "Siehe Anhang.".into(),
        attachments: vec![
            DraftAttachment::Forwarded {
                id: invoice.id,
                name: invoice.name.clone(),
                size: invoice.file_size(),
            },
            DraftAttachment::File {
                path: notes.clone(),
                name: "Notizen.txt".into(),
                size: 14,
            },
        ],
        ..Draft::default()
    };

    let sent = mailer.send(&draft, None).result().await;
    assert_eq!(sent, Ok("Message sent".to_string()));
    let received = smtp.received();
    let message = mail_parser::MessageParser::default()
        .parse(received[0].data.as_bytes())
        .unwrap();
    assert_eq!(message.body_text(0).as_deref(), Some("Siehe Anhang."));
    let attached: Vec<(String, Vec<u8>)> = message
        .attachments()
        .map(|part| {
            let name = part.attachment_name().unwrap_or_default().to_string();
            (name, part.decoded().to_vec())
        })
        .collect();
    assert_eq!(
        attached,
        [
            ("Rechnung.pdf".to_string(), b"%PDF-1.4\n".to_vec()),
            (
                "Notizen.txt".to_string(),
                "Bitte prüfen.".as_bytes().to_vec()
            ),
        ]
    );
    // Sent shows the paperclip and the names until the server's copy is synced.
    let sent = harness
        .db
        .list(Folder::Sent, "has:attachment")
        .await
        .unwrap();
    assert_eq!(sent.len(), 1);
    let names: Vec<String> = harness
        .db
        .attachments_of(&[sent[0].id])
        .await
        .unwrap()
        .into_iter()
        .map(|attachment| attachment.name)
        .collect();
    assert_eq!(names, ["Rechnung.pdf", "Notizen.txt"]);

    // A file that is gone by now stops the send before anything goes out.
    std::fs::remove_file(&notes).unwrap();
    let failed = mailer.send(&draft, None).result().await;
    assert!(
        matches!(&failed, Err(SendError::Draft(reason)) if reason.contains("Notizen.txt")),
        "{failed:?}"
    );
    assert_eq!(smtp.received().len(), 1);
    let _ = std::fs::remove_dir_all(&cache);
}

#[tokio::test(flavor = "multi_thread")]
async fn sending_asks_for_a_password_until_one_works_and_keeps_it() {
    credentials::use_mock_keychain();
    let db = Database::open_in_memory().await.unwrap();
    let runtime = tokio::runtime::Handle::current();
    let storage = Storage::start(db.clone(), &runtime);
    // A username no other test uses: they share one mock keychain.
    let username = format!("anna+{}@example.com", std::process::id());
    let smtp = FakeSmtp::start(&username, "smtp-secret").await;
    let imap_login = Credentials::imap(&username, "imap.example.com");
    imap_login.set("imap-secret").unwrap();
    let mailer = Mailer::smtp(
        me(),
        smtp_server(smtp.port, &username),
        Some(imap_login),
        storage,
        runtime.clone(),
        None,
        Downloads::local(db.clone(), std::env::temp_dir(), &runtime),
    );
    let draft = reply_to_rechnung();

    // The IMAP password is tried and refused.
    let refused = mailer.send(&draft, None).result().await;
    assert!(
        matches!(&refused, Err(SendError::Password(Some(reason))) if reason.contains("5.7.8")),
        "{refused:?}"
    );
    let wrong = mailer.send(&draft, Some("guess".into())).result().await;
    assert!(matches!(wrong, Err(SendError::Password(Some(_)))));
    assert!(smtp.received().is_empty());
    assert!(db.list(Folder::Sent, "").await.unwrap().is_empty());

    let sent = mailer
        .send(&draft, Some("smtp-secret".into()))
        .result()
        .await;
    assert_eq!(sent, Ok("Message sent".to_string()));
    let saved = Credentials::smtp(&username, "127.0.0.1").get().unwrap();
    assert_eq!(saved.as_deref(), Some("smtp-secret"));
    // From now on the saved password does it.
    assert!(mailer.send(&draft, None).result().await.is_ok());
    assert_eq!(smtp.received().len(), 2);
    assert_eq!(db.list(Folder::Sent, "").await.unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn sending_without_any_password_asks_for_one() {
    credentials::use_mock_keychain();
    let db = Database::open_in_memory().await.unwrap();
    let runtime = tokio::runtime::Handle::current();
    let smtp = FakeSmtp::start("nobody", "x").await;
    let mailer = Mailer::smtp(
        me(),
        smtp_server(smtp.port, &format!("nobody+{}@example.com", smtp.port)),
        None,
        Storage::start(db.clone(), &runtime),
        runtime.clone(),
        None,
        Downloads::local(db, std::env::temp_dir(), &runtime),
    );
    let result = mailer.send(&reply_to_rechnung(), None).result().await;
    assert_eq!(result, Err(SendError::Password(None)));
}

/// A mailer for `username` at a fake SMTP server on `port`, with the SMTP
/// password saved.
fn outbox_mailer(db: &Database, port: u16, username: &str, password: &str) -> Mailer {
    credentials::use_mock_keychain();
    Credentials::smtp(username, "127.0.0.1")
        .set(password)
        .unwrap();
    let runtime = tokio::runtime::Handle::current();
    Mailer::smtp(
        me(),
        smtp_server(port, username),
        None,
        Storage::start(db.clone(), &runtime),
        runtime.clone(),
        None,
        Downloads::local(db.clone(), std::env::temp_dir(), &runtime),
    )
}

async fn next_event(events: &mut UnboundedReceiver<OutboxEvent>) -> OutboxEvent {
    tokio::time::timeout(Duration::from_secs(20), events.recv())
        .await
        .expect("the outbox reports")
        .expect("the outbox runs")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_outbox_sends_what_is_due_and_nothing_taken_back() {
    let db = Database::open_in_memory().await.unwrap();
    let username = format!("otto+{}@example.com", std::process::id());
    let smtp = FakeSmtp::start(&username, "secret").await;
    let outbox = Outbox::start(
        db.clone(),
        outbox_mailer(&db, smtp.port, &username, "secret"),
        &tokio::runtime::Handle::current(),
    );
    let mut events = outbox.take_events().unwrap();
    let later = Local::now() + chrono::Duration::seconds(30);
    let undone = db
        .enqueue(DraftKind::New, &reply_to_rechnung(), later)
        .await
        .unwrap();
    let due = db
        .enqueue(DraftKind::Reply, &reply_to_rechnung(), Local::now())
        .await
        .unwrap();
    outbox.wake();
    let event = next_event(&mut events).await;
    assert!(
        matches!(event, OutboxEvent::Sent { id, .. } if id == due),
        "{event:?}"
    );
    assert_eq!(smtp.received().len(), 1);
    // Taken back before it was due ("undo send"): it never goes.
    assert!(db.take_outgoing(undone).await.unwrap().is_some());
    assert!(db.outgoing().await.unwrap().is_empty());
    assert_eq!(db.list(Folder::Sent, "").await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn without_a_connection_the_outbox_tries_again_later() {
    let db = Database::open_in_memory().await.unwrap();
    // A port nothing listens on.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let username = format!("offline+{}@example.com", std::process::id());
    let outbox = Outbox::start(
        db.clone(),
        outbox_mailer(&db, closed, &username, "secret"),
        &tokio::runtime::Handle::current(),
    );
    let mut events = outbox.take_events().unwrap();
    let id = db
        .enqueue(DraftKind::New, &reply_to_rechnung(), Local::now())
        .await
        .unwrap();
    outbox.wake();
    let event = next_event(&mut events).await;
    let OutboxEvent::Retrying {
        id: retried, at, ..
    } = event
    else {
        panic!("{event:?}")
    };
    assert_eq!(retried, id);
    assert!(
        at > Local::now() + chrono::Duration::seconds(20),
        "about 30 s later"
    );
    let waiting = db.outgoing().await.unwrap().remove(0);
    assert_eq!(
        (waiting.state, waiting.attempts),
        (OutgoingState::Waiting, 1)
    );
    assert!(waiting.error.unwrap().contains("No connection"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_password_waits_for_the_user() {
    let db = Database::open_in_memory().await.unwrap();
    let username = format!("refused+{}@example.com", std::process::id());
    let smtp = FakeSmtp::start(&username, "right").await;
    let outbox = Outbox::start(
        db.clone(),
        outbox_mailer(&db, smtp.port, &username, "wrong"),
        &tokio::runtime::Handle::current(),
    );
    let mut events = outbox.take_events().unwrap();
    db.enqueue(DraftKind::New, &reply_to_rechnung(), Local::now())
        .await
        .unwrap();
    outbox.wake();
    let event = next_event(&mut events).await;
    assert!(
        matches!(event, OutboxEvent::Failed { password: true, .. }),
        "{event:?}"
    );
    assert_eq!(db.outgoing().await.unwrap()[0].state, OutgoingState::Failed);
    assert!(
        db.next_outgoing().await.unwrap().is_none(),
        "no retry by itself"
    );
}

#[test]
fn gmail_files_sent_mail_itself() {
    assert!(files_sent_mail("imap.gmail.com"));
    assert!(files_sent_mail("IMAP.GoogleMail.com."));
    assert!(!files_sent_mail("imap.example.com"));
}

#[test]
fn uid_sets_are_compact() {
    assert_eq!(uid_set(&[5, 1, 2, 3, 9, 10, 3]), "1:3,5,9:10");
    assert_eq!(uid_set(&[7]), "7");
    assert_eq!(uid_set(&[]), "");
}

/// TLS against a real server, certificates checked by the OS: connects and
/// reads the greeting, nothing more. Run with
/// `cargo test -- --ignored --nocapture tls_handshake`.
#[tokio::test]
#[ignore = "needs the network"]
async fn tls_handshake_with_a_real_server() {
    let client = connection::connect("imap.gmail.com", 993, Transport::Tls)
        .await
        .expect("TLS connection and greeting");
    drop(client);
}

/// The other side: certificates that are expired or for another host are
/// refused before anything is sent. badssl.com serves them on purpose.
#[tokio::test]
#[ignore = "needs the network"]
async fn tls_refuses_bad_certificates() {
    for host in ["expired.badssl.com", "wrong.host.badssl.com"] {
        let error = connection::connect(host, 443, Transport::Tls)
            .await
            .expect_err("a bad certificate must not be accepted");
        let message = format!("{error:#}");
        if message.contains("did not answer") || message.contains("connecting to") {
            println!("{host}: unreachable, skipped ({message})");
            continue;
        }
        println!("{host}: {message}");
        assert!(
            message.contains("invalid peer certificate"),
            "{host}: {message}"
        );
    }
}
