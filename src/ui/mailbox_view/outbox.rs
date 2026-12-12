//! The outbox in the window: queueing what the compose dialog sends, taking
//! it back with `z` while it waits ("undo send"), the worker's reports, and
//! the Outbox list (`g o`): drafts being written and messages waiting,
//! scheduled or refused.

use std::time::Instant;

use chrono::Local;
use gpui::{AnyElement, Context, ElementId, FontWeight, Window, div, prelude::*, px};

use super::MailboxView;
use crate::db::{DraftId, Outgoing, OutgoingId, OutgoingState, SavedDraft};
use crate::models::draft::{Draft, DraftKind};
use crate::sync::{OutboxEvent, UNDO_DELAY};
use crate::ui::{format, theme};

/// The window's view of the outbox.
#[derive(Default)]
pub(super) struct OutboxView {
    pub outgoing: Vec<Outgoing>,
    pub drafts: Vec<SavedDraft>,
    /// The Outbox list replaces the mail list.
    pub open: bool,
    /// The message just sent, while it can still be taken back.
    pub last_sent: Option<(OutgoingId, Instant)>,
}

impl OutboxView {
    pub fn count(&self) -> usize {
        self.outgoing.len() + self.drafts.len()
    }
}

impl MailboxView {
    /// Reloads what the outbox list shows.
    pub(super) fn load_outbox(&mut self, cx: &mut Context<Self>) {
        self.run(
            cx,
            |db| async move { Ok((db.outgoing().await?, db.drafts().await?)) },
            |view, result, cx| {
                match result {
                    Ok((outgoing, drafts)) => {
                        view.outbox.outgoing = outgoing;
                        view.outbox.drafts = drafts;
                    }
                    Err(error) => view.show_error("Couldn't read the outbox", &error),
                }
                cx.notify();
            },
        );
    }

    /// The compose dialog sent a message: into the outbox, to go after the
    /// undo delay or at the chosen time. `note` replaces the usual status.
    pub(super) fn queue(
        &mut self,
        kind: DraftKind,
        draft: Draft,
        at: Option<chrono::DateTime<Local>>,
        note: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let send_at = at.unwrap_or_else(|| {
            Local::now() + chrono::Duration::from_std(UNDO_DELAY).unwrap_or_default()
        });
        let subject = draft.subject.trim().to_string();
        self.run(
            cx,
            move |db| async move { db.enqueue(kind, &draft, send_at).await },
            move |view, result, cx| {
                match result {
                    Ok(id) => {
                        view.session.outbox.wake();
                        if at.is_none() {
                            view.outbox.last_sent = Some((id, Instant::now()));
                            view.status = Some(
                                note.unwrap_or_else(|| {
                                    format!("Sending in {} s · z to undo", UNDO_DELAY.as_secs())
                                })
                                .into(),
                            );
                        } else {
                            view.status = Some(
                                format!(
                                    "“{}” goes out {} · in the Outbox (g o) until then",
                                    if subject.is_empty() {
                                        "(no subject)"
                                    } else {
                                        &subject
                                    },
                                    format::full_date(&send_at)
                                )
                                .into(),
                            );
                        }
                        view.load_outbox(cx);
                    }
                    Err(error) => view.show_error("Couldn't queue the message", &error),
                }
                cx.notify();
            },
        );
    }

