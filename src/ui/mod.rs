//! The GPUI user interface.

mod actions;
mod compose;
mod format;
mod help;
mod mailbox_view;
mod palette;
mod reader;
mod state;
mod text_input;
mod theme;

use gpui::{App, Bounds, TitlebarOptions, WindowBounds, WindowOptions, prelude::*, px, size};
use tokio::sync::mpsc::UnboundedReceiver;

use crate::db::{Pending, Storage};
use crate::sync::{Downloads, Mailer, Outbox, SyncEvent, SyncHandle};
use crate::web::Web;
use mailbox_view::MailboxView;

/// What the window needs to know about the account it shows.
pub struct Session {
    /// Shown at the bottom of the folder list.
    pub account: String,
    /// Generated mail instead of an account's cache.
    pub demo: bool,
    /// Shown in the status bar while nothing else is, e.g. config problems.
    pub notice: Option<String>,
    /// The IMAP sync of the account, if there is one.
    pub sync: Option<SyncHandle>,
    /// Sends mail (in demo mode only into the local Sent folder).
    pub mailer: Mailer,
    /// Attachments, downloaded when opened or saved.
    pub downloads: Downloads,
    /// Remote images, loaded when the user asks.
    pub web: Web,
    /// Sends queued messages when they are due.
    pub outbox: Outbox,
    /// The IMAP server's name: its Authentication-Results are trusted.
    pub imap_host: Option<String>,
    /// The account's name (from config.toml), for the sidebar.
    pub name: String,
    /// Signs in with OAuth2 in the browser instead of a password.
    pub oauth: Option<crate::oauth::OAuthClient>,
    /// Where "show original" puts the HTML files it opens.
    pub originals: std::path::PathBuf,
}

/// An account as startup hands it to the window.
pub struct AccountRuntime {
    pub storage: Storage,
    pub session: Session,
    pub sync_events: Option<UnboundedReceiver<SyncEvent>>,
}

/// A demo mailbox being generated in the background.
pub struct Seeding {
    pub count: usize,
    pub done: Pending<()>,
}

/// Registers the key bindings. Call once at startup.
pub fn init(cx: &mut App) {
    actions::bind_keys(cx);
    text_input::bind_keys(cx);
}

/// Opens the mailbox window; with `focus`, it takes the keyboard focus.
pub fn open_main_window(
    accounts: Vec<AccountRuntime>,
    seeding: Option<Seeding>,
    focus: bool,
    cx: &mut App,
) {
    let mut accounts = accounts.into_iter();
    let AccountRuntime {
        storage,
        session,
        sync_events,
    } = accounts.next().expect("at least one account");
    let others: Vec<AccountRuntime> = accounts.collect();
    let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("BlitzMail".into()),
            ..Default::default()
        }),
        window_min_size: Some(size(px(960.), px(540.))),
        app_id: Some("blitzmail".into()),
        focus,
        ..Default::default()
    };
    cx.open_window(options, |window, cx| {
        cx.new(|cx| {
            let mut view = MailboxView::new(storage, session, seeding, sync_events, window, cx);
            for account in others {
                view.add_account(account, window, cx);
            }
            view
        })
    })
    .expect("failed to open the main window");
    if focus {
        cx.activate(true);
    }
}
