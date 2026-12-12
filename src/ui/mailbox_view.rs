//! The main window: folders | mail list | reading pane, plus a status bar,
//! and the compose dialog over it while one is open.
//!
//! All data comes from the local cache through [`Storage`]: list loads, body
//! fetches and writes run on the background runtime and come back here as
//! GPUI tasks, so the main thread never waits on SQLite. The sync engine
//! reports through [`SyncEvent`]s: new mail reloads the list, a missing
//! password opens the sign-in dialog.

mod accounts;
mod attachments;
mod body;
mod conversation;
mod inbox_zero;
mod outbox;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use chrono::{DateTime, Local, TimeZone as _};
use gpui::{
    AnyElement, Context, Entity, FocusHandle, Focusable, FontWeight, ScrollStrategy, SharedString,
    Subscription, UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};
use tokio::sync::mpsc::UnboundedReceiver;

use super::actions::{
    AllowImages, Archive, CancelSearch, CancelSignIn, ClearSearch, CloseOverlay, ConfirmSearch,
    CopySelection, Delete, FocusSearch, Forward, GoToArchive, GoToInbox, GoToSent, GoToTrash,
    LoadImages, NewMessage, NextAccount, NextSplit, OpenCommandPalette, PreviousAccount,
    PreviousSplit, Quit, RemindMe, Reply, ReplyAll, SaveAttachments, SelectAllText, SelectFirst,
    SelectLast, SelectNext, SelectPrev, ShowOriginal, ShowOutbox, ShowShortcuts, ShowSnoozed,
    Snooze, SubmitPassword, ToggleOriginalColors, ToggleRead, ToggleStar, Undo, Unsubscribe,
};
use super::compose::{Compose, ComposeEvent};
use super::help;
use super::palette::{CommandPalette, PaletteEvent};
use super::state::{self, Body, ListRequest, Load, MailboxState, Undone, Write};
use super::text_input::{TextInput, TextInputEvent};
use super::{Seeding, Session, format, reader, theme};
use crate::credentials::KEYCHAIN_NAME;
use crate::db::{Database, Storage};
use crate::models::attachment::AttachmentId;
use crate::models::draft::{Draft, DraftKind};
use crate::models::{Folder, MailId};
use crate::sync::SyncEvent;

const SIDEBAR_WIDTH: f32 = 216.;
const SIDEBAR_HIDE_BELOW: f32 = 880.;
/// Narrower windows show only the main shortcuts in the status bar.
const ALL_HINTS_FROM: f32 = 1180.;
const LIST_WIDTH: f32 = 400.;
/// Every row has the same height, which lets `uniform_list` lay out only the
/// visible rows, no matter how many mails there are.
const ROW_HEIGHT: f32 = 78.;

/// Hands a file to a program: the system's default one, or a test's recorder.
type OpenFile = dyn Fn(&Path, &mut gpui::App);
/// Opens a web address in the browser, or records it in tests.
type OpenUrl = dyn Fn(&str, &mut gpui::App);

pub struct MailboxView {
    state: MailboxState,
    storage: Storage,
    session: Session,
    search: Entity<TextInput>,
    list_focus: FocusHandle,
    list_scroll: UniformListScrollHandle,
    /// Feedback for the last action, shown in the status bar.
    status: Option<SharedString>,
    /// What the sync engine is doing.
    sync_status: Option<SharedString>,
    /// The sync waits for a password.
    needs_password: bool,
    /// The sign-in dialog, while it is open.
    sign_in: Option<SignIn>,
    /// The compose dialog, while it is open.
    compose: Option<OpenCompose>,
    /// The command palette, while it is open.
    palette: Option<PaletteOverlay>,
    /// The shortcut overview, while it is open: its focus.
    help: Option<FocusHandle>,
    /// Downloaded images, for their previews in the reading pane.
    previews: HashMap<AttachmentId, PathBuf>,
    /// Attachments being downloaded.
    busy: HashSet<AttachmentId>,
    /// A web page the user was warned about: the next click opens it.
    confirm_open: Option<AttachmentId>,
    /// Hands a file to the system's default program.
    open_file: Rc<OpenFile>,
    open_url: Rc<OpenUrl>,
    /// Sizes of the downloaded images, for their shape.
    preview_sizes: HashMap<AttachmentId, (u32, u32)>,
    /// The reading pane's selection, links and image choice.
    reader: body::Reader,
    /// Remote images by address, once the user asked for some.
    remote_images: HashMap<String, body::RemoteImage>,
    inline_images: body::InlineImages,
    /// Mails whose HTML part was looked up on the server.
    html_lookups: HashSet<MailId>,
    /// The selected row's conversation, if it has other messages.
    conversation: Option<conversation::Conversation>,
    /// Drafts and messages waiting to go out.
    outbox: outbox::OutboxView,
    /// The snooze or reminder time picker, while it is open.
    picker: Option<inbox_zero::Picker>,
    /// The inbox's split on screen, and the unread mails of the first two.
    split: inbox_zero::Split,
    split_unread: (usize, usize),
    /// The accounts not on screen, and which one is (sidebar order).
    others: Vec<accounts::Slot>,
    active: usize,
    account_count: usize,
    /// A sign-in the sync asked for while the compose dialog was open, with
    /// its reason: it opens when the dialog closes.
    deferred_sign_in: Option<Option<String>>,
    /// Generation of the newest list request. Queued loads read it and skip
    /// their query if they have been superseded in the meantime.
    latest_request: Arc<AtomicU64>,
    _subscriptions: Vec<Subscription>,
}

/// Stored contents → bodies for the reading pane (parses HTML: call it off
/// the UI thread).
fn bodies_of(contents: Vec<crate::db::MailContent>) -> Vec<(MailId, Body)> {
    contents
        .into_iter()
        .map(|content| {
            let html_unknown = !content.html_known && content.on_server;
            let mut body = match &content.html {
                Some(html) if crate::html::too_complex(html) => {
                    log::warn!("HTML too complex to show, showing the text");
                    Body::plain(&content.text)
                }
                Some(html) => Body {
                    text: content.text.clone(),
                    document: Arc::new(crate::html::parse(html)),
                    html: true,
                    images_allowed: false,
                    html_unknown: false,
                },
                None => Body::plain(&content.text),
            };
            body.images_allowed = content.images_allowed;
            body.html_unknown = html_unknown;
            (content.id, body)
        })
        .collect()
}

struct SignIn {
    input: Entity<TextInput>,
    /// Why it opened, e.g. a refused password.
    reason: Option<String>,
    /// An OAuth2 account signs in in the browser instead.
    browser: Option<BrowserSignIn>,
}

struct BrowserSignIn {
    /// The browser is open, BlitzMail waits for it to come back.
    waiting: bool,
    /// The dialog's own focus (there is no field to type in).
    focus: FocusHandle,
}

struct OpenCompose {
    view: Entity<Compose>,
    _events: Subscription,
}

struct PaletteOverlay {
    view: Entity<CommandPalette>,
    _events: Subscription,
}

impl MailboxView {
    pub fn new(
        storage: Storage,
        session: Session,
        seeding: Option<Seeding>,
        sync_events: Option<UnboundedReceiver<SyncEvent>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| TextInput::new("Search mail", cx));
        if let Some(events) = session.outbox.take_events() {
            Self::listen_to_outbox(0, events, window, cx);
        }
        if let Some(events) = sync_events {
            Self::listen_to_sync(0, events, window, cx);
        }
        let subscriptions = vec![
            cx.subscribe(&search, |this, search, _: &TextInputEvent, cx| {
                let query = search.read(cx).text().to_string();
                if let Some(request) = this.state.set_query(&query) {
                    this.status = None;
                    this.load(request, cx);
                    cx.notify();
                }
            }),
            // Let queued writes (say, a last archive) reach the disk first.
            cx.on_app_quit(|this, _| {
                let flushed = this.storage.flush();
                async move {
                    flushed.result().await.ok();
                }
            }),
        ];

        let list_focus = cx.focus_handle();
        window.focus(&list_focus, cx);

        let status = seeding
            .as_ref()
            .map(|seeding| format!("Generating {} demo mails…", seeding.count).into());
        cx.spawn(async move |this, cx| {
            let seeded = match seeding {
                Some(seeding) => Some(seeding.done.result().await),
                None => None,
            };
            this.update(cx, |view, cx| {
                match seeded {
                    Some(Ok(())) => view.status = None,
                    Some(Err(error)) => view.show_error("Couldn't create the demo mailbox", &error),
                    None => {}
                }
                let request = view.state.reload();
                view.load(request, cx);
                view.wake_due(cx);
                view.load_outbox(cx);
            })
            .ok();
        })
        .detach();
        Self::keep_waking(cx);

