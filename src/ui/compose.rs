//! The compose dialog for new mail, replies and forwards. It opens over the
//! window: Ctrl+Enter sends, Tab and Enter move between the fields, Esc
//! discards (twice, once something was typed). Files come in by Ctrl+Shift+A,
//! the Attach button or drag and drop. "Send" hands the message to the
//! outbox, where it waits a few seconds (undo send); "Later…" picks a time.
//! What is typed is saved as a draft as it changes. When the server wanted a
//! password, the dialog comes back with a password field and sends directly.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Datelike, Local, NaiveTime, TimeZone, Weekday};
use gpui::{
    AnyElement, Context, ElementId, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable,
    FontWeight, PathPromptOptions, SharedString, Subscription, Task, Window, div, prelude::*, px,
};

use super::actions::{AttachFiles, Discard, NextField, PreviousField, SendLater, SendMail};
use super::text_input::{TextInput, TextInputEvent};
use super::{format, theme};
use crate::credentials::KEYCHAIN_NAME;
use crate::db::{DraftId, Storage};
use crate::models::attachment::SEND_LIMIT;
use crate::models::draft::{Draft, DraftAttachment, DraftKind};
use crate::sync::{Mailer, SendError};

/// Typing pauses this long before the draft is saved.
const SAVE_AFTER: Duration = Duration::from_millis(1500);

pub enum ComposeEvent {
    /// The message went out directly (after a password was asked for); the
    /// text is for the status bar.
    Sent(String),
    /// For the outbox: to go after the undo delay, or `at` a chosen time.
    Queued {
        kind: DraftKind,
        draft: Draft,
        at: Option<DateTime<Local>>,
    },
    /// Closed without sending.
    Discarded,
}

/// The saved draft of a dialog, touched only by storage jobs (which run in
/// order), so a save and the delete after sending never cross.
#[derive(Default)]
struct DraftSlot {
    id: Option<DraftId>,
    closed: bool,
}

pub struct Compose {
    kind: DraftKind,
    mailer: Mailer,
    to: Entity<TextInput>,
    cc: Entity<TextInput>,
    subject: Entity<TextInput>,
    body: Entity<TextInput>,
    /// Appears when the server wants a password.
    password: Option<Entity<TextInput>>,
    in_reply_to: Option<String>,
    references: Vec<String>,
    attachments: Vec<DraftAttachment>,
    /// The draft as it opened: until it changes, Esc closes right away.
    initial: Draft,
    sending: bool,
    /// Why the last attempt failed.
    error: Option<SharedString>,
    /// Esc was pressed once on a changed draft.
    confirm_discard: bool,
    /// The "send later" choices are shown.
    later: bool,
    storage: Storage,
    saved: Arc<Mutex<DraftSlot>>,
    /// The next autosave, waiting for typing to pause.
    save: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ComposeEvent> for Compose {}

impl Compose {
    /// `saved`: the draft's id when it was saved before (reopened).
    pub fn new(
        kind: DraftKind,
        draft: Draft,
        saved: Option<DraftId>,
        mailer: Mailer,
        storage: Storage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let field =
            |placeholder: &'static str, text: &str, window: &mut Window, cx: &mut Context<Self>| {
                let input = cx.new(|cx| TextInput::new(placeholder, cx));
                input.update(cx, |input, cx| input.set_text(text, window, cx));
                input
            };
        let to = field("Recipients", &draft.to, window, cx);
        let cc = field("", &draft.cc, window, cx);
        let subject = field("Subject", &draft.subject, window, cx);
        let body = cx.new(|cx| TextInput::multi_line("Write your message", cx));
        body.update(cx, |body, cx| {
            body.set_text(&draft.body, window, cx);
            // Replies are written above the quote.
            body.move_to_start(window, cx);
        });

        // A reply starts in the text; anything else needs recipients first.
        let first = if draft.to.is_empty() { &to } else { &body };
        window.focus(&first.focus_handle(cx), cx);

