//! The other messages of the selected mail's conversation, around it in the
//! reading pane: collapsed to a line each (sender, start of the text, date),
//! opened with a click to show their text, links working.

use std::collections::{HashMap, HashSet};

use gpui::{AnyElement, Context, ElementId, FontWeight, div, prelude::*, px, relative};

use super::body::Walk;
use super::{MailboxView, bodies_of};
use crate::models::{Contact, MailId, MailSummary};
use crate::ui::state::Body;
use crate::ui::{format, theme};

pub(super) struct Conversation {
    /// The list row it belongs to.
    pub row: MailId,
    /// All its messages, oldest first, the row's own included.
    pub messages: Vec<MailSummary>,
    /// Bodies of the opened messages (`None` while loading).
    pub bodies: HashMap<MailId, Option<Body>>,
    pub open: HashSet<MailId>,
}

impl MailboxView {
    /// Loads the selected row's conversation if it has one (again when it
    /// grew), drops it otherwise.
    pub(super) fn load_conversation(&mut self, cx: &mut Context<Self>) {
        let Some(mail) = self.state.selected_mail() else {
            self.conversation = None;
            return;
        };
        let (id, size) = (mail.id, mail.thread_size);
        if size <= 1 {
            self.conversation = None;
            return;
        }
        if let Some(conversation) = &self.conversation
            && conversation.row == id
            && conversation.messages.len() == size
        {
            return;
        }
        if self.conversation.as_ref().is_some_and(|c| c.row != id) {
            self.conversation = None;
        }
        self.run(
            cx,
            move |db| async move { db.conversation(id).await },
            move |view, result, cx| {
                // Another mail was selected meanwhile.
                if view.state.selected_id() != Some(id) {
                    return;
                }
                match result {
                    Ok(messages) => {
                        let (bodies, open) = match view.conversation.take() {
                            Some(old) if old.row == id => (old.bodies, old.open),
                            _ => (HashMap::new(), HashSet::new()),
                        };
                        view.conversation = Some(Conversation {
                            row: id,
                            messages,
                            bodies,
                            open,
                        });
                    }
                    Err(error) => view.show_error("Couldn't load the conversation", &error),
                }
                cx.notify();
            },
        );
    }

    /// Opens or closes a message of the conversation.
    pub(super) fn toggle_message(&mut self, id: MailId, cx: &mut Context<Self>) {
        let Some(conversation) = &mut self.conversation else {
            return;
        };
        if !conversation.open.remove(&id) {
            conversation.open.insert(id);
            if let std::collections::hash_map::Entry::Vacant(entry) = conversation.bodies.entry(id)
            {
                entry.insert(None);
                let storage = self.storage.clone();
                let contents = storage.run(move |db| async move { db.contents(&[id]).await });
                cx.spawn(async move |this, cx| {
                    let body = match contents.result().await {
                        Ok(contents) => storage.compute(move || bodies_of(contents)).result().await,
                        Err(error) => Err(error),
                    };
                    this.update(cx, |view, cx| {
                        let loaded = match body.map(|mut bodies| bodies.pop()) {
                            Ok(Some((_, body))) => Some(body),
                            Ok(None) => Some(Body::plain("")),
                            Err(error) => {
                                view.show_error("Couldn't load the message", &error);
                                None
                            }
                        };
                        if let Some(body) = &loaded {
                            view.cache_inline_images(id, &body.document.clone());
                        }
                        if let Some(conversation) = &mut view.conversation {
                            match loaded {
                                Some(body) => conversation.bodies.insert(id, Some(body)),
                                None => conversation.bodies.remove(&id),
                            };
                        }
                        if view.reader.load_images {
                            view.load_conversation_images(cx);
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
        }
        cx.notify();
    }

    /// Remote images of the opened messages, once the user loads images.
    pub(super) fn load_conversation_images(&mut self, cx: &mut Context<Self>) {
        let documents: Vec<_> = self
            .conversation
            .iter()
            .flat_map(|conversation| {
                conversation
                    .open
                    .iter()
                    .filter_map(|id| conversation.bodies.get(id)?.as_ref())
                    .map(|body| body.document.clone())
            })
            .collect();
        for document in documents {
            self.load_remote_images(&document, cx);
        }
    }

    /// The conversation's other messages before and after the selected one.
    pub(super) fn render_conversation(
        &self,
        cx: &mut Context<Self>,
    ) -> (Vec<AnyElement>, Vec<AnyElement>) {
        let Some(conversation) = &self.conversation else {
            return (Vec::new(), Vec::new());
        };
        if self.state.selected_id() != Some(conversation.row) {
            return (Vec::new(), Vec::new());
        }
        let now = chrono::Local::now();
        let at = conversation
            .messages
            .iter()
            .position(|message| message.id == conversation.row)
            .unwrap_or(conversation.messages.len());
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for (index, message) in conversation.messages.iter().enumerate() {
            if message.id == conversation.row {
                continue;
            }
            let card = self.render_message(conversation, message, &now, cx);
            if index < at {
                before.push(card);
            } else {
                after.push(card);
            }
        }
        (before, after)
    }

    fn render_message(
        &self,
        conversation: &Conversation,
        message: &MailSummary,
        now: &chrono::DateTime<chrono::Local>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = message.id;
        let open = conversation.open.contains(&id);
        let header = div()
            .id(ElementId::NamedInteger("message".into(), id.0 as u64))
            .flex()
            .items_center()
            .gap_2()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_message(id, cx)))
            .child(avatar(&message.from))
            .child(
                div()
                    .flex_none()
                    .max_w(relative(0.45))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if message.unread {
                        theme::TEXT_STRONG
                    } else {
                        theme::TEXT
                    })
                    .child(message.from.display_name().to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme::TEXT_MUTED)
                    .child(if open {
                        format!("to {}", recipients(&message.to))
                    } else {
                        message.preview.clone()
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme::TEXT_MUTED)
                    .child(format::list_date(&message.date, now)),
            );
        let body = open.then(|| match conversation.bodies.get(&id) {
            Some(Some(body)) => {
                let mut walk = Walk::read_only(
                    id,
                    body.document.clone(),
                    self.reader.load_images || body.images_allowed,
                );
                div()
                    .pt_2()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .line_height(relative(1.55))
                    .children(self.render_blocks(&body.document.blocks, &mut walk, cx))
                    .into_any_element()
            }
            _ => div()
                .pt_2()
                .text_color(theme::TEXT_FAINT)
                .child("Loading…")
                .into_any_element(),
        });
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(theme::BORDER)
            .bg(theme::LIST_BG)
            .flex()
            .flex_col()
            .child(header)
            .children(body)
            .into_any_element()
    }
}

fn recipients(to: &[Contact]) -> String {
    to.iter()
        .map(Contact::display_name)
        .collect::<Vec<_>>()
        .join(", ")
}

fn avatar(contact: &Contact) -> impl IntoElement {
    div()
        .flex_none()
        .size(px(22.))
        .rounded_full()
        .bg(theme::avatar_color(&contact.email))
        .flex()
        .items_center()
        .justify_center()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::TEXT_STRONG)
        .child(contact.initials())
}