        Self {
            state: MailboxState::new(),
            storage,
            session,
            search,
            list_focus,
            list_scroll: UniformListScrollHandle::new(),
            status,
            sync_status: None,
            needs_password: false,
            sign_in: None,
            compose: None,
            deferred_sign_in: None,
            palette: None,
            help: None,
            previews: HashMap::new(),
            busy: HashSet::new(),
            confirm_open: None,
            open_file: Rc::new(|path, cx| cx.open_with_system(path)),
            open_url: Rc::new(|url, cx| cx.open_url(url)),
            preview_sizes: HashMap::new(),
            reader: body::Reader::default(),
            remote_images: HashMap::new(),
            inline_images: HashMap::new(),
            html_lookups: HashSet::new(),
            conversation: None,
            outbox: outbox::OutboxView::default(),
            picker: None,
            split: inbox_zero::Split::default(),
            split_unread: (0, 0),
            others: Vec::new(),
            active: 0,
            account_count: 1,
            latest_request: Arc::new(AtomicU64::new(0)),
            _subscriptions: subscriptions,
        }
    }

    fn on_sync_event(&mut self, event: SyncEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            SyncEvent::Status(text) => self.sync_status = Some(text.into()),
            SyncEvent::MailChanged(changed) => {
                self.state.invalidate(&changed);
                let request = self.state.refresh();
                self.load(request, cx);
            }
            SyncEvent::NeedsPassword { reason } | SyncEvent::NeedsOAuth { reason } => {
                self.needs_password = true;
                // Don't pull focus out of a message being written.
                if self.compose.is_some() || self.palette.is_some() || self.help.is_some() {
                    self.deferred_sign_in = Some(reason);
                } else {
                    self.open_sign_in(reason, window, cx);
                }
            }
        }
        cx.notify();
    }

    fn open_sign_in(
        &mut self,
        reason: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = match &self.sign_in {
            Some(sign_in) => sign_in.input.clone(),
            None => cx.new(|cx| TextInput::masked("Password", cx)),
        };
        input.update(cx, |input, cx| input.set_text("", window, cx));
        window.focus(&input.focus_handle(cx), cx);
        let browser = self.session.oauth.is_some().then(|| {
            let focus = cx.focus_handle();
            window.focus(&focus, cx);
            BrowserSignIn {
                waiting: false,
                focus,
            }
        });
        self.sign_in = Some(SignIn {
            input,
            reason,
            browser,
        });
    }

    fn submit_password(&mut self, _: &SubmitPassword, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .sign_in
            .as_ref()
            .is_some_and(|sign_in| sign_in.browser.is_some())
        {
            self.sign_in_in_browser(cx);
            return;
        }
        let Some(sign_in) = self.sign_in.take() else {
            return;
        };
        let password = sign_in.input.read(cx).text().to_string();
        if password.is_empty() {
            self.sign_in = Some(sign_in);
            return;
        }
        if let Some(sync) = &self.session.sync {
            sync.sign_in(password);
        }
        self.needs_password = false;
        self.sync_status = Some("Signing in…".into());
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    /// OAuth2: opens the provider's sign-in page and waits (off the UI
    /// thread) for the browser to come back.
    fn sign_in_in_browser(&mut self, cx: &mut Context<Self>) {
        let (Some(oauth), Some(sign_in)) = (self.session.oauth.clone(), self.sign_in.as_mut())
        else {
            return;
        };
        let Some(browser) = sign_in.browser.as_mut() else {
            return;
        };
        if browser.waiting {
            return;
        }
        let started = match oauth.begin() {
            Ok(started) => started,
            Err(error) => {
                sign_in.reason = Some(format!("{error:#}"));
                cx.notify();
                return;
            }
        };
        browser.waiting = true;
        sign_in.reason = None;
        (self.open_url)(&started.url, cx);
        let sync = self.session.sync.clone();
        let account = self.session.account.clone();
        let finishing = self.storage.compute(move || oauth.finish(started));
        cx.spawn(async move |this, cx| {
            let result = finishing.result().await.and_then(|done| done);
            this.update(cx, |view, cx| {
                match result {
                    Ok(()) => {
                        if let Some(sync) = &sync {
                            sync.signed_in();
                        }
                        if view.session.account == account {
                            view.sign_in = None;
                            view.needs_password = false;
                            view.sync_status = Some("Signing in…".into());
                        }
                        view.status = Some(format!("{account} is signed in").into());
                    }
                    Err(error) => {
                        if let Some(sign_in) = view.sign_in.as_mut()
                            && let Some(browser) = sign_in.browser.as_mut()
                        {
                            browser.waiting = false;
                            sign_in.reason = Some(format!("{error:#}"));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn cancel_sign_in(&mut self, _: &CancelSignIn, window: &mut Window, cx: &mut Context<Self>) {
        self.sign_in = None;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    /// Runs `job` on the storage queue and hands its result to `then`, back on
    /// the main thread (unless the window is gone by then).
    fn run<T, F>(
        &self,
        cx: &mut Context<Self>,
        job: impl FnOnce(Database) -> F,
        then: impl FnOnce(&mut Self, Result<T>, &mut Context<Self>) + 'static,
    ) where
        F: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let pending = self.storage.run(job);
        cx.spawn(async move |this, cx| {
            let result = pending.result().await;
            this.update(cx, |view, cx| then(view, result, cx)).ok();
        })
        .detach();
    }

    fn load(&mut self, request: ListRequest, cx: &mut Context<Self>) {
        self.latest_request
            .store(request.generation, Ordering::SeqCst);
        let latest = self.latest_request.clone();
        let (folder, query, generation, keep, with_counts) = (
            request.folder,
            self.effective_query(request.folder, &request.query),
            request.generation,
            request.keep,
            request.counts,
        );
        if request.folder == Folder::Inbox && request.query.is_empty() {
            self.load_split_counts(cx);
        }
        self.run(
            cx,
            move |db| async move {
                // Typing queues a search per keystroke; skip the superseded ones.
                if latest.load(Ordering::SeqCst) != generation {
                    return Ok(None);
                }
                // Only ids for the whole list; summaries for the first page.
                let ids = db.list_ids(folder, &query).await?;
                let summaries = db.summaries(state::first_page(&ids, keep)).await?;
                let counts = if with_counts {
                    Some(db.counts().await?)
                } else {
                    None
                };
                Ok(Some(Load {
                    ids,
                    summaries,
                    counts,
                }))
            },
            move |view, result, cx| match result {
                Ok(Some(load)) => match view.state.apply_load(&request, load) {
                    Some(again) => view.load(again, cx),
                    None => view.changed(cx),
                },
                Ok(None) => {}
                Err(error) => {
                    view.show_error("Couldn't load mail", &error);
                    cx.notify();
                }
            },
        );
    }

    /// After rows or selection changed: save the changes, fetch the bodies
    /// around the selection, keep the selection in view and redraw.
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.save_writes(cx);
        self.fetch_bodies(cx);
        self.fetch_previews(cx);
        self.prepare_body(cx);
        self.load_conversation(cx);
        if let Some(ix) = self.state.selected_index() {
            self.list_scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        cx.notify();
    }

    fn save_writes(&mut self, cx: &mut Context<Self>) {
        let writes = self.state.take_writes();
        if writes.is_empty() {
            return;
        }
        self.run(
            cx,
            move |db| async move {
                for write in writes {
                    match write {
                        Write::MarkRead(id) => db.mark_read(id).await?,
                        Write::MarkUnread(id) => db.set_unread(id, true).await?,
                        Write::Star(id, starred) => db.set_flagged(id, starred).await?,
                        Write::Move(id, folder) => db.move_to(id, folder).await?,
                        Write::Snooze(id, Some(until)) => {
                            let until = chrono::Local
                                .timestamp_opt(until, 0)
                                .single()
                                .unwrap_or_else(chrono::Local::now);
                            db.snooze(&[id], until).await?;
                            false
                        }
                        Write::Snooze(id, None) => {
                            db.unsnooze(&[id]).await?;
                            false
                        }
                        Write::Dismiss(id) => {
                            db.dismiss_reminded(id).await?;
                            false
                        }
                    };
                }
                Ok(())
            },
            |view, result, cx| match result {
                // Stored, and queued for the server: tell the sync to send it.
                Ok(()) => {
                    if let Some(sync) = &view.session.sync {
                        sync.changes_queued();
                    }
                }
                Err(error) => {
                    view.show_error("Couldn't save the change", &error);
                    // Show what is actually stored.
                    let request = view.state.reload();
                    view.load(request, cx);
                    cx.notify();
                }
            },
        );
    }

    /// Fetches the summaries of the rows on screen (and around them) that
    /// are not cached yet. Called while the list renders.
    fn fetch_summaries(&mut self, visible: Range<usize>, cx: &mut Context<Self>) {
        let ids = self.state.summaries_to_fetch(visible);
        if ids.is_empty() {
            return;
        }
        let requested = ids.clone();
        self.run(
            cx,
            move |db| async move { db.summaries(&ids).await },
            move |view, result, cx| {
                match result {
                    Ok(summaries) => {
                        view.state.insert_summaries(&requested, summaries);
                        view.load_conversation(cx);
                        // A mail selected before its summary arrived is read now.
                        view.save_writes(cx);
                        view.fetch_bodies(cx);
                    }
                    Err(error) => {
                        view.state.forget_requests(&requested);
                        view.show_error("Couldn't load mail", &error);
                    }
                }
                cx.notify();
            },
        );
    }

    fn fetch_bodies(&mut self, cx: &mut Context<Self>) {
        self.fetch_attachments(cx);
        let ids = self.state.bodies_to_fetch();
        if ids.is_empty() {
            return;
        }
        let requested = ids.clone();
        let storage = self.storage.clone();
        let contents = storage.run(move |db| async move { db.contents(&ids).await });
        cx.spawn(async move |this, cx| {
            // HTML is parsed beside the database queue, not in it.
            let bodies = match contents.result().await {
                Ok(contents) => storage.compute(move || bodies_of(contents)).result().await,
                Err(error) => Err(error),
            };
            this.update(cx, |view, cx| {
                match bodies {
                    Ok(bodies) => {
                        view.state.insert_bodies(&requested, bodies);
                        view.prepare_body(cx);
                    }
                    Err(error) => {
                        view.state.forget_bodies(&requested);
                        view.show_error("Couldn't load the message", &error);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn show_error(&mut self, what: &str, error: &anyhow::Error) {
        log::warn!("{what}: {error:#}");
        self.status = Some(format!("{what}: {error:#}").into());
    }

    fn navigated(&mut self, cx: &mut Context<Self>) {
        self.status = None;
        self.changed(cx);
    }

    fn select_next(&mut self, _: &SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.state.select_next();
        self.navigated(cx);
    }

    fn select_prev(&mut self, _: &SelectPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.state.select_prev();
        self.navigated(cx);
    }

    fn select_first(&mut self, _: &SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        self.state.select_first();
        self.navigated(cx);
    }

    fn select_last(&mut self, _: &SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        self.state.select_last();
        self.navigated(cx);
    }

    fn click_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_focus, cx);
        self.state.select_index(ix);
        self.navigated(cx);
    }

    fn archive(&mut self, _: &Archive, _: &mut Window, cx: &mut Context<Self>) {
        let selected = self.state.selected_index().is_some();
        let folder = self.state.folder();
        self.status = match self.state.archive_selected() {
            Some(mail) => Some(format!("Archived “{}” · z to undo", mail.subject).into()),
            None if selected && folder == Folder::Archive => Some("Already in Archive".into()),
            None if selected && folder == Folder::Sent => Some("Sent mail stays in Sent".into()),
            None => None,
        };
        self.changed(cx);
    }

    fn delete(&mut self, _: &Delete, _: &mut Window, cx: &mut Context<Self>) {
        let selected = self.state.selected_index().is_some();
        let folder = self.state.folder();
        self.status = match self.state.delete_selected() {
            Some(mail) => Some(format!("Deleted “{}” · z to undo", mail.subject).into()),
            None if selected && folder == Folder::Trash => Some("Already in Trash".into()),
            None => None,
        };
        self.changed(cx);
    }

    fn save_attachments(&mut self, _: &SaveAttachments, _: &mut Window, cx: &mut Context<Self>) {
        self.save_all_attachments(cx);
    }

    fn on_load_images(&mut self, _: &LoadImages, _: &mut Window, cx: &mut Context<Self>) {
        self.load_images(cx);
    }

    fn on_allow_images(&mut self, _: &AllowImages, _: &mut Window, cx: &mut Context<Self>) {
        self.allow_images(cx);
    }

    fn on_show_original(&mut self, _: &ShowOriginal, _: &mut Window, cx: &mut Context<Self>) {
        self.show_original(cx);
    }

    fn on_original_colors(
        &mut self,
        _: &ToggleOriginalColors,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_original_colors(cx);
    }

    fn on_copy(&mut self, _: &CopySelection, _: &mut Window, cx: &mut Context<Self>) {
        self.copy_selection(cx);
    }

    fn on_select_all(&mut self, _: &SelectAllText, _: &mut Window, cx: &mut Context<Self>) {
        self.select_all_text(cx);
    }

    fn toggle_read(&mut self, _: &ToggleRead, _: &mut Window, cx: &mut Context<Self>) {
        self.status = match self.state.toggle_unread_selected() {
            Some(true) => Some("Marked as unread".into()),
            Some(false) => Some("Marked as read".into()),
            None => None,
        };
        self.changed(cx);
    }

    fn toggle_star(&mut self, _: &ToggleStar, _: &mut Window, cx: &mut Context<Self>) {
        self.status = match self.state.toggle_star_selected() {
            Some(true) => Some("Starred".into()),
            Some(false) => Some("Star removed".into()),
            None => None,
        };
        self.changed(cx);
    }

    fn undo(&mut self, _: &Undo, window: &mut Window, cx: &mut Context<Self>) {
        if self.undo_send(window, cx) {
            return;
        }
        self.status = Some(
            match self.state.undo() {
                Some(Undone::Moved { subject, back_to }) => {
                    format!("“{subject}” is back in {}", back_to.label())
                }
                Some(Undone::Snoozed { subject }) => format!("“{subject}” is awake again"),
                Some(Undone::Read { unread: true }) => "Unread again".into(),
                Some(Undone::Read { unread: false }) => "Read again".into(),
                Some(Undone::Starred { flagged: true }) => "Starred again".into(),
                Some(Undone::Starred { flagged: false }) => "Star removed again".into(),
                None => "Nothing to undo".into(),
            }
            .into(),
        );
        self.changed(cx);
    }

    /// Whether a dialog or overlay has the keyboard.
    fn overlay_open(&self) -> bool {
        self.compose.is_some()
            || self.sign_in.is_some()
            || self.palette.is_some()
            || self.help.is_some()
            || self.picker.is_some()
    }

    fn open_command_palette(
        &mut self,
        _: &OpenCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let view = cx.new(|cx| CommandPalette::new(window, cx));
        let events = cx.subscribe_in(
            &view,
            window,
            |this, _, event: &PaletteEvent, window, cx| {
                this.palette = None;
                window.focus(&this.list_focus, cx);
                // As if its shortcut had been pressed in the list.
                if let PaletteEvent::Run(action) = event {
                    window.dispatch_action(action.boxed_clone(), cx);
                }
                cx.notify();
            },
        );
        self.palette = Some(PaletteOverlay {
            view,
            _events: events,
        });
        cx.notify();
    }

    fn show_shortcuts(&mut self, _: &ShowShortcuts, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.help = Some(focus);
        cx.notify();
    }

    fn close_shortcuts(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        self.help = None;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        if self.overlay_open() {
            return;
        }
        window.focus(&self.search.focus_handle(cx), cx);
        // Typing replaces the previous query.
        self.search
            .update(cx, |search, cx| search.select_all_text(window, cx));
    }

    fn confirm_search(&mut self, _: &ConfirmSearch, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_focus, cx);
    }

    fn cancel_search(&mut self, _: &CancelSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |search, cx| search.set_text("", window, cx));
        window.focus(&self.list_focus, cx);
    }

    fn clear_search(&mut self, _: &ClearSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search
            .update(cx, |search, cx| search.set_text("", window, cx));
    }

    fn go_to(&mut self, folder: Folder, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_focus, cx);
        if self.outbox.open {
            self.outbox.open = false;
            cx.notify();
        }
        if let Some(request) = self.state.set_folder(folder) {
            self.status = None;
            self.load(request, cx);
            cx.notify();
        }
    }

    fn go_to_inbox(&mut self, _: &GoToInbox, window: &mut Window, cx: &mut Context<Self>) {
        self.go_to(Folder::Inbox, window, cx);
    }

    fn go_to_sent(&mut self, _: &GoToSent, window: &mut Window, cx: &mut Context<Self>) {
        self.go_to(Folder::Sent, window, cx);
    }

    fn go_to_archive(&mut self, _: &GoToArchive, window: &mut Window, cx: &mut Context<Self>) {
        self.go_to(Folder::Archive, window, cx);
    }

    fn go_to_trash(&mut self, _: &GoToTrash, window: &mut Window, cx: &mut Context<Self>) {
        self.go_to(Folder::Trash, window, cx);
    }

    fn quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    fn new_message(&mut self, _: &NewMessage, window: &mut Window, cx: &mut Context<Self>) {
        self.open_compose(DraftKind::New, Draft::default(), window, cx);
    }

    fn reply(&mut self, _: &Reply, window: &mut Window, cx: &mut Context<Self>) {
        self.respond(DraftKind::Reply, window, cx);
    }

    fn reply_all(&mut self, _: &ReplyAll, window: &mut Window, cx: &mut Context<Self>) {
        self.respond(DraftKind::ReplyAll, window, cx);
    }

    fn forward(&mut self, _: &Forward, window: &mut Window, cx: &mut Context<Self>) {
        self.respond(DraftKind::Forward, window, cx);
    }

    /// Opens a reply to or forward of the selected mail, once the cache has
    /// handed over what it needs (Reply-To, thread, full body).
    fn respond(&mut self, kind: DraftKind, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.state.selected_mail().map(|mail| mail.id) else {
            return;
        };
        let forward = kind == DraftKind::Forward;
        let pending = self.storage.run(move |db| async move {
            let original = db.original(id).await?;
            // A forward passes the files on, a reply doesn't.
            let attachments = if forward {
                db.attachments_of(&[id]).await?
            } else {
                Vec::new()
            };
            Ok(original.map(|original| (original, attachments)))
        });
        cx.spawn_in(window, async move |this, cx| {
            let original = pending.result().await;
            this.update_in(cx, |view, window, cx| match original {
                Ok(Some((original, attachments))) => {
                    let me = view.session.mailer.address();
                    let draft = match kind {
                        DraftKind::ReplyAll => Draft::reply(&original, me, true),
                        DraftKind::Forward => Draft::forward(&original, &attachments),
                        _ => Draft::reply(&original, me, false),
                    };
                    view.open_compose(kind, draft, window, cx);
                }
                // Deleted in the meantime.
                Ok(None) => {}
                Err(error) => {
                    view.show_error("Couldn't open the message", &error);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn open_compose(
        &mut self,
        kind: DraftKind,
        draft: Draft,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_compose_saved(kind, draft, None, window, cx);
    }

    /// Opens the compose dialog on a draft (saved before, if `saved`).
    fn open_compose_saved(
        &mut self,
        kind: DraftKind,
        draft: Draft,
        saved: Option<crate::db::DraftId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let mailer = self.session.mailer.clone();
        let storage = self.storage.clone();
        let view = cx.new(|cx| Compose::new(kind, draft, saved, mailer, storage, window, cx));
        let events = cx.subscribe_in(
            &view,
            window,
            |this, _, event: &ComposeEvent, window, cx| this.on_compose_event(event, window, cx),
        );
        self.compose = Some(OpenCompose {
            view,
            _events: events,
        });
        self.status = None;
        cx.notify();
    }

    fn on_compose_event(
        &mut self,
        event: &ComposeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compose = None;
        match event {
            ComposeEvent::Sent(note) => {
                self.status = Some(note.clone().into());
                // The new mail in Sent: counts, and the list if Sent is on screen.
                let request = self.state.refresh();
                self.load(request, cx);
            }
            ComposeEvent::Queued { kind, draft, at } => {
                self.queue(*kind, draft.clone(), *at, None, cx);
            }
            ComposeEvent::Discarded => {}
        }
        // A draft saved or dropped meanwhile.
        self.load_outbox(cx);
        window.focus(&self.list_focus, cx);
        if let Some(reason) = self.deferred_sign_in.take() {
            self.open_sign_in(reason, window, cx);
        }
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.state.folder();
        div()
            .w(px(SIDEBAR_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .pt_4()
            .pb_3()
            .bg(theme::SIDEBAR_BG)
            .border_r_1()
            .border_color(theme::BORDER)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .pb_4()
                    .child(div().size(px(16.)).rounded(px(4.)).bg(theme::ACCENT))
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::TEXT_STRONG)
                            .child("BlitzMail"),
                    ),
            )
            .children(Folder::ALL.into_iter().map(|folder| {
                let active = folder == current && !self.outbox.open;
                let unread = self.state.counts(folder).unread;
                div()
                    .id(folder.label())
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_2()
                    .py(px(6.))
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(if active {
                        theme::TEXT_STRONG
                    } else {
                        theme::TEXT_MUTED
                    })
                    .when(active, |item| {
                        item.bg(theme::FOLDER_ACTIVE)
                            .font_weight(FontWeight::MEDIUM)
                    })
                    .when(!active, |item| {
                        item.hover(|style| style.bg(theme::ROW_HOVER).text_color(theme::TEXT))
                    })
                    .on_click(
                        cx.listener(move |this, _, window, cx| this.go_to(folder, window, cx)),
                    )
                    .child(folder.label())
                    .when(unread > 0, |item| {
                        item.child(
                            div()
                                .text_xs()
                                .text_color(if active {
                                    theme::ACCENT
                                } else {
                                    theme::TEXT_MUTED
                                })
                                .child(unread.to_string()),
                        )
                    })
            }))
            .child({
                let active = self.outbox.open;
                let count = self.outbox.count();
                div()
                    .id("outbox-folder")
                    .mt_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_2()
                    .py(px(6.))
                    .rounded_md()
                    .cursor_pointer()
                    .text_color(if active {
                        theme::TEXT_STRONG
                    } else {
                        theme::TEXT_MUTED
                    })
                    .when(active, |item| item.bg(theme::FOLDER_ACTIVE))
                    .when(!active, |item| {
                        item.hover(|style| style.bg(theme::ROW_HOVER).text_color(theme::TEXT))
                    })
                    .on_click(
                        cx.listener(|this, _, window, cx| {
                            this.show_outbox(&ShowOutbox, window, cx)
                        }),
                    )
                    .child("Outbox")
                    .when(count > 0, |item| {
                        item.child(
                            div()
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .child(count.to_string()),
                        )
                    })
            })
            .children(self.render_accounts(cx))
            .child(div().flex_1())
            .child(
                div()
                    .px_2()
                    .text_xs()
                    .text_color(theme::TEXT_FAINT)
                    .truncate()
                    .child(self.session.account.clone()),
            )
    }

    fn render_list_column(&self, search_focused: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let folder = self.state.folder();
        let counts = self.state.counts(folder);
        let (title, summary) = if self.outbox.open {
            (
                "Outbox",
                format!(
                    "{} waiting · {} drafts",
                    self.outbox.outgoing.len(),
                    self.outbox.drafts.len()
                ),
            )
        } else if self.state.query().is_empty() {
            (
                folder.label(),
                format!("{} mails · {} unread", counts.total, counts.unread),
            )
        } else {
            (folder.label(), format!("{} results", self.state.len()))
        };

        div()
            .w(px(LIST_WIDTH))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::LIST_BG)
            .border_r_1()
            .border_color(theme::BORDER)
            .child(
                div().flex_none().p_3().child(
                    div()
                        .key_context("SearchBar")
                        .h(px(34.))
                        .px_3()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded_md()
                        .bg(theme::INPUT_BG)
                        .border_1()
                        .border_color(if search_focused {
                            theme::ACCENT
                        } else {
                            theme::BORDER
                        })
                        .child(div().flex_1().h_full().child(self.search.clone()))
                        .when(!search_focused, |bar| bar.child(keycap("/"))),
                ),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .pb_2()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::TEXT_STRONG)
                            .child(title),
                    )
                    .child(div().text_xs().text_color(theme::TEXT_MUTED).child(summary)),
            )
            .children(self.render_split_tabs(cx))
            .child(
                // Only this subtree has the `MailList` key context, so the
                // single-letter shortcuts never fire while typing a search.
                div()
                    .key_context("MailList")
                    .track_focus(&self.list_focus)
                    .on_action(cx.listener(Self::select_next))
                    .on_action(cx.listener(Self::select_prev))
                    .on_action(cx.listener(Self::select_first))
                    .on_action(cx.listener(Self::select_last))
                    .on_action(cx.listener(Self::archive))
                    .on_action(cx.listener(Self::clear_search))
                    .on_action(cx.listener(Self::go_to_inbox))
                    .on_action(cx.listener(Self::go_to_sent))
                    .on_action(cx.listener(Self::go_to_archive))
                    .on_action(cx.listener(Self::go_to_trash))
                    .on_action(cx.listener(Self::new_message))
                    .on_action(cx.listener(Self::reply))
                    .on_action(cx.listener(Self::reply_all))
                    .on_action(cx.listener(Self::forward))
                    .on_action(cx.listener(Self::delete))
                    .on_action(cx.listener(Self::toggle_read))
                    .on_action(cx.listener(Self::toggle_star))
                    .on_action(cx.listener(Self::undo))
                    .on_action(cx.listener(Self::save_attachments))
                    .on_action(cx.listener(Self::on_load_images))
                    .on_action(cx.listener(Self::on_allow_images))
                    .on_action(cx.listener(Self::on_show_original))
                    .on_action(cx.listener(Self::on_original_colors))
                    .on_action(cx.listener(Self::on_copy))
                    .on_action(cx.listener(Self::on_select_all))
                    .on_action(cx.listener(Self::show_outbox))
                    .on_action(cx.listener(|this, _: &Snooze, window, cx| {
                        this.open_picker(inbox_zero::Purpose::Snooze, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &RemindMe, window, cx| {
                        this.open_picker(inbox_zero::Purpose::Remind, window, cx)
                    }))
                    .on_action(
                        cx.listener(|this, _: &Unsubscribe, window, cx| {
                            this.unsubscribe(window, cx)
                        }),
                    )
                    .on_action(cx.listener(|this, _: &NextSplit, _, cx| this.switch_split(1, cx)))
                    .on_action(
                        cx.listener(|this, _: &PreviousSplit, _, cx| this.switch_split(-1, cx)),
                    )
                    .on_action(cx.listener(|this, _: &ShowSnoozed, window, cx| {
                        this.show_snoozed(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &NextAccount, window, cx| {
                        this.cycle_account(1, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &PreviousAccount, window, cx| {
                        this.cycle_account(-1, window, cx)
                    }))
                    .flex_1()
                    .min_h_0()
                    .border_t_1()
                    .border_color(theme::BORDER_SUBTLE)
                    .child(if self.outbox.open {
                        self.render_outbox(cx)
                    } else {
                        self.render_mail_list(cx)
                    }),
            )
    }

    fn show_snoozed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outbox.open = false;
        if self.state.folder() != Folder::Inbox {
            self.go_to(Folder::Inbox, window, cx);
        }
        self.search
            .update(cx, |search, cx| search.set_text("is:snoozed", window, cx));
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    fn show_outbox(&mut self, _: &ShowOutbox, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.list_focus, cx);
        self.outbox.open = true;
        self.load_outbox(cx);
        cx.notify();
    }

    fn render_mail_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let count = self.state.len();
        if count == 0 {
            let message = if self.state.is_loading() {
                "Loading…"
            } else if !self.state.query().is_empty() {
                "No mails match your search."
            } else if !self.session.demo && self.state.total() == 0 {
                "Nothing here yet. Mail shows up as soon as the sync has downloaded it."
            } else {
                "Nothing here."
            };
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px_6()
                .child(
                    // A width of its own, so long messages wrap.
                    div()
                        .w_full()
                        .max_w(px(300.))
                        .text_center()
                        .text_color(theme::TEXT_FAINT)
                        .child(message),
                )
                .into_any_element();
        }

        uniform_list(
            "mail-list",
            count,
            cx.processor(|this, range: Range<usize>, _window, cx| {
                // The list asks only for the rows on screen: load what they need.
                this.fetch_summaries(range.clone(), cx);
                let now = Local::now();
                range
                    .map(|ix| this.render_row(ix, &now, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.list_scroll)
        .size_full()
        .into_any_element()
    }

    fn render_row(&self, ix: usize, now: &DateTime<Local>, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.state.selected_index() == Some(ix);
        let Some(mail) = self.state.mail_at(ix) else {
            return placeholder_row(ix, selected);
        };
        let who = if mail.folder == Folder::Sent {
            let recipient = mail.to.first().map_or("", |contact| contact.display_name());
            format!("To: {recipient}")
        } else {
            mail.from.display_name().to_string()
        };
        let text_color = if mail.unread {
            theme::TEXT_STRONG
        } else {
            theme::TEXT
        };

        div()
            .id(ix)
            .relative()
            .h(px(ROW_HEIGHT))
            .w_full()
            .flex()
            .gap_2()
            .pl_3()
            .pr_4()
            .py_2()
            .border_b_1()
            .border_color(theme::BORDER_SUBTLE)
            .cursor_pointer()
            .when(selected, |row| {
                row.bg(theme::ROW_SELECTED).child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.))
                        .bg(theme::ACCENT),
                )
            })
            .when(!selected, |row| {
                row.hover(|style| style.bg(theme::ROW_HOVER))
            })
            .on_click(cx.listener(move |this, _, window, cx| this.click_row(ix, window, cx)))
            .child(
                div()
                    .w(px(8.))
                    .flex_none()
                    .pt(px(6.))
                    .child(div().when(mail.unread, |dot| {
                        dot.size(px(7.)).rounded_full().bg(theme::ACCENT)
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(text_color)
                                    .when(mail.unread, |name| {
                                        name.font_weight(FontWeight::SEMIBOLD)
                                    })
                                    .child(who),
                            )
                            .when(mail.reminded, |line| {
                                line.child(
                                    div()
                                        .flex_none()
                                        .px(px(5.))
                                        .rounded(px(4.))
                                        .bg(theme::KEYCAP_BG)
                                        .text_xs()
                                        .text_color(theme::STAR)
                                        .child("No reply"),
                                )
                            })
                            .when(mail.thread_size > 1, |line| {
                                line.child(
                                    div()
                                        .flex_none()
                                        .px(px(5.))
                                        .rounded(px(4.))
                                        .bg(theme::KEYCAP_BG)
                                        .text_xs()
                                        .text_color(theme::TEXT_MUTED)
                                        .child(mail.thread_size.to_string()),
                                )
                            })
                            .when(mail.has_attachments, |line| {
                                line.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(theme::TEXT_MUTED)
                                        .child("📎"),
                                )
                            })
                            .when(mail.flagged, |line| {
                                line.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(theme::STAR)
                                        .child("★"),
                                )
                            })
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(if mail.unread {
                                        theme::ACCENT
                                    } else {
                                        theme::TEXT_MUTED
                                    })
                                    .child(format::list_date(&mail.date, now)),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_color(text_color)
                            .when(mail.unread, |subject| {
                                subject.font_weight(FontWeight::MEDIUM)
                            })
                            .child(mail.subject.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(theme::TEXT_MUTED)
                            .child(mail.preview.clone()),
                    ),
            )
            .into_any_element()
    }

    fn render_status_bar(&self, all_hints: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let sign_in_hint = self.needs_password && self.sign_in.is_none();
        let status: SharedString = if let Some(status) = &self.status {
            status.clone()
        } else if sign_in_hint {
            "Not signed in · click here to sign in".into()
        } else if !self.state.query().is_empty() {
            format!("{} results for “{}”", self.state.len(), self.state.query()).into()
        } else if let Some(sync_status) = &self.sync_status {
            sync_status.clone()
        } else if let Some(notice) = &self.session.notice {
            notice.clone().into()
        } else if self.session.demo {
            format!("Demo data · {} mails", self.state.total()).into()
        } else {
            format!("Local cache · {} mails", self.state.total()).into()
        };

        div()
            .flex_none()
            .h(px(30.))
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .bg(theme::SIDEBAR_BG)
            .border_t_1()
            .border_color(theme::BORDER)
            .text_xs()
            .text_color(theme::TEXT_MUTED)
            .child(
                div()
                    .id("status")
                    .min_w_0()
                    .truncate()
                    .when(sign_in_hint, |status| {
                        status
                            .cursor_pointer()
                            .text_color(theme::ACCENT)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_sign_in(None, window, cx);
                                cx.notify();
                            }))
                    })
                    .child(status),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(hint(&["j", "k"], "navigate"))
                    .child(hint(&["e"], "archive"))
                    .when(all_hints, |hints| hints.child(hint(&["#"], "delete")))
                    .child(hint(&["r"], "reply"))
                    .when(all_hints, |hints| hints.child(hint(&["c"], "compose")))
                    .child(hint(&["/"], "search"))
                    .when(!self.state.query().is_empty(), |hints| {
                        hints.child(hint(&["esc"], "clear"))
                    })
                    .when(all_hints, |hints| {
                        hints.child(hint(
                            &[if cfg!(target_os = "macos") {
                                "⌘K"
                            } else {
                                "ctrl+k"
                            }],
                            "commands",
                        ))
                    })
                    .child(hint(&["?"], "shortcuts")),
            )
    }

    /// The sign-in dialog over the whole window.
    fn render_sign_in(&self, sign_in: &SignIn, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("sign-in-overlay")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .bg(theme::OVERLAY)
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .key_context("PasswordPrompt")
                    .when_some(sign_in.browser.as_ref(), |dialog, browser| {
                        dialog.track_focus(&browser.focus)
                    })
                    .on_action(cx.listener(Self::submit_password))
                    .on_action(cx.listener(Self::cancel_sign_in))
                    .w(px(400.))
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .rounded_lg()
                    .bg(theme::SIDEBAR_BG)
                    .border_1()
                    .border_color(theme::BORDER)
                    .shadow_lg()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::TEXT_STRONG)
                            .child("Sign in"),
                    )
                    .when_some(sign_in.browser.as_ref(), |card, browser| {
                        card.child(div().text_color(theme::TEXT_MUTED).child(format!(
                            "{} signs in on its provider's page in your browser. \
                             BlitzMail never sees the password.",
                            self.session.account
                        )))
                        .when_some(sign_in.reason.clone(), |card, reason| {
                            card.child(div().text_xs().text_color(theme::ERROR).child(reason))
                        })
                        .child(
                            div()
                                .id("browser-sign-in")
                                .h(px(34.))
                                .px_3()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_md()
                                .bg(theme::ACCENT)
                                .text_color(theme::TEXT_STRONG)
                                .font_weight(FontWeight::MEDIUM)
                                .cursor_pointer()
                                .when(browser.waiting, |button| button.opacity(0.6))
                                .on_click(cx.listener(|this, _, _, cx| this.sign_in_in_browser(cx)))
                                .child(if browser.waiting {
                                    "Waiting for the browser…"
                                } else {
                                    "Sign in in the browser"
                                }),
                        )
                        .child(div().text_xs().text_color(theme::TEXT_FAINT).child(format!(
                            "Enter opens the page, Esc cancels. The sign-in is kept in the {KEYCHAIN_NAME}."
                        )))
                    })
                    .when(sign_in.browser.is_none(), |card| {
                        card.child(
                        div()
                            .text_color(theme::TEXT_MUTED)
                            .child(format!("Password for {}", self.session.account)),
                    )
                    .when_some(sign_in.reason.clone(), |card, reason| {
                        card.child(div().text_xs().text_color(theme::ERROR).child(reason))
                    })
                    .child(
                        div()
                            .h(px(34.))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded_md()
                            .bg(theme::INPUT_BG)
                            .border_1()
                            .border_color(theme::ACCENT)
                            .child(div().flex_1().h_full().child(sign_in.input.clone())),
                    )
                    .child(div().text_xs().text_color(theme::TEXT_FAINT).child(format!(
                        "Enter signs in, Esc cancels. The password is kept in the {KEYCHAIN_NAME}."
                    )))
                    }),
            )
            .into_any_element()
    }
}

impl Render for MailboxView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let search_focused = self.search.focus_handle(cx).is_focused(window);
        // Tiling window managers may make the window narrower than its minimum
        // size. Drop the folder column first; `g i/s/a/t` still switches folders.
        let width = window.viewport_size().width;
        let show_sidebar = width >= px(SIDEBAR_HIDE_BELOW);
        let all_hints = width >= px(ALL_HINTS_FROM);
        let sign_in = self
            .sign_in
            .as_ref()
            .map(|sign_in| self.render_sign_in(sign_in, cx));
        let attachments = self.render_attachments(cx);
        let body = self.render_body(cx);
        let (before, after) = self.render_conversation(cx);
        div()
            .key_context("BlitzMail")
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(Self::confirm_search))
            .on_action(cx.listener(Self::cancel_search))
            .on_action(cx.listener(Self::quit))
            .on_action(cx.listener(Self::open_command_palette))
            .on_action(cx.listener(Self::show_shortcuts))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::APP_BG)
            .text_color(theme::TEXT)
            .text_sm()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .when(show_sidebar, |columns| {
                        columns.child(self.render_sidebar(cx))
                    })
                    .child(self.render_list_column(search_focused, cx))
                    .child(reader::render(
                        self.state.selected_mail(),
                        self.state.selected_index().is_some(),
                        reader::Parts {
                            attachments,
                            body,
                            before,
                            after,
                        },
                        self.link_hint(),
                    )),
            )
            .child(self.render_status_bar(all_hints, cx))
            .when_some(self.compose.as_ref(), |root, compose| {
                root.child(
                    div()
                        .id("compose-overlay")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .occlude()
                        .bg(theme::OVERLAY)
                        .p_4()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(compose.view.clone()),
                )
            })
            .when_some(self.palette.as_ref(), |root, palette| {
                root.child(
                    div()
                        .id("palette-overlay")
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .occlude()
                        .bg(theme::OVERLAY)
                        .px_4()
                        .pt(px(96.))
                        .flex()
                        .flex_col()
                        .items_center()
                        .child(palette.view.clone()),
                )
            })
            .children(self.render_picker(cx))
            .when_some(self.help.as_ref(), |root, focus| {
                root.child(
                    div()
                        .id("help-overlay")
                        .key_context("Help")
                        .track_focus(focus)
                        .on_action(cx.listener(Self::close_shortcuts))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.close_shortcuts(&CloseOverlay, window, cx)
                        }))
                        .absolute()
                        .top_0()
                        .left_0()
                        .size_full()
                        .occlude()
                        .bg(theme::OVERLAY)
                        .p_4()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(help::panel()),
                )
            })
            .children(sign_in)
    }
}

/// Stands in for a row whose summary is still on its way.
fn placeholder_row(ix: usize, selected: bool) -> AnyElement {
    let bar = |width: f32| {
        div()
            .h(px(9.))
            .w(px(width))
            .rounded(px(3.))
            .bg(theme::ROW_HOVER)
    };
    div()
        .id(ix)
        .h(px(ROW_HEIGHT))
        .w_full()
        .flex()
        .flex_col()
        .justify_center()
        .gap_2()
        .pl(px(28.))
        .border_b_1()
        .border_color(theme::BORDER_SUBTLE)
        .when(selected, |row| row.bg(theme::ROW_SELECTED))
        .child(bar(120.))
        .child(bar(220.))
        .child(bar(260.))
        .into_any_element()
}

fn hint(keys: &[&'static str], label: &'static str) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .children(keys.iter().copied().map(keycap))
        .child(div().ml_1().child(label))
}

fn keycap(key: &'static str) -> impl IntoElement {
    div()
        .px(px(5.))
        .rounded(px(4.))
        .bg(theme::KEYCAP_BG)
        .border_1()
        .border_color(theme::KEYCAP_BORDER)
        .text_xs()
        .text_color(theme::TEXT)
        .child(key)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::{TestAppContext, VisualTestContext};

    use super::*;
    use crate::db::tests::{database_with, mail};
    use crate::db::tests::{logo, pdf};
    use crate::models::attachment::{Attachment, NewAttachment};
    use crate::models::{Contact, MailId, MailSummary, NewMail};
    use crate::sync::{Downloads, Mailer, SendError};

    /// The cache behind a test window, for checking what was persisted.
    struct Cache {
        runtime: Arc<tokio::runtime::Runtime>,
        db: Database,
        /// Where the window's downloads go.
        attachment_cache: PathBuf,
    }

    impl Cache {
        fn subjects(&self, folder: Folder) -> Vec<String> {
            let rows: Vec<MailSummary> = self.runtime.block_on(self.db.list(folder, "")).unwrap();
            rows.into_iter().map(|row| row.subject).collect()
        }

        fn unread(&self, folder: Folder) -> usize {
            self.runtime.block_on(self.db.counts()).unwrap()[folder.index()].unread
        }

        /// Gives `mail` attachments, as a sync would.
        fn attach(&self, mail: MailId, attachments: &[NewAttachment]) {
            self.runtime
                .block_on(self.db.attach(mail, attachments))
                .unwrap();
        }

        /// What waits in the outbox.
        fn outgoing(&self) -> Vec<crate::db::Outgoing> {
            self.runtime.block_on(self.db.outgoing()).unwrap()
        }

        /// Gives `mail` an HTML part, as a sync would.
        fn html(&self, mail: MailId, html: &str) {
            self.runtime
                .block_on(self.db.set_html(mail, Some(html)))
                .unwrap();
        }

        /// Puts an attachment's file into the cache, as if downloaded before.
        fn downloaded(&self, attachment: &Attachment, content: &[u8]) {
            let folder = self.attachment_cache.join(attachment.id.0.to_string());
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(&attachment.name), content).unwrap();
        }

        /// Subjects of the inbox mails matching `query`.
        fn search(&self, query: &str) -> Vec<String> {
            let rows = self
                .runtime
                .block_on(self.db.list(Folder::Inbox, query))
                .unwrap();
            rows.into_iter().map(|row| row.subject).collect()
        }
    }

    /// Four unread inbox mails, newest first: "Quartalsplanung", "Rechnung
    /// Dezember", "Mittagessen", "Rechnung November".
    fn four_mails() -> Vec<NewMail> {
        vec![
            mail(Folder::Inbox, "Quartalsplanung", 1),
            mail(Folder::Inbox, "Rechnung Dezember", 2),
            mail(Folder::Inbox, "Mittagessen", 3),
            mail(Folder::Inbox, "Rechnung November", 4),
        ]
    }

    /// Opens a headless window on a cache with [`four_mails`].
    fn open(cx: &mut TestAppContext) -> (Entity<MailboxView>, &mut VisualTestContext, Cache) {
        open_with(cx, &four_mails())
    }

    fn open_with<'a>(
        cx: &'a mut TestAppContext,
        mails: &[NewMail],
    ) -> (Entity<MailboxView>, &'a mut VisualTestContext, Cache) {
        open_session(cx, mails, None, None)
    }

    fn open_session<'a>(
        cx: &'a mut TestAppContext,
        mails: &[NewMail],
        sync: Option<crate::sync::SyncHandle>,
        sync_events: Option<UnboundedReceiver<SyncEvent>>,
    ) -> (Entity<MailboxView>, &'a mut VisualTestContext, Cache) {
        cx.update(crate::ui::init);
        let runtime = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        );
        let db = runtime.block_on(database_with(mails));
        let storage = Storage::inline(db.clone(), runtime.clone());
        static WINDOWS: AtomicU64 = AtomicU64::new(0);
        let attachment_cache = std::env::temp_dir().join(format!(
            "blitzmail-ui-{}-{}",
            std::process::id(),
            WINDOWS.fetch_add(1, Ordering::SeqCst)
        ));
        let session = Session {
            account: "me@example.com".into(),
            demo: sync.is_none(),
            notice: None,
            sync,
            mailer: Mailer::local(Contact::new("Me", "me@example.com"), storage.clone()),
            downloads: Downloads::inline(db.clone(), attachment_cache.clone(), runtime.clone()),
            web: crate::web::Web::inline(attachment_cache.join("images")),
            outbox: crate::sync::Outbox::idle(),
            imap_host: None,
            name: "Me".into(),
            oauth: None,
            originals: attachment_cache.join("originals"),
        };
        let (view, cx) = cx.add_window_view(|window, cx| {
            MailboxView::new(storage, session, None, sync_events, window, cx)
        });
        (
            view,
            cx,
            Cache {
                runtime,
                db,
                attachment_cache,
            },
        )
    }

    #[gpui::test]
    fn oauth_accounts_sign_in_in_the_browser(cx: &mut TestAppContext) {
        let (sync, mut engine) = crate::sync::TestSync::new();
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (view, cx, _cache) = open_session(cx, &four_mails(), Some(sync), Some(receiver));
        let (token_url, _) = crate::oauth::tests::token_server(vec![(
            200,
            r#"{"access_token":"a1","expires_in":3599,"refresh_token":"r1"}"#.into(),
        )]);
        let email = format!("browser+{}@example.com", std::process::id());
        // The browser: follows the sign-in page's redirect back to BlitzMail.
        let opened = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let record = opened.clone();
        view.update(cx, |view, _| {
            view.session.oauth = Some(crate::oauth::tests::client(&token_url, &email));
            view.open_url = Rc::new(move |url, _| {
                record.borrow_mut().push(url.to_string());
                let query = url.split_once('?').unwrap().1.to_string();
                let param = |name: &str| {
                    query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                        .unwrap()
                        .to_string()
                };
                let redirect = param("redirect_uri")
                    .replace("%3A", ":")
                    .replace("%2F", "/");
                let state = param("state");
                std::thread::spawn(move || {
                    use std::io::{Read as _, Write as _};
                    let address = redirect.trim_start_matches("http://").to_string();
                    let mut stream = std::net::TcpStream::connect(address).unwrap();
                    write!(
                        stream,
                        "GET /?state={state}&code=c1 HTTP/1.1\r\nHost: x\r\n\r\n"
                    )
                    .unwrap();
                    let mut page = String::new();
                    let _ = stream.read_to_string(&mut page);
                });
            });
        });
        events.send(SyncEvent::NeedsOAuth { reason: None }).unwrap();
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| {
            view.sign_in
                .as_ref()
                .is_some_and(|sign_in| sign_in.browser.is_some())
        }));
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(opened.borrow()[0].contains("code_challenge="));
        assert!(engine.signed_in(), "the sync was told");
        view.read_with(cx, |view, _| {
            assert!(view.sign_in.is_none(), "the dialog closed");
            assert!(view.status.as_ref().unwrap().contains("is signed in"));
        });
    }

    #[gpui::test]
    fn sign_in_dialog_takes_the_password_and_keeps_keys_from_the_list(cx: &mut TestAppContext) {
        let (sync, mut engine) = crate::sync::TestSync::new();
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (view, cx, _cache) = open_session(cx, &four_mails(), Some(sync), Some(receiver));

        let refused = SyncEvent::NeedsPassword {
            reason: Some("Sign-in failed: nope".into()),
        };
        events.send(refused).unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let sign_in = view.sign_in.as_ref().expect("the dialog is open");
            assert_eq!(sign_in.reason.as_deref(), Some("Sign-in failed: nope"));
        });

        // `j` and `e` go into the password field, not to the list.
        cx.simulate_input("geheim je");
        view.read_with(cx, |view, cx| {
            let sign_in = view.sign_in.as_ref().unwrap();
            assert_eq!(sign_in.input.read(cx).text(), "geheim je");
            assert_eq!(view.state.counts(Folder::Archive).total, 0);
        });
        assert_eq!(selected(&view, cx).as_deref(), Some("Quartalsplanung"));

        cx.simulate_keystrokes("enter");
        assert_eq!(engine.password().as_deref(), Some("geheim je"));
        view.read_with(cx, |view, _| {
            assert!(view.sign_in.is_none());
            assert!(!view.needs_password);
        });
        cx.simulate_keystrokes("j");
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));

        // Esc closes the dialog without signing in; the status bar offers it again.
        events
            .send(SyncEvent::NeedsPassword { reason: None })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| {
            assert!(view.sign_in.is_none());
            assert!(view.needs_password);
        });
        assert_eq!(engine.password(), None);
    }

    fn selected(view: &Entity<MailboxView>, cx: &mut VisualTestContext) -> Option<String> {
        view.read_with(cx, |view, _| {
            view.state.selected_mail().map(|mail| mail.subject.clone())
        })
    }

    #[gpui::test]
    fn rows_beyond_the_first_page_load_when_they_scroll_into_view(cx: &mut TestAppContext) {
        let mails: Vec<NewMail> = (0..300)
            .map(|i| mail(Folder::Inbox, &format!("Mail {i:03}"), i))
            .collect();
        let (view, cx, cache) = open_with(cx, &mails);
        view.read_with(cx, |view, _| {
            assert_eq!(view.state.len(), 300);
            assert!(view.state.mail_at(299).is_none(), "beyond the first page");
        });

        // `G` selects a row whose summary isn't loaded. Scrolling there renders
        // it, which fetches the summary; only then is the mail marked read.
        cx.simulate_keystrokes("shift-g");
        assert_eq!(selected(&view, cx).as_deref(), Some("Mail 299"));
        view.read_with(cx, |view, _| {
            assert!(!view.state.selected_mail().unwrap().unread);
            assert_eq!(
                view.state.selected_body().map(|body| body.text.as_str()),
                Some("Body of Mail 299")
            );
        });
        assert_eq!(cache.unread(Folder::Inbox), 299);
    }

    #[gpui::test]
    fn vim_keys_navigate_archive_and_persist(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        assert_eq!(selected(&view, cx).as_deref(), Some("Quartalsplanung"));
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.state.selected_body().map(|body| body.text.as_str()),
                Some("Body of Quartalsplanung")
            );
        });

        cx.simulate_keystrokes("j j");
        assert_eq!(selected(&view, cx).as_deref(), Some("Mittagessen"));
        cx.simulate_keystrokes("k");
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));

        cx.simulate_keystrokes("e");
        assert_eq!(selected(&view, cx).as_deref(), Some("Mittagessen"));
        view.read_with(cx, |view, _| {
            assert_eq!(view.state.len(), 3);
            assert_eq!(view.state.counts(Folder::Archive).total, 1);
        });
        // The move and the read flags reached SQLite.
        assert_eq!(cache.subjects(Folder::Archive), ["Rechnung Dezember"]);
        assert_eq!(cache.unread(Folder::Inbox), 2);

        cx.simulate_keystrokes("shift-g");
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung November"));
        cx.simulate_keystrokes("g g");
        assert_eq!(selected(&view, cx).as_deref(), Some("Quartalsplanung"));
        assert_eq!(cache.unread(Folder::Inbox), 0);

        cx.simulate_keystrokes("g a");
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
        view.read_with(cx, |view, _| {
            assert_eq!(view.state.folder(), Folder::Archive)
        });
    }

    /// The draft in the open compose dialog.
    fn draft(view: &Entity<MailboxView>, cx: &mut VisualTestContext) -> Option<Draft> {
        view.read_with(cx, |view, cx| {
            view.compose
                .as_ref()
                .map(|compose| compose.view.read_with(cx, |compose, cx| compose.draft(cx)))
        })
    }

    fn compose_error(view: &Entity<MailboxView>, cx: &mut VisualTestContext) -> Option<String> {
        view.read_with(cx, |view, cx| {
            let compose = view.compose.as_ref()?.view.read(cx);
            compose.error().map(str::to_string)
        })
    }

    #[gpui::test]
    fn replies_are_prefilled_written_above_the_quote_and_sent(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("r");
        let reply = draft(&view, cx).expect("the compose dialog is open");
        assert_eq!(reply.to, "Lena Hoffmann <lena@example.com>");
        assert_eq!(reply.subject, "Re: Quartalsplanung");
        assert!(reply.body.starts_with("\n\nOn "), "{:?}", reply.body);
        assert!(reply.body.ends_with("> Body of Quartalsplanung"));

        // Letters go into the text (at its start), not to the list: no `j`,
        // no `e` archiving here.
        cx.simulate_input("Passt, je eher desto besser!");
        let body = draft(&view, cx).unwrap().body;
        assert!(
            body.starts_with("Passt, je eher desto besser!\n\nOn "),
            "{body:?}"
        );
        assert!(cache.subjects(Folder::Archive).is_empty());
        assert_eq!(selected(&view, cx).as_deref(), Some("Quartalsplanung"));

        // Sending queues it for a few seconds: `z` takes it back.
        cx.simulate_keystrokes("ctrl-enter");
        assert!(
            view.read_with(cx, |view, _| view.compose.is_none()),
            "closed"
        );
        assert_eq!(status_of(&view, cx), "Sending in 10 s · z to undo");
        assert_eq!(cache.outgoing().len(), 1);
        cx.simulate_keystrokes("z");
        cx.run_until_parked();
        let back = draft(&view, cx).expect("back in the dialog");
        assert!(back.body.starts_with("Passt, je eher"));
        assert_eq!(status_of(&view, cx), "Sending undone");
        assert!(cache.outgoing().is_empty());
        assert!(
            cache.subjects(Folder::Archive).is_empty(),
            "z undid nothing else"
        );

        // Sent again, it goes when the outbox gets to it.
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        deliver_queued(&view, cx, &cache);
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.status.as_deref(),
                Some("Demo mode: filed in Sent, nothing was sent")
            );
            assert_eq!(view.state.counts(Folder::Sent).total, 1);
        });
        assert_eq!(cache.subjects(Folder::Sent), ["Re: Quartalsplanung"]);
        // Back in the list, the shortcuts work again.
        cx.simulate_keystrokes("j");
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
    }

    fn compose_view(view: &Entity<MailboxView>, cx: &mut VisualTestContext) -> Entity<Compose> {
        view.read_with(cx, |view, _| {
            view.compose.as_ref().expect("open").view.clone()
        })
    }

    #[gpui::test]
    fn later_mail_waits_in_the_outbox_and_can_be_edited(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("c");
        cx.simulate_input("anna@example.com");
        cx.simulate_keystrokes("tab tab");
        cx.simulate_input("Später");
        cx.simulate_keystrokes("ctrl-shift-enter");
        let tomorrow = crate::ui::compose::later_choices(chrono::Local::now())
            .into_iter()
            .find(|(label, _)| *label == "Tomorrow morning")
            .unwrap()
            .1;
        compose_view(&view, cx).update(cx, |compose, cx| compose.choose_later(tomorrow, cx));
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.compose.is_none()));
        assert!(
            status_of(&view, cx).contains("goes out"),
            "{}",
            status_of(&view, cx)
        );
        let queued = cache.outgoing();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].send_at.timestamp(), tomorrow.timestamp());
        // `z` doesn't take scheduled mail back; the Outbox does.
        cx.simulate_keystrokes("z");
        assert_eq!(cache.outgoing().len(), 1);

        cx.simulate_keystrokes("g o");
        view.read_with(cx, |view, _| {
            assert!(view.outbox.open);
            assert_eq!(view.outbox.count(), 1);
        });
        let id = queued[0].id;
        view.update_in(cx, |view, window, cx| {
            view.edit_outgoing(id, None, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(draft(&view, cx).unwrap().subject, "Später");
        assert!(cache.outgoing().is_empty(), "out of the queue while edited");
        cx.simulate_keystrokes("escape");
        cx.simulate_keystrokes("g i");
        assert!(!view.read_with(cx, |view, _| view.outbox.open));
    }

    #[gpui::test]
    fn drafts_are_saved_while_writing_and_go_when_sent(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let drafts = |cache: &Cache| cache.runtime.block_on(cache.db.drafts()).unwrap();
        cx.simulate_keystrokes("c");
        cx.simulate_input("anna@example.com");
        compose_view(&view, cx).update(cx, |compose, cx| compose.save_now(cx));
        cx.run_until_parked();
        assert_eq!(drafts(&cache)[0].draft.to, "anna@example.com");
        // Saving again updates the same draft.
        cx.simulate_input(", max@example.com");
        compose_view(&view, cx).update(cx, |compose, cx| compose.save_now(cx));
        cx.run_until_parked();
        assert_eq!(drafts(&cache).len(), 1);

        // Reopened from the Outbox, sent: the draft is gone.
        cx.simulate_keystrokes("escape escape");
        cx.run_until_parked();
        assert!(drafts(&cache).is_empty(), "discarding drops it");
        cx.simulate_keystrokes("c");
        cx.simulate_input("anna@example.com");
        compose_view(&view, cx).update(cx, |compose, cx| compose.save_now(cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        assert!(drafts(&cache).is_empty(), "sending drops it");
        assert_eq!(cache.outgoing().len(), 1);
    }

    #[gpui::test]
    fn a_refused_password_brings_the_message_back_asking_for_one(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("c");
        cx.simulate_input("anna@example.com");
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        let id = cache.outgoing()[0].id;
        cache
            .runtime
            .block_on(cache.db.fail_outgoing(id, "535 wrong password"))
            .unwrap();
        let event = crate::sync::OutboxEvent::Failed {
            id,
            subject: String::new(),
            reason: "535 wrong password".into(),
            password: true,
        };
        view.update_in(cx, |view, window, cx| {
            view.on_outbox_event(event, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(draft(&view, cx).unwrap().to, "anna@example.com");
        let asks = view.read_with(cx, |view, cx| {
            view.compose
                .as_ref()
                .unwrap()
                .view
                .read(cx)
                .password(cx)
                .is_some()
        });
        assert!(asks, "the dialog asks for the password");
        assert!(cache.outgoing().is_empty());
    }

    #[gpui::test]
    fn snoozing_hides_the_conversation_until_it_is_due_and_z_undoes(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        assert_eq!(selected(&view, cx).as_deref(), Some("Quartalsplanung"));
        cx.simulate_keystrokes("h");
        assert!(
            view.read_with(cx, |view, _| view.picker.is_some()),
            "the times show"
        );
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert!(
            status_of(&view, cx).contains("snoozed until"),
            "{}",
            status_of(&view, cx)
        );
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
        assert!(
            !cache
                .subjects(Folder::Inbox)
                .contains(&"Quartalsplanung".to_string())
        );
        assert_eq!(
            cache
                .runtime
                .block_on(cache.db.list(Folder::Inbox, "is:snoozed"))
                .unwrap()[0]
                .subject,
            "Quartalsplanung"
        );
        cx.simulate_keystrokes("z");
        cx.run_until_parked();
        assert_eq!(selected(&view, cx).as_deref(), Some("Quartalsplanung"));
        assert!(
            cache
                .subjects(Folder::Inbox)
                .contains(&"Quartalsplanung".to_string())
        );

        // Snoozed again, it comes back on top when its time has come.
        cx.simulate_keystrokes("j h enter");
        cx.run_until_parked();
        let later = chrono::Local::now() + chrono::Duration::hours(4);
        let back = cache
            .runtime
            .block_on(cache.db.wake_due(later, "me@example.com"))
            .unwrap();
        assert_eq!(back, ["Rechnung Dezember"]);
        view.update(cx, |view, cx| {
            let request = view.state.reload();
            view.load(request, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            cache.subjects(Folder::Inbox)[0],
            "Rechnung Dezember",
            "on top"
        );
    }

    #[gpui::test]
    fn reminders_are_set_from_the_list(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("shift-h");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(status_of(&view, cx).contains("unless someone replies"));
        let tomorrow =
            chrono::Local::now() + chrono::Duration::days(1) + chrono::Duration::minutes(1);
        let back = cache
            .runtime
            .block_on(cache.db.wake_due(tomorrow, "me@example.com"))
            .unwrap();
        assert_eq!(back, ["Quartalsplanung"], "nobody replied");
    }

    #[gpui::test]
    fn the_inbox_splits_into_people_and_newsletters(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let headers = crate::models::ListHeaders {
            list_id: Some("<rechnungen.example.com>".into()),
            unsubscribe: Some("<mailto:off@example.com?subject=stop>".into()),
            ..Default::default()
        };
        cache
            .runtime
            .block_on(cache.db.set_headers(MailId(2), &headers))
            .unwrap();
        view.update(cx, |view, cx| {
            let request = view.state.reload();
            view.load(request, cx);
        });
        cx.run_until_parked();
        let rows = |view: &Entity<MailboxView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.state.len())
        };
        assert_eq!(rows(&view, cx), 3, "Important: people only");
        assert_eq!(view.read_with(cx, |view, _| view.split_unread), (3, 1));
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
        assert_eq!(rows(&view, cx), 1, "Newsletters");

        // Unsubscribing (no verified signature here): a mail goes into the
        // outbox and the newsletter is archived.
        cx.simulate_keystrokes("ctrl-u");
        cx.run_until_parked();
        let queued = cache.outgoing();
        assert_eq!(queued.len(), 1);
        assert_eq!(
            (
                queued[0].draft.to.as_str(),
                queued[0].draft.subject.as_str()
            ),
            ("off@example.com", "stop")
        );
        assert!(status_of(&view, cx).contains("Unsubscribe mail to off@example.com"));
        assert_eq!(cache.subjects(Folder::Archive), ["Rechnung Dezember"]);
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        assert_eq!(rows(&view, cx), 3, "Everything");
    }

    /// A second account with its own cache of `mails`.
    fn second_account(cache: &Cache, mails: &[NewMail]) -> (crate::ui::AccountRuntime, Database) {
        let db = cache.runtime.block_on(database_with(mails));
        let storage = Storage::inline(db.clone(), cache.runtime.clone());
        let folder = cache.attachment_cache.join("second");
        let session = Session {
            account: "max@posteo.example".into(),
            name: "Max".into(),
            demo: true,
            notice: None,
            sync: None,
            mailer: Mailer::local(Contact::new("Max", "max@posteo.example"), storage.clone()),
            downloads: Downloads::inline(
                db.clone(),
                folder.join("attachments"),
                cache.runtime.clone(),
            ),
            web: crate::web::Web::inline(folder.join("images")),
            outbox: crate::sync::Outbox::idle(),
            imap_host: None,
            originals: folder.join("originals"),
            oauth: None,
        };
        (
            crate::ui::AccountRuntime {
                storage,
                session,
                sync_events: None,
            },
            db,
        )
    }

    #[gpui::test]
    fn accounts_switch_and_keep_their_own_mail(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let (second, second_db) = second_account(&cache, &[mail(Folder::Inbox, "Von Posteo", 1)]);
        view.update_in(cx, |view, window, cx| view.add_account(second, window, cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.account_count, 2);
            assert_eq!(view.others[0].unread, 1, "its unread mail for the sidebar");
        });

        cx.simulate_keystrokes("g n");
        cx.run_until_parked();
        assert_eq!(selected(&view, cx).as_deref(), Some("Von Posteo"));
        let account = view.read_with(cx, |view, _| view.session.account.clone());
        assert_eq!(account, "max@posteo.example");
        // Archiving here touches this account's cache only.
        cx.simulate_keystrokes("e");
        cx.run_until_parked();
        let archived = cache
            .runtime
            .block_on(second_db.list(Folder::Archive, ""))
            .unwrap();
        assert_eq!(archived[0].subject, "Von Posteo");
        assert!(cache.subjects(Folder::Archive).is_empty());

        cx.simulate_keystrokes("g p");
        cx.run_until_parked();
        assert_eq!(selected(&view, cx).as_deref(), Some("Quartalsplanung"));
        assert_eq!(view.read_with(cx, |view, _| view.active), 0);
    }

    /// Does what the outbox worker does for every queued message.
    fn deliver_queued(view: &Entity<MailboxView>, cx: &mut VisualTestContext, cache: &Cache) {
        let mailer = view.read_with(cx, |view, _| view.session.mailer.clone());
        for outgoing in cache.outgoing() {
            let note = cache
                .runtime
                .block_on(mailer.send(&outgoing.draft, None).result())
                .unwrap();
            cache
                .runtime
                .block_on(cache.db.remove_outgoing(outgoing.id))
                .unwrap();
            let event = crate::sync::OutboxEvent::Sent {
                id: outgoing.id,
                subject: outgoing.draft.subject.clone(),
                note,
            };
            view.update_in(cx, |view, window, cx| {
                view.on_outbox_event(event, window, cx)
            });
        }
        cx.run_until_parked();
    }

    #[gpui::test]
    fn new_mail_moves_between_fields_and_asks_before_discarding(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("c");
        cx.simulate_input("anna@example.com");
        // Tab and Enter step from field to field; Enter in the text is a line break.
        cx.simulate_keystrokes("tab enter");
        cx.simulate_input("Hallo");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("Zeile 1");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("Zeile 2");
        let written = draft(&view, cx).unwrap();
        assert_eq!(
            (
                written.to.as_str(),
                written.cc.as_str(),
                written.subject.as_str()
            ),
            ("anna@example.com", "", "Hallo")
        );
        assert_eq!(written.body, "Zeile 1\nZeile 2");

        // Something was typed: the first Esc only asks.
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.compose.is_some()));
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.compose.is_none()));
        assert!(cache.subjects(Folder::Sent).is_empty());

        // An untouched draft closes at once.
        cx.simulate_keystrokes("f");
        let forward = draft(&view, cx).unwrap();
        assert_eq!(forward.subject, "Fwd: Quartalsplanung");
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.compose.is_none()));
    }

    #[gpui::test]
    fn sign_in_waits_until_the_draft_is_closed(cx: &mut TestAppContext) {
        let (sync, _engine) = crate::sync::TestSync::new();
        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let (view, cx, _cache) = open_session(cx, &four_mails(), Some(sync), Some(receiver));
        cx.simulate_keystrokes("c");
        cx.simulate_input("anna@example.com");

        events
            .send(SyncEvent::NeedsPassword { reason: None })
            .unwrap();
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.sign_in.is_none(), "no dialog over the draft");
            assert!(view.needs_password);
        });
        // Typing still goes into the draft.
        cx.simulate_input(", lena@example.com");
        assert_eq!(
            draft(&view, cx).unwrap().to,
            "anna@example.com, lena@example.com"
        );

        cx.simulate_keystrokes("escape");
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |view, _| {
            assert!(view.compose.is_none());
            assert!(view.sign_in.is_some(), "the sign-in comes now");
        });
    }

    #[gpui::test]
    fn sending_problems_keep_the_draft_open(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("c");
        cx.simulate_input("not an address");
        cx.simulate_keystrokes("ctrl-enter");
        assert_eq!(
            compose_error(&view, cx).as_deref(),
            Some("To: “not an address” is not an email address.")
        );
        assert!(cache.subjects(Folder::Sent).is_empty());

        // A server that wants a password gets a field for it, focused.
        let compose = view.read_with(cx, |view, _| view.compose.as_ref().unwrap().view.clone());
        compose.update_in(cx, |compose, window, cx| {
            compose.finished(Err(SendError::Password(None)), window, cx)
        });
        cx.simulate_input("geheim");
        compose.read_with(cx, |compose, cx| {
            assert_eq!(compose.password(cx), Some("geheim"));
            assert_eq!(
                compose.error(),
                Some("The mail server needs your password.")
            );
        });
        assert_eq!(draft(&view, cx).unwrap().to, "not an address");
    }

    #[gpui::test]
    fn delete_star_unread_and_undo_from_the_keyboard(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("j");
        cx.simulate_keystrokes("#");
        assert_eq!(selected(&view, cx).as_deref(), Some("Mittagessen"));
        assert_eq!(cache.subjects(Folder::Trash), ["Rechnung Dezember"]);

        // `z` puts it back into its row.
        cx.simulate_keystrokes("z");
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
        assert!(cache.subjects(Folder::Trash).is_empty());
        assert_eq!(cache.subjects(Folder::Inbox).len(), 4);
        assert_eq!(cache.unread(Folder::Inbox), 2, "the two mails visited");

        cx.simulate_keystrokes("s");
        cx.simulate_keystrokes("u");
        assert_eq!(cache.search("is:starred"), ["Rechnung Dezember"]);
        assert_eq!(cache.unread(Folder::Inbox), 3);
        view.read_with(cx, |view, _| {
            assert_eq!(view.status.as_deref(), Some("Marked as unread"));
        });

        cx.simulate_keystrokes("z");
        cx.simulate_keystrokes("z");
        assert!(cache.search("is:starred").is_empty());
        assert_eq!(cache.unread(Folder::Inbox), 2);
    }

    #[gpui::test]
    fn the_command_palette_runs_commands_by_name(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cx.simulate_keystrokes("ctrl-k");
        assert!(view.read_with(cx, |view, _| view.palette.is_some()));
        // The letters go into the palette: `a` and `r` reply nowhere.
        cx.simulate_input("arch");
        cx.simulate_keystrokes("enter");
        assert!(view.read_with(cx, |view, _| view.palette.is_none()));
        assert_eq!(cache.subjects(Folder::Archive), ["Quartalsplanung"]);
        assert!(view.read_with(cx, |view, _| view.compose.is_none()));

        // ↑↓ choose among the matches: Inbox, Sent, Archive, Trash.
        cx.simulate_keystrokes("ctrl-k");
        cx.simulate_input("go to");
        cx.simulate_keystrokes("down down enter");
        view.read_with(cx, |view, _| {
            assert_eq!(view.state.folder(), Folder::Archive)
        });

        // Esc closes it, and the list has the keys again.
        cx.simulate_keystrokes("ctrl-k");
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.palette.is_none()));
        cx.simulate_keystrokes("g i");
        view.read_with(cx, |view, _| assert_eq!(view.state.folder(), Folder::Inbox));
    }

    #[gpui::test]
    fn a_question_mark_shows_the_shortcuts(cx: &mut TestAppContext) {
        let (view, cx, _cache) = open(cx);
        cx.simulate_keystrokes("?");
        assert!(view.read_with(cx, |view, _| view.help.is_some()));
        cx.simulate_keystrokes("j");
        assert_eq!(
            selected(&view, cx).as_deref(),
            Some("Quartalsplanung"),
            "the list stays put behind the overview"
        );
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |view, _| view.help.is_none()));
        cx.simulate_keystrokes("j");
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
    }

    #[gpui::test]
    fn attachments_open_save_and_show_in_the_list(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let quartal = MailId(1);
        let program = NewAttachment {
            name: "setup.exe".into(),
            content_type: "application/octet-stream".into(),
            ..pdf("3")
        };
        cache.attach(quartal, &[pdf("2"), program, logo("4")]);
        view.update(cx, |view, cx| {
            view.state.invalidate(&[quartal]);
            let request = view.state.refresh();
            view.load(request, cx);
        });
        cx.run_until_parked();
        let attachments: Vec<Attachment> = view.read_with(cx, |view, _| {
            assert!(view.state.selected_mail().unwrap().has_attachments);
            view.state.selected_attachments().to_vec()
        });
        let names: Vec<&str> = attachments.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Rechnung.pdf", "setup.exe", "logo.png"]);
        let (invoice, setup) = (attachments[0].clone(), attachments[1].clone());
        let status = |view: &Entity<MailboxView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.status.as_ref().map(|s| s.to_string()))
                .unwrap_or_default()
        };

        // A downloaded PDF opens; a program never does.
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let record = opened.clone();
        view.update(cx, |view, _| {
            view.open_file = Rc::new(move |path, _| record.borrow_mut().push(path.to_path_buf()))
        });
        cache.downloaded(&invoice, b"%PDF-1.4");
        view.update(cx, |view, cx| view.open_attachment(&invoice, cx));
        cx.run_until_parked();
        assert_eq!(status(&view, cx), "Opened “Rechnung.pdf”");
        assert!(opened.borrow()[0].ends_with("Rechnung.pdf"));
        view.update(cx, |view, cx| view.open_attachment(&setup, cx));
        assert!(status(&view, cx).contains("doesn't open programs"));
        assert_eq!(opened.borrow().len(), 1, "nothing else was opened");

        // Saving asks where.
        let target = cache.attachment_cache.join("Kopie.pdf");
        view.update(cx, |view, cx| view.save_attachment(&invoice, cx));
        cx.simulate_new_path_selection(|_| Some(target.clone()));
        cx.run_until_parked();
        assert_eq!(std::fs::read(&target).unwrap(), b"%PDF-1.4");

        // "Save all" asks for a folder. Demo mail can't download the program:
        // that one is reported, the embedded logo isn't saved at all.
        let folder = cache.attachment_cache.join("alle");
        std::fs::create_dir_all(&folder).unwrap();
        view.update(cx, |view, cx| view.save_all_attachments(cx));
        cx.simulate_path_prompt_response(|_| Some(vec![folder.clone()]));
        cx.run_until_parked();
        assert!(folder.join("Rechnung.pdf").exists());
        assert!(!folder.join("logo.png").exists());
        assert!(
            status(&view, cx).starts_with("Saved 1 of 2 attachments"),
            "{}",
            status(&view, cx)
        );
        let _ = std::fs::remove_dir_all(&cache.attachment_cache);
    }

    /// Shows `mail` again after its content changed in the cache.
    fn reload_body(view: &Entity<MailboxView>, cx: &mut VisualTestContext, mail: MailId) {
        view.update(cx, |view, cx| {
            view.state.drop_body(mail);
            view.changed(cx);
        });
        cx.run_until_parked();
    }

    fn status_of(view: &Entity<MailboxView>, cx: &mut VisualTestContext) -> String {
        view.read_with(cx, |view, _| view.status.as_ref().map(|s| s.to_string()))
            .unwrap_or_default()
    }

    #[gpui::test]
    fn conversations_list_once_show_their_messages_and_move_together(cx: &mut TestAppContext) {
        let (view, cx, cache) = open_with(
            cx,
            &[
                mail(Folder::Inbox, "Re: Quartalsplanung", 1),
                mail(Folder::Inbox, "Rechnung Dezember", 2),
                mail(Folder::Sent, "Re: Quartalsplanung", 3),
                mail(Folder::Inbox, "Quartalsplanung", 4),
            ],
        );
        cache
            .runtime
            .block_on(cache.db.group(&[MailId(1), MailId(3), MailId(4)]))
            .unwrap();
        view.update(cx, |view, cx| {
            let request = view.state.reload();
            view.load(request, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.state.len(), 2, "one row per conversation");
            let row = view.state.selected_mail().unwrap();
            assert_eq!(
                (row.id, row.thread_size, row.members.len()),
                (MailId(1), 3, 2)
            );
            let conversation = view.conversation.as_ref().expect("loaded");
            let ids: Vec<MailId> = conversation.messages.iter().map(|m| m.id).collect();
            assert_eq!(ids, [MailId(4), MailId(3), MailId(1)], "oldest first");
        });

        // An older message opens with its text.
        view.update(cx, |view, cx| view.toggle_message(MailId(4), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let conversation = view.conversation.as_ref().unwrap();
            let body = conversation.bodies[&MailId(4)].as_ref().unwrap();
            assert_eq!(body.text, "Body of Quartalsplanung");
        });

        // Archiving takes both inbox mails of the conversation, not the
        // answer in Sent.
        cx.simulate_keystrokes("e");
        cx.run_until_parked();
        assert_eq!(cache.subjects(Folder::Inbox), ["Rechnung Dezember"]);
        assert_eq!(
            cache.subjects(Folder::Archive),
            ["Re: Quartalsplanung"],
            "listed once"
        );
        assert_eq!(cache.subjects(Folder::Sent), ["Re: Quartalsplanung"]);
        cx.simulate_keystrokes("z");
        cx.run_until_parked();
        assert_eq!(
            cache.subjects(Folder::Inbox),
            ["Re: Quartalsplanung", "Rechnung Dezember"]
        );
    }

    #[gpui::test]
    fn html_links_open_misleading_ones_only_on_the_second_click(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let quartal = MailId(1);
        cache.html(
            quartal,
            "<p>Bitte <a href='https://evil.example/login'>www.sparkasse.de</a> oder \
             <a href='https://example.com/info'>Info</a>.</p>\
             <p>Fragen an <a href='mailto:anna@example.com?subject=Frage%20zu%20Q4'>Anna</a></p>",
        );
        reload_body(&view, cx, quartal);
        let links = view.read_with(cx, |view, _| {
            let body = view.state.selected_body().unwrap();
            assert!(body.html);
            body.document.links.len()
        });
        assert_eq!(links, 3);
        let opened = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let record = opened.clone();
        view.update(cx, |view, _| {
            view.open_url = Rc::new(move |url, _| record.borrow_mut().push(url.to_string()))
        });

        view.update_in(cx, |view, window, cx| view.open_link(0, window, cx));
        assert!(status_of(&view, cx).contains("says “sparkasse.de” but goes to evil.example"));
        assert!(opened.borrow().is_empty(), "the first click only warns");
        view.update_in(cx, |view, window, cx| view.open_link(0, window, cx));
        view.update_in(cx, |view, window, cx| view.open_link(1, window, cx));
        assert_eq!(
            *opened.borrow(),
            ["https://evil.example/login", "https://example.com/info"]
        );

        // Hovering shows where a link goes; mailto writes a new message.
        view.update(cx, |view, cx| {
            let point = body::TextPoint {
                block: 0,
                offset: 8,
            };
            view.move_over_text(point, false, Some(0), cx);
            let (hint, misleading) = view.link_hint().unwrap();
            assert!(misleading && hint.contains("evil.example"), "{hint}");
        });
        view.update_in(cx, |view, window, cx| view.open_link(2, window, cx));
        let draft = draft(&view, cx).expect("compose opened");
        assert_eq!(
            (draft.to.as_str(), draft.subject.as_str()),
            ("anna@example.com", "Frage zu Q4")
        );
    }

    #[gpui::test]
    fn text_selects_across_paragraphs_and_copies(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let quartal = MailId(1);
        cache.html(quartal, "<p>Erster Absatz</p><p>Zweiter <b>Absatz</b></p>");
        reload_body(&view, cx, quartal);
        view.update(cx, |view, cx| {
            let start = body::TextPoint {
                block: 0,
                offset: 7,
            };
            view.press_text(start, 1, "Erster Absatz", None, cx);
            let end = body::TextPoint {
                block: 1,
                offset: 7,
            };
            view.move_over_text(end, true, None, cx);
        });
        view.update_in(cx, |view, window, cx| view.release_text(window, cx));
        cx.simulate_keystrokes("ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("Absatz\nZweiter"));

        // A double click takes the word; Ctrl+A everything.
        view.update(cx, |view, cx| {
            let point = body::TextPoint {
                block: 1,
                offset: 10,
            };
            view.press_text(point, 2, "Zweiter Absatz", None, cx);
        });
        cx.simulate_keystrokes("ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("Absatz"));
        cx.simulate_keystrokes("ctrl-a ctrl-c");
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("Erster Absatz\nZweiter Absatz"));
    }

    #[gpui::test]
    fn remote_images_load_on_request_trackers_never(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let quartal = MailId(1);
        let (address, requests) = crate::web::tests::serve("image/png", crate::web::tests::png());
        let image = format!("{address}/logo.png");
        cache.html(
            quartal,
            &format!(
                "<p>Hallo</p><img src='{image}' width=200 height=100 alt=Logo>\
                 <img src='{address}/open?id=7' width=1 height=1>"
            ),
        );
        reload_body(&view, cx, quartal);
        let (remote, trackers) = view.read_with(cx, |view, _| {
            let document = &view.state.selected_body().unwrap().document;
            (document.remote_images.clone(), document.trackers)
        });
        assert_eq!((remote, trackers), (vec![image.clone()], 1));
        assert!(
            requests.lock().unwrap().is_empty(),
            "nothing loads by itself"
        );

        cx.simulate_keystrokes("i");
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(matches!(
                view.remote_images.get(&image),
                Some(body::RemoteImage::Loaded(loaded)) if loaded.size == Some((2, 3))
            ));
        });
        let requested = requests.lock().unwrap().clone();
        assert_eq!(requested.len(), 1, "the tracker never loads: {requested:?}");

        view.update(cx, |view, cx| view.allow_images(cx));
        cx.run_until_parked();
        let sender = view.read_with(cx, |view, _| {
            view.state.selected_mail().unwrap().from.email.clone()
        });
        assert!(
            cache
                .runtime
                .block_on(cache.db.images_allowed(&sender))
                .unwrap()
        );
        let _ = std::fs::remove_dir_all(&cache.attachment_cache);
    }

    #[gpui::test]
    fn originals_open_in_the_browser_behind_a_policy(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cache.html(MailId(1), "<p>Original</p><script>steal()</script>");
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let record = opened.clone();
        view.update(cx, |view, cx| {
            view.open_file = Rc::new(move |path, _| record.borrow_mut().push(path.to_path_buf()));
            view.show_original(cx);
        });
        cx.run_until_parked();
        let path = opened.borrow()[0].clone();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("Content-Security-Policy")
                && written.ends_with("<script>steal()</script>")
        );
        assert!(status_of(&view, cx).contains("scripts and remote content blocked"));
        let _ = std::fs::remove_dir_all(&cache.attachment_cache);
    }

    #[gpui::test]
    fn web_pages_open_only_when_asked_twice(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        cache.attach(
            MailId(1),
            &[NewAttachment {
                name: "Login.html".into(),
                content_type: "text/html".into(),
                ..pdf("2")
            }],
        );
        view.update(cx, |view, cx| {
            view.state.invalidate(&[MailId(1)]);
            let request = view.state.refresh();
            view.load(request, cx);
        });
        cx.run_until_parked();
        let page = view.read_with(cx, |view, _| view.state.selected_attachments()[0].clone());
        cache.downloaded(&page, b"<form>");
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let record = opened.clone();
        view.update(cx, |view, _| {
            view.open_file = Rc::new(move |path, _| record.borrow_mut().push(path.to_path_buf()))
        });

        view.update(cx, |view, cx| view.open_attachment(&page, cx));
        cx.run_until_parked();
        assert!(opened.borrow().is_empty(), "the first click only warns");
        let status = view.read_with(cx, |view, _| view.status.clone().unwrap().to_string());
        assert!(status.contains("never enter a password"), "{status}");
        view.update(cx, |view, cx| view.open_attachment(&page, cx));
        cx.run_until_parked();
        assert_eq!(opened.borrow().len(), 1);
        let _ = std::fs::remove_dir_all(&cache.attachment_cache);
    }

    #[gpui::test]
    fn files_attach_by_dialog_and_forwards_keep_attachments(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);
        let folder = cache.attachment_cache.join("files");
        std::fs::create_dir_all(&folder).unwrap();
        let plan = folder.join("Plan.txt");
        std::fs::write(&plan, "Q1").unwrap();
        let names = |view: &Entity<MailboxView>, cx: &mut VisualTestContext| -> Vec<String> {
            let draft = draft(view, cx).unwrap();
            draft
                .attachments
                .iter()
                .map(|a| a.name().to_string())
                .collect()
        };
        let compose = |view: &Entity<MailboxView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| view.compose.as_ref().unwrap().view.clone())
        };

        // Ctrl+Shift+A asks for files; a folder is refused with a reason.
        cx.simulate_keystrokes("c");
        cx.simulate_keystrokes("ctrl-shift-a");
        assert!(cx.did_prompt_for_paths());
        cx.simulate_path_prompt_response(|_| Some(vec![plan.clone(), folder.clone()]));
        cx.run_until_parked();
        assert_eq!(names(&view, cx), ["Plan.txt"]);
        assert!(compose_error(&view, cx).unwrap().contains("folder"));
        // The same file twice is still one attachment; × removes it.
        let dialog = compose(&view, cx);
        dialog.update(cx, |compose, cx| {
            compose.add_files(std::slice::from_ref(&plan), cx)
        });
        assert_eq!(names(&view, cx), ["Plan.txt"]);
        dialog.update(cx, |compose, cx| compose.remove_attachment(0, cx));
        assert!(names(&view, cx).is_empty());
        cx.simulate_keystrokes("escape escape");

        // A forward passes the original's files on, not its embedded logo.
        let quartal = MailId(1);
        cache.attach(quartal, &[pdf("2"), logo("3")]);
        view.update(cx, |view, cx| {
            view.state.invalidate(&[quartal]);
            let request = view.state.refresh();
            view.load(request, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("f");
        cx.run_until_parked();
        assert_eq!(names(&view, cx), ["Rechnung.pdf"]);
        compose(&view, cx).update(cx, |compose, cx| {
            compose.add_files(std::slice::from_ref(&plan), cx)
        });
        cx.simulate_input("anna@example.com");
        cx.simulate_keystrokes("ctrl-enter");
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.compose.is_none()));
        deliver_queued(&view, cx, &cache);
        let sent = cache
            .runtime
            .block_on(cache.db.list(Folder::Sent, "has:attachment"));
        assert_eq!(sent.unwrap().len(), 1, "Sent shows the paperclip");
        let _ = std::fs::remove_dir_all(&cache.attachment_cache);
    }

    #[gpui::test]
    fn search_text_never_triggers_list_shortcuts(cx: &mut TestAppContext) {
        let (view, cx, cache) = open(cx);

        // "rechnung dez" contains `e` (archive) and `g` (go-to prefix).
        cx.simulate_keystrokes("/");
        cx.simulate_input("rechnung dez");
        view.read_with(cx, |view, cx| {
            assert_eq!(view.search.read(cx).text(), "rechnung dez");
            assert_eq!(view.state.query(), "rechnung dez");
            assert_eq!(view.state.len(), 1);
        });
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
        assert!(cache.subjects(Folder::Archive).is_empty());

        // Enter returns to the list with the filter kept; Esc there clears it.
        cx.simulate_keystrokes("enter escape");
        view.read_with(cx, |view, cx| {
            assert_eq!(view.search.read(cx).text(), "");
            assert_eq!(view.state.len(), 4);
        });
        cx.simulate_keystrokes("j");
        assert_eq!(selected(&view, cx).as_deref(), Some("Mittagessen"));

        // Esc inside the search field clears it and returns to the list too.
        // (Separate calls: the reload lands in between, as it does for a
        // person typing. Keys pressed before it act on the rows on screen.)
        cx.simulate_keystrokes("/");
        cx.simulate_input("mittag");
        cx.simulate_keystrokes("escape");
        cx.simulate_keystrokes("k");
        view.read_with(cx, |view, _| assert_eq!(view.state.query(), ""));
        assert_eq!(selected(&view, cx).as_deref(), Some("Rechnung Dezember"));
    }
}
