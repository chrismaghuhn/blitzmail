//! Several accounts in one window: the one on screen lives in the view's
//! `session`/`storage`, the others wait in `others` with their syncs,
//! outboxes and reminders running. The sidebar lists them all with their
//! unread inbox mail; a click (or `g n` / `g p`) switches.

use chrono::Local;
use gpui::{AnyElement, Context, ElementId, FontWeight, Window, div, prelude::*, px};
use tokio::sync::mpsc::UnboundedReceiver;

use super::MailboxView;
use crate::db::Storage;
use crate::models::Folder;
use crate::sync::{OutboxEvent, SyncEvent};
use crate::ui::state::MailboxState;
use crate::ui::{AccountRuntime, Session, theme};

/// An account that isn't on screen.
pub(super) struct Slot {
    /// Its place in the sidebar (and config.toml).
    pub index: usize,
    pub session: Session,
    pub storage: Storage,
    pub unread: usize,
    /// Its sync waits for a password: asked for when it is shown.
    pub needs_password: Option<Option<String>>,
}

impl MailboxView {
    /// Adds another account (after the one the window opened with).
    pub fn add_account(
        &mut self,
        account: AccountRuntime,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let index = self.account_count;
        self.account_count += 1;
        let AccountRuntime {
            storage,
            session,
            sync_events,
        } = account;
        if let Some(events) = sync_events {
            Self::listen_to_sync(index, events, window, cx);
        }
        if let Some(events) = session.outbox.take_events() {
            Self::listen_to_outbox(index, events, window, cx);
        }
        self.others.push(Slot {
            index,
            session,
            storage,
            unread: 0,
            needs_password: None,
        });
        self.refresh_other_counts(cx);
        cx.notify();
    }