    /// `z` right after sending: the message comes back into the dialog.
    /// Returns whether there was a send to take back.
    pub(super) fn undo_send(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((id, when)) = self.outbox.last_sent.take() else {
            return false;
        };
        if when.elapsed() >= UNDO_DELAY {
            return false;
        }
        let pending = self
            .storage
            .run(move |db| async move { db.take_outgoing(id).await });
        cx.spawn_in(window, async move |this, cx| {
            let taken = pending.result().await;
            this.update_in(cx, |view, window, cx| {
                match taken {
                    Ok(Some((kind, draft))) => {
                        view.open_compose(kind, draft, window, cx);
                        view.status = Some("Sending undone".into());
                        view.load_outbox(cx);
                    }
                    Ok(None) => view.status = Some("Too late: it is on its way".into()),
                    Err(error) => view.show_error("Couldn't take it back", &error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        true
    }

    /// What the outbox worker reports.
    pub(super) fn on_outbox_event(
        &mut self,
        event: OutboxEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = |subject: &str| {
            if subject.trim().is_empty() {
                "(no subject)".to_string()
            } else {
                subject.trim().to_string()
            }
        };
        match event {
            OutboxEvent::Sent { id, note, .. } => {
                if self.outbox.last_sent.is_some_and(|(sent, _)| sent == id) {
                    self.outbox.last_sent = None;
                }
                self.status = Some(note.into());
                // The new mail in Sent: counts, and the list if Sent is on screen.
                let request = self.state.refresh();
                self.load(request, cx);
            }
            OutboxEvent::Retrying {
                subject,
                at,
                reason,
                ..
            } => {
                self.status = Some(
                    format!(
                        "“{}” waits in the Outbox: {reason} Next try {}",
                        name(&subject),
                        at.format("%H:%M")
                    )
                    .into(),
                );
            }
            OutboxEvent::Failed {
                id,
                subject,
                reason,
                password,
            } => {
                self.status = Some(format!("Not sent: “{}”: {reason}", name(&subject)).into());
                // The server wants a password: back into the dialog, which
                // asks for it (unless the user is busy with another one).
                if password && !self.overlay_open() {
                    self.edit_outgoing(id, Some(reason), window, cx);
                }
            }
        }
        self.load_outbox(cx);
        cx.notify();
    }

    /// Opens a waiting or refused message in the dialog (out of the queue).
    pub(super) fn edit_outgoing(
        &mut self,
        id: OutgoingId,
        password_reason: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let pending = self
            .storage
            .run(move |db| async move { db.take_outgoing(id).await });
        cx.spawn_in(window, async move |this, cx| {
            let taken = pending.result().await;
            this.update_in(cx, |view, window, cx| {
                match taken {
                    Ok(Some((kind, draft))) => {
                        view.open_compose(kind, draft, window, cx);
                        if let (Some(reason), Some(compose)) = (password_reason, &view.compose) {
                            compose.view.update(cx, |compose, cx| {
                                compose.ask_for_password(reason, window, cx)
                            });
                        }
                    }
                    Ok(None) => view.status = Some("It is on its way already".into()),
                    Err(error) => view.show_error("Couldn't open it", &error),
                }
                view.load_outbox(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn open_draft(&mut self, draft: SavedDraft, window: &mut Window, cx: &mut Context<Self>) {
        self.open_compose_saved(draft.kind, draft.draft, Some(draft.id), window, cx);
    }

    fn send_now(&mut self, id: OutgoingId, cx: &mut Context<Self>) {
        self.run(
            cx,
            move |db| async move { db.send_outgoing_now(id, Local::now()).await },
            |view, result, cx| {
                match result {
                    Ok(()) => {
                        view.session.outbox.wake();
                        view.status = Some("Sending now".into());
                        view.load_outbox(cx);
                    }
                    Err(error) => view.show_error("Couldn't send it", &error),
                }
                cx.notify();
            },
        );
    }

    fn delete_outgoing(&mut self, id: OutgoingId, cx: &mut Context<Self>) {
        self.run(
            cx,
            move |db| async move { db.take_outgoing(id).await },
            |view, result, cx| {
                match result {
                    Ok(Some(_)) => view.status = Some("Deleted from the Outbox".into()),
                    Ok(None) => view.status = Some("It is on its way already".into()),
                    Err(error) => view.show_error("Couldn't delete it", &error),
                }
                view.load_outbox(cx);
                cx.notify();
            },
        );
    }

    fn delete_draft(&mut self, id: DraftId, cx: &mut Context<Self>) {
        self.run(
            cx,
            move |db| async move { db.delete_draft(id).await },
            |view, result, cx| {
                match result {
                    Ok(()) => view.status = Some("Draft deleted".into()),
                    Err(error) => view.show_error("Couldn't delete the draft", &error),
                }
                view.load_outbox(cx);
                cx.notify();
            },
        );
    }

    /// The Outbox list, in place of the mail list.
    pub(super) fn render_outbox(&self, cx: &mut Context<Self>) -> AnyElement {
        let now = Local::now();
        let empty = self.outbox.count() == 0;
        div()
            .id("outbox")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .when(empty, |list| {
                list.child(
                    div()
                        .p_6()
                        .text_color(theme::TEXT_FAINT)
                        .child("Nothing waiting. Drafts and scheduled mail show up here."),
                )
            })
            .when(!self.outbox.drafts.is_empty(), |list| {
                list.child(section("Drafts"))
                    .children(self.outbox.drafts.iter().map(|draft| {
                        let saved = draft.clone();
                        let id = draft.id;
                        row(
                            ElementId::NamedInteger("draft".into(), id.0 as u64),
                            &draft.draft,
                            format!("Draft · {}", format::list_date(&draft.updated, &now)),
                            theme::TEXT_MUTED,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_draft(saved.clone(), window, cx)
                        }))
                        .child(button(
                            ElementId::NamedInteger("delete-draft".into(), id.0 as u64),
                            "Delete",
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.delete_draft(id, cx)
                            }),
                        ))
                        .into_any_element()
                    }))
            })
            .when(!self.outbox.outgoing.is_empty(), |list| {
                list.child(section("Waiting to go out"))
                    .children(self.outbox.outgoing.iter().map(|outgoing| {
                        let id = outgoing.id;
                        let (state, color) = match outgoing.state {
                            OutgoingState::Sending => ("Sending…".to_string(), theme::ACCENT),
                            OutgoingState::Failed => (
                                format!(
                                    "Not sent: {}",
                                    outgoing.error.as_deref().unwrap_or("refused")
                                ),
                                theme::ERROR,
                            ),
                            OutgoingState::Waiting if outgoing.attempts > 0 => (
                                format!(
                                    "No connection · next try {}",
                                    outgoing.send_at.format("%H:%M")
                                ),
                                theme::STAR,
                            ),
                            OutgoingState::Waiting => (
                                format!("Goes out {}", format::full_date(&outgoing.send_at)),
                                theme::TEXT_MUTED,
                            ),
                        };
                        row(
                            ElementId::NamedInteger("outgoing".into(), id.0 as u64),
                            &outgoing.draft,
                            state,
                            color,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_outgoing(id, None, window, cx)
                        }))
                        .when(outgoing.state != OutgoingState::Sending, |row| {
                            row.child(button(
                                ElementId::NamedInteger("send-now".into(), id.0 as u64),
                                "Send now",
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.send_now(id, cx)
                                }),
                            ))
                            .child(button(
                                ElementId::NamedInteger("delete-outgoing".into(), id.0 as u64),
                                "Delete",
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.delete_outgoing(id, cx)
                                }),
                            ))
                        })
                        .into_any_element()
                    }))
            })
            .into_any_element()
    }
}

fn section(title: &'static str) -> impl IntoElement {
    div()
        .px_4()
        .pt_4()
        .pb_1()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::TEXT_FAINT)
        .child(title)
}

/// A row of the Outbox list: recipients, subject, state.
fn row(
    id: ElementId,
    draft: &Draft,
    state: String,
    color: gpui::Rgba,
) -> gpui::Stateful<gpui::Div> {
    let to = if draft.to.trim().is_empty() {
        "(no recipient)".to_string()
    } else {
        format!("To: {}", draft.to.trim())
    };
    let subject = if draft.subject.trim().is_empty() {
        "(no subject)".to_string()
    } else {
        draft.subject.trim().to_string()
    };
    div()
        .id(id)
        .px_4()
        .py_2()
        .flex()
        .items_center()
        .gap_2()
        .border_b_1()
        .border_color(theme::BORDER_SUBTLE)
        .cursor_pointer()
        .hover(|style| style.bg(theme::ROW_HOVER))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().truncate().text_color(theme::TEXT).child(to))
                .child(
                    div()
                        .truncate()
                        .text_color(theme::TEXT_STRONG)
                        .child(subject),
                )
                .child(div().truncate().text_xs().text_color(color).child(state)),
        )
}

fn button(
    id: ElementId,
    label: &'static str,
    listener: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_none()
        .px_2()
        .py_1()
        .rounded_md()
        .text_xs()
        .text_color(theme::TEXT_MUTED)
        .hover(|style| style.text_color(theme::TEXT_STRONG).bg(theme::KEYCAP_BG))
        .on_click(listener)
        .child(label)
}