        let subscriptions = [&to, &cc, &subject, &body]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |this, _, _: &TextInputEvent, cx| {
                    if this.confirm_discard {
                        this.confirm_discard = false;
                        cx.notify();
                    }
                    this.save_soon(cx);
                })
            })
            .collect();

        Self {
            kind,
            mailer,
            to,
            cc,
            subject,
            body,
            password: None,
            in_reply_to: draft.in_reply_to.clone(),
            references: draft.references.clone(),
            attachments: draft.attachments.clone(),
            initial: draft,
            sending: false,
            error: None,
            confirm_discard: false,
            later: false,
            storage,
            saved: Arc::new(Mutex::new(DraftSlot {
                id: saved,
                closed: false,
            })),
            save: None,
            _subscriptions: subscriptions,
        }
    }

    /// Saves the draft once typing pauses.
    fn save_soon(&mut self, cx: &mut Context<Self>) {
        self.save = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_AFTER).await;
            this.update(cx, |compose, cx| compose.save_now(cx)).ok();
        }));
    }

    /// Saves the draft (unless nothing was written yet).
    pub(super) fn save_now(&mut self, cx: &mut Context<Self>) {
        self.save = None;
        let draft = self.draft(cx);
        let slot = self.saved.clone();
        let unchanged = draft == self.initial;
        let kind = self.kind;
        let _ = self.storage.run(move |db| async move {
            let id = {
                let slot = slot.lock().expect("draft slot");
                if slot.closed || (unchanged && slot.id.is_none()) {
                    return Ok(());
                }
                slot.id
            };
            let id = db.save_draft(id, kind, &draft).await?;
            slot.lock().expect("draft slot").id = Some(id);
            Ok(())
        });
    }

    /// The dialog is done with its draft (sent, queued or discarded): the
    /// saved copy goes.
    fn drop_draft(&mut self) {
        self.save = None;
        let slot = self.saved.clone();
        let _ = self.storage.run(move |db| async move {
            let id = {
                let mut slot = slot.lock().expect("draft slot");
                slot.closed = true;
                slot.id.take()
            };
            if let Some(id) = id {
                db.delete_draft(id).await?;
            }
            Ok(())
        });
    }

    /// Opened with the password field, as after the server refused one.
    pub fn ask_for_password(
        &mut self,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finished(Err(SendError::Password(Some(reason))), window, cx);
    }

    /// The draft as it is now.
    pub fn draft(&self, cx: &gpui::App) -> Draft {
        Draft {
            to: self.to.read(cx).text().to_string(),
            cc: self.cc.read(cx).text().to_string(),
            subject: self.subject.read(cx).text().to_string(),
            body: self.body.read(cx).text().to_string(),
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
            attachments: self.attachments.clone(),
        }
    }

    fn attach_files(&mut self, _: &AttachFiles, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            this.update(cx, |compose, cx| compose.add_files(&paths, cx))
                .ok();
        })
        .detach();
    }

    /// Attaches these files; folders and unreadable paths are refused with
    /// a note, files attached already are skipped.
    pub(super) fn add_files(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        let mut refused = Vec::new();
        for path in paths {
            match file_attachment(path) {
                Ok(attachment) => {
                    let known = self.attachments.iter().any(|known| match known {
                        DraftAttachment::File { path: known, .. } => known == path,
                        DraftAttachment::Forwarded { .. } => false,
                    });
                    if !known {
                        self.attachments.push(attachment);
                    }
                }
                Err(reason) => refused.push(reason),
            }
        }
        self.error = (!refused.is_empty()).then(|| refused.join(" ").into());
        self.confirm_discard = false;
        cx.notify();
    }

    pub(super) fn remove_attachment(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.sending || index >= self.attachments.len() {
            return;
        }
        self.attachments.remove(index);
        self.confirm_discard = false;
        cx.notify();
    }

    fn send(&mut self, _: &SendMail, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        if self.password.is_none() {
            self.queue(None, cx);
            return;
        }
        let password = self
            .password
            .as_ref()
            .map(|input| input.read(cx).text().to_string())
            .filter(|password| !password.is_empty());
        let sending = self.mailer.send(&self.draft(cx), password);
        self.sending = true;
        self.error = None;
        self.confirm_discard = false;
        cx.spawn_in(window, async move |this, cx| {
            let result = sending.result().await;
            this.update_in(cx, |compose, window, cx| {
                compose.finished(result, window, cx)
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Hands the message to the outbox, if it can go as it is.
    fn queue(&mut self, at: Option<DateTime<Local>>, cx: &mut Context<Self>) {
        let draft = self.draft(cx);
        if let Err(error) = self.mailer.check(&draft) {
            self.error = Some(error.to_string().into());
            self.later = false;
            cx.notify();
            return;
        }
        self.drop_draft();
        cx.emit(ComposeEvent::Queued {
            kind: self.kind,
            draft,
            at,
        });
    }

    fn toggle_later(&mut self, _: &SendLater, _: &mut Window, cx: &mut Context<Self>) {
        self.later = !self.later;
        cx.notify();
    }

    /// Sends the message at `at` (one of the "send later" choices).
    #[cfg(test)]
    pub(super) fn choose_later(&mut self, at: DateTime<Local>, cx: &mut Context<Self>) {
        self.send_at(at, cx);
    }

    fn send_at(&mut self, at: DateTime<Local>, cx: &mut Context<Self>) {
        self.later = false;
        self.queue(Some(at), cx);
    }

    /// Handles the outcome of a send.
    pub(super) fn finished(
        &mut self,
        result: Result<String, SendError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sending = false;
        match result {
            Ok(note) => {
                self.drop_draft();
                cx.emit(ComposeEvent::Sent(note));
            }
            Err(error) => {
                if let SendError::Password(_) = error {
                    let password = self
                        .password
                        .get_or_insert_with(|| cx.new(|cx| TextInput::masked("SMTP password", cx)))
                        .clone();
                    password.update(cx, |input, cx| input.select_all_text(window, cx));
                    window.focus(&password.focus_handle(cx), cx);
                }
                self.error = Some(error.to_string().into());
            }
        }
        cx.notify();
    }

    /// Why the last attempt failed, as shown.
    #[cfg(test)]
    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The text of the password field, once there is one.
    #[cfg(test)]
    pub(super) fn password<'a>(&self, cx: &'a gpui::App) -> Option<&'a str> {
        Some(self.password.as_ref()?.read(cx).text())
    }

    fn discard(&mut self, _: &Discard, _: &mut Window, cx: &mut Context<Self>) {
        if self.sending {
            return;
        }
        if self.draft(cx) == self.initial {
            // Nothing changed: a reopened draft stays saved.
            self.save = None;
            cx.emit(ComposeEvent::Discarded);
        } else if self.confirm_discard {
            self.drop_draft();
            cx.emit(ComposeEvent::Discarded);
        } else {
            self.confirm_discard = true;
            cx.notify();
        }
    }

    /// The fields in Tab order.
    fn fields(&self) -> Vec<&Entity<TextInput>> {
        let mut fields = vec![&self.to, &self.cc, &self.subject, &self.body];
        fields.extend(&self.password);
        fields
    }

    fn move_focus(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let handles: Vec<FocusHandle> = self
            .fields()
            .into_iter()
            .map(|field| field.focus_handle(cx))
            .collect();
        let current = handles
            .iter()
            .position(|handle| handle.is_focused(window))
            .unwrap_or(0);
        let next = (current as isize + step).rem_euclid(handles.len() as isize) as usize;
        window.focus(&handles[next], cx);
        cx.notify();
    }

    fn next_field(&mut self, _: &NextField, window: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(1, window, cx);
    }

    fn previous_field(&mut self, _: &PreviousField, window: &mut Window, cx: &mut Context<Self>) {
        self.move_focus(-1, window, cx);
    }

    fn field_row(
        &self,
        label: &'static str,
        input: &Entity<TextInput>,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let focused = input.focus_handle(cx).is_focused(window);
        div()
            .flex_none()
            .h(px(38.))
            .px_4()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(theme::BORDER_SUBTLE)
            .child(
                div()
                    .w(px(56.))
                    .flex_none()
                    .text_color(if focused {
                        theme::TEXT
                    } else {
                        theme::TEXT_MUTED
                    })
                    .child(label),
            )
            .child(div().flex_1().min_w_0().h_full().child(input.clone()))
    }

    /// The attached files, removable, with their total.
    fn render_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() {
            return None;
        }
        let total: u64 = self.attachments.iter().map(DraftAttachment::size).sum();
        let too_big = total > SEND_LIMIT;
        let summary = match self.attachments.len() {
            1 => format!("1 attachment · {}", format::file_size(total)),
            n => format!("{n} attachments · {}", format::file_size(total)),
        };
        let chips =
            self.attachments
                .iter()
                .enumerate()
                .map(|(index, attachment)| {
                    div()
                        .max_w_full()
                        .min_w_0()
                        .h(px(28.))
                        .pl_2()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded_md()
                        .bg(theme::INPUT_BG)
                        .border_1()
                        .border_color(theme::BORDER)
                        .text_xs()
                        .child(
                            div()
                                .min_w_0()
                                .max_w(px(200.))
                                .truncate()
                                .text_color(theme::TEXT)
                                .child(SharedString::from(attachment.name().to_string())),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_color(theme::TEXT_FAINT)
                                .child(format::file_size(attachment.size())),
                        )
                        .child(
                            div()
                                .id(ElementId::NamedInteger("remove".into(), index as u64))
                                .flex_none()
                                .h_full()
                                .px_2()
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .text_color(theme::TEXT_MUTED)
                                .hover(|style| style.text_color(theme::TEXT_STRONG))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_attachment(index, cx)
                                }))
                                .child("×"),
                        )
                });
        Some(
            div()
                .flex_none()
                .px_4()
                .py_2()
                .flex()
                .flex_col()
                .gap_2()
                .border_t_1()
                .border_color(theme::BORDER_SUBTLE)
                .child(
                    div()
                        .text_xs()
                        .text_color(if too_big {
                            theme::ERROR
                        } else {
                            theme::TEXT_MUTED
                        })
                        .child(if too_big {
                            format!(
                                "{summary}: too big to send, mail servers take at most {}",
                                format::file_size(SEND_LIMIT)
                            )
                        } else {
                            summary
                        }),
                )
                .child(div().flex().flex_wrap().gap_2().children(chips))
                .into_any_element(),
        )
    }

    /// The "send later" choices, above the footer.
    fn render_later(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.later {
            return None;
        }
        let now = Local::now();
        let choices = later_choices(now);
        Some(
            div()
                .flex_none()
                .mx_4()
                .mb_2()
                .p_2()
                .rounded_md()
                .bg(theme::INPUT_BG)
                .border_1()
                .border_color(theme::BORDER)
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .px_2()
                        .text_xs()
                        .text_color(theme::TEXT_FAINT)
                        .child("Send later"),
                )
                .children(choices.into_iter().enumerate().map(|(index, (label, at))| {
                    div()
                        .id(ElementId::NamedInteger("later".into(), index as u64))
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .flex()
                        .justify_between()
                        .gap_4()
                        .cursor_pointer()
                        .hover(|style| style.bg(theme::ROW_HOVER))
                        .on_click(cx.listener(move |this, _, _, cx| this.send_at(at, cx)))
                        .child(div().text_color(theme::TEXT).child(label))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .child(format::full_date(&at)),
                        )
                }))
                .into_any_element(),
        )
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let note: Option<(SharedString, gpui::Rgba)> = if self.sending {
            Some(("Sending…".into(), theme::TEXT_MUTED))
        } else if self.confirm_discard {
            Some((
                "Press Esc again to discard this message.".into(),
                theme::TEXT,
            ))
        } else if let Some(error) = &self.error {
            Some((error.clone(), theme::ERROR))
        } else if self.mailer.is_local() {
            Some((
                "Demo mode: sending only files the message in Sent.".into(),
                theme::TEXT_FAINT,
            ))
        } else {
            None
        };
        let mac = cfg!(target_os = "macos");

        div()
            .flex_none()
            .px_4()
            .py_3()
            .flex()
            .flex_col()
            .gap_2()
            .border_t_1()
            .border_color(theme::BORDER)
            .when_some(self.password.clone(), |footer, password| {
                footer.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .key_context("ComposePassword")
                                .flex_1()
                                .min_w_0()
                                .h(px(32.))
                                .px_3()
                                .flex()
                                .items_center()
                                .rounded_md()
                                .bg(theme::INPUT_BG)
                                .border_1()
                                .border_color(theme::ACCENT)
                                .child(div().flex_1().h_full().child(password)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme::TEXT_FAINT)
                                .child(format!("Kept in the {KEYCHAIN_NAME} once it works")),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .when_some(note, |line, (text, color)| {
                                line.text_color(color).child(text)
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .id("attach")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(theme::TEXT_MUTED)
                                    .hover(|style| style.text_color(theme::TEXT))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.attach_files(&AttachFiles, window, cx)
                                    }))
                                    .child("Attach…"),
                            )
                            .child(
                                div()
                                    .id("discard")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(theme::TEXT_MUTED)
                                    .hover(|style| style.text_color(theme::TEXT))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.discard(&Discard, window, cx)
                                    }))
                                    .child("Discard"),
                            )
                            .child(
                                div()
                                    .id("later")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .text_color(theme::TEXT_MUTED)
                                    .hover(|style| style.text_color(theme::TEXT))
                                    .when(self.password.is_none(), |button| {
                                        button.on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_later(&SendLater, window, cx)
                                        }))
                                    })
                                    .when(self.password.is_some(), |button| button.opacity(0.4))
                                    .child("Later…"),
                            )
                            .child(
                                div()
                                    .id("send")
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .bg(theme::ACCENT)
                                    .text_color(theme::TEXT_STRONG)
                                    .font_weight(FontWeight::MEDIUM)
                                    .when(self.sending, |button| button.opacity(0.6))
                                    .when(!self.sending, |button| button.cursor_pointer())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.send(&SendMail, window, cx)
                                    }))
                                    .child(if mac {
                                        "Send  ⌘↵"
                                    } else {
                                        "Send  Ctrl+↵"
                                    }),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Compose {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = [
            ("To", self.to.clone()),
            ("Cc", self.cc.clone()),
            ("Subject", self.subject.clone()),
        ]
        .map(|(label, input)| self.field_row(label, &input, window, cx).into_any_element());
        let attachments = self.render_attachments(cx);
        let later = self.render_later(cx);
        let footer = self.render_footer(cx);

        div()
            .id("compose")
            .key_context("Compose")
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::discard))
            .on_action(cx.listener(Self::next_field))
            .on_action(cx.listener(Self::previous_field))
            .on_action(cx.listener(Self::attach_files))
            .on_action(cx.listener(Self::toggle_later))
            .on_drop(cx.listener(|this, dropped: &ExternalPaths, _, cx| {
                this.add_files(dropped.paths(), cx)
            }))
            .drag_over::<ExternalPaths>(|style, _, _, _| style.border_color(theme::ACCENT))
            .w_full()
            .max_w(px(760.))
            .h_full()
            .max_h(px(680.))
            .flex()
            .flex_col()
            .rounded_lg()
            .bg(theme::SIDEBAR_BG)
            .border_1()
            .border_color(theme::BORDER)
            .shadow_lg()
            .child(
                div()
                    .flex_none()
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(theme::BORDER)
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme::TEXT_STRONG)
                            .child(self.kind.title()),
                    )
                    .child(div().text_xs().text_color(theme::TEXT_FAINT).child(
                        if cfg!(target_os = "macos") {
                            "Tab next field · ⇧⌘A attach · Esc discard"
                        } else {
                            "Tab next field · Ctrl+Shift+A attach · Esc discard"
                        },
                    )),
            )
            .children(rows)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .px_4()
                    .py_3()
                    .bg(theme::READER_BG)
                    .child(self.body.clone()),
            )
            .children(attachments)
            .children(later)
            .child(footer)
    }
}