    /// Forwards an account's sync events, tagged with the account.
    pub(super) fn listen_to_sync(
        index: usize,
        mut events: UnboundedReceiver<SyncEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events.recv().await {
                let delivered = this.update_in(cx, |view, window, cx| {
                    view.on_account_sync_event(index, event, window, cx)
                });
                if delivered.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn listen_to_outbox(
        index: usize,
        mut events: UnboundedReceiver<OutboxEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events.recv().await {
                let delivered = this.update_in(cx, |view, window, cx| {
                    view.on_account_outbox_event(index, event, window, cx)
                });
                if delivered.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn on_account_sync_event(
        &mut self,
        index: usize,
        event: SyncEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index == self.active {
            self.on_sync_event(event, window, cx);
            return;
        }
        match event {
            SyncEvent::MailChanged(_) => self.refresh_other_counts(cx),
            SyncEvent::NeedsPassword { reason } | SyncEvent::NeedsOAuth { reason } => {
                if let Some(slot) = self.others.iter_mut().find(|slot| slot.index == index) {
                    slot.needs_password = Some(reason);
                    self.status = Some(
                        format!(
                            "{} needs its password: switch to it to sign in",
                            slot.session.account
                        )
                        .into(),
                    );
                }
            }
            SyncEvent::Status(_) => {}
        }
        cx.notify();
    }

    fn on_account_outbox_event(
        &mut self,
        index: usize,
        event: OutboxEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index == self.active {
            self.on_outbox_event(event, window, cx);
            return;
        }
        let account = self
            .others
            .iter()
            .find(|slot| slot.index == index)
            .map(|slot| slot.session.account.clone())
            .unwrap_or_default();
        match event {
            OutboxEvent::Sent { .. } => {}
            OutboxEvent::Retrying { subject, .. } => {
                self.status = Some(format!("{account}: “{subject}” waits for a connection").into());
            }
            OutboxEvent::Failed {
                subject, reason, ..
            } => {
                self.status = Some(format!("{account}: “{subject}” not sent: {reason}").into());
            }
        }
        cx.notify();
    }

    /// Unread inbox mail of the accounts not on screen; their due snoozes
    /// and reminders, too.
    pub(super) fn refresh_other_counts(&mut self, cx: &mut Context<Self>) {
        for slot in &self.others {
            let index = slot.index;
            let me = slot.session.account.clone();
            let pending = slot.storage.run(move |db| async move {
                db.wake_due(Local::now(), &me).await?;
                let counts = db.counts().await?;
                Ok(counts[Folder::Inbox.index()].unread)
            });
            cx.spawn(async move |this, cx| {
                if let Ok(unread) = pending.result().await {
                    this.update(cx, |view, cx| {
                        if let Some(slot) = view.others.iter_mut().find(|slot| slot.index == index)
                        {
                            slot.unread = unread;
                            cx.notify();
                        }
                    })
                    .ok();
                }
            })
            .detach();
        }
    }

    /// Shows the account at `index` (sidebar order).
    pub(super) fn switch_account(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if index == self.active || self.overlay_open() {
            return;
        }
        let Some(position) = self.others.iter().position(|slot| slot.index == index) else {
            return;
        };
        let slot = self.others.remove(position);
        let unread = self.state.counts(Folder::Inbox).unread;
        let session = std::mem::replace(&mut self.session, slot.session);
        let storage = std::mem::replace(&mut self.storage, slot.storage);
        self.others.push(Slot {
            index: self.active,
            session,
            storage,
            unread,
            needs_password: self
                .needs_password
                .then(|| self.deferred_sign_in.take().flatten()),
        });
        self.others.sort_by_key(|slot| slot.index);
        self.active = index;

        // Everything shown belongs to the other account now.
        self.state = MailboxState::new();
        self.conversation = None;
        self.outbox = Default::default();
        self.reader = Default::default();
        self.previews.clear();
        self.preview_sizes.clear();
        self.busy.clear();
        self.html_lookups.clear();
        self.inline_images.clear();
        self.split = Default::default();
        self.split_unread = (0, 0);
        self.sync_status = None;
        self.needs_password = false;
        self.sign_in = None;
        self.status = Some(format!("Showing {}", self.session.account).into());
        self.search
            .update(cx, |search, cx| search.set_text("", window, cx));
        window.focus(&self.list_focus, cx);

        let request = self.state.reload();
        self.load(request, cx);
        self.load_outbox(cx);
        self.wake_due(cx);
        if let Some(reason) = slot.needs_password {
            self.needs_password = true;
            self.open_sign_in(reason, window, cx);
        }
        cx.notify();
    }

    /// `g n` / `g p`: the next or previous account.
    pub(super) fn cycle_account(
        &mut self,
        step: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.account_count < 2 {
            return;
        }
        let next = (self.active as isize + step).rem_euclid(self.account_count as isize) as usize;
        self.switch_account(next, window, cx);
    }

    /// The accounts in the sidebar, when there are several.
    pub(super) fn render_accounts(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.account_count < 2 {
            return None;
        }
        let mut entries: Vec<(usize, String, usize)> = self
            .others
            .iter()
            .map(|slot| (slot.index, label(&slot.session), slot.unread))
            .collect();
        entries.push((
            self.active,
            label(&self.session),
            self.state.counts(Folder::Inbox).unread,
        ));
        entries.sort_by_key(|(index, _, _)| *index);
        Some(
            div()
                .mt_3()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .px_2()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::TEXT_FAINT)
                        .child("Accounts"),
                )
                .children(entries.into_iter().map(|(index, name, unread)| {
                    let active = index == self.active;
                    div()
                        .id(ElementId::NamedInteger("account".into(), index as u64))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px_2()
                        .py(px(5.))
                        .rounded_md()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(if active {
                            theme::TEXT_STRONG
                        } else {
                            theme::TEXT_MUTED
                        })
                        .when(active, |item| item.bg(theme::FOLDER_ACTIVE))
                        .when(!active, |item| {
                            item.hover(|style| style.bg(theme::ROW_HOVER))
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.switch_account(index, window, cx)
                        }))
                        .child(div().min_w_0().truncate().child(name))
                        .when(unread > 0, |item| {
                            item.child(
                                div()
                                    .flex_none()
                                    .text_color(theme::ACCENT)
                                    .child(unread.to_string()),
                            )
                        })
                }))
                .into_any_element(),
        )
    }
}

fn label(session: &Session) -> String {
    if session.name.trim().is_empty() {
        session.account.clone()
    } else {
        format!("{} · {}", session.name.trim(), session.account)
    }
}