/// A file from disk as an attachment, or why it can't be one.
fn file_attachment(path: &Path) -> Result<DraftAttachment, String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Err(format!(
            "“{name}” is a folder: only files can be attached (zip it first)."
        )),
        Ok(metadata) => Ok(DraftAttachment::File {
            path: path.to_path_buf(),
            name,
            size: metadata.len(),
        }),
        Err(error) => Err(format!("Couldn't attach “{name}”: {error}.")),
    }
}

/// When "send later" offers to send: in an hour, this evening (if it is
/// still day), tomorrow morning, next Monday morning.
pub fn later_choices(now: DateTime<Local>) -> Vec<(&'static str, DateTime<Local>)> {
    let at = |day: chrono::NaiveDate, hour: u32| {
        Local
            .from_local_datetime(&day.and_time(NaiveTime::from_hms_opt(hour, 0, 0).expect("valid")))
            .earliest()
    };
    let today = now.date_naive();
    let mut choices = vec![("In an hour", now + chrono::Duration::hours(1))];
    if let Some(evening) =
        at(today, 18).filter(|evening| *evening > now + chrono::Duration::hours(1))
    {
        choices.push(("This evening", evening));
    }
    if let Some(tomorrow) = today.succ_opt().and_then(|day| at(day, 8)) {
        choices.push(("Tomorrow morning", tomorrow));
    }
    let days_to_monday = (7 - today.weekday().num_days_from_monday()) % 7;
    let monday = today
        + chrono::Duration::days(if days_to_monday == 0 {
            7
        } else {
            days_to_monday.into()
        });
    if monday.weekday() == Weekday::Mon
        && days_to_monday != 1
        && let Some(monday) = at(monday, 8)
    {
        choices.push(("Monday morning", monday));
    }
    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_offers_sensible_times() {
        // Friday 12:00: in an hour, 18:00, Saturday 8:00, Monday 8:00.
        let friday = Local.with_ymd_and_hms(2026, 12, 11, 12, 0, 0).unwrap();
        let labels: Vec<String> = later_choices(friday)
            .iter()
            .map(|(label, at)| format!("{label} {}", at.format("%a %H:%M")))
            .collect();
        assert_eq!(
            labels,
            [
                "In an hour Fri 13:00",
                "This evening Fri 18:00",
                "Tomorrow morning Sat 08:00",
                "Monday morning Mon 08:00"
            ]
        );
        // Sunday 20:00: no evening; Monday is tomorrow, offered once.
        let sunday = Local.with_ymd_and_hms(2026, 12, 13, 20, 0, 0).unwrap();
        let labels: Vec<&str> = later_choices(sunday)
            .iter()
            .map(|(label, _)| *label)
            .collect();
        assert_eq!(labels, ["In an hour", "Tomorrow morning"]);
    }
}
