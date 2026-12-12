//! The reading pane on the right.

use gpui::{AnyElement, ElementId, FontWeight, SharedString, div, prelude::*, px};

use super::{format, theme};
use crate::models::{Contact, MailSummary};

/// What the pane shows besides the selected mail's header.
pub struct Parts {
    /// Goes below the header, where it is seen without scrolling.
    pub attachments: Option<AnyElement>,
    /// The body; usually prefetched, so `None` ("Loading…") is rare.
    pub body: Option<AnyElement>,
    /// Other messages of the conversation, older and newer than this one.
    pub before: Vec<AnyElement>,
    pub after: Vec<AnyElement>,
}

/// The header comes from the list row. `has_selection` tells an empty
/// selection apart from one whose summary is still loading. `link_hint` is
/// where the link under the mouse goes (and whether it misleads), shown in
/// the pane's corner like a browser does.
pub fn render(
    email: Option<&MailSummary>,
    has_selection: bool,
    parts: Parts,
    link_hint: Option<(SharedString, bool)>,
) -> AnyElement {
    let Parts {
        attachments,
        body,
        before,
        after,
    } = parts;
    let Some(email) = email else {
        return div()
            .flex_1()
            .h_full()
            .bg(theme::READER_BG)
            .flex()
            .items_center()
            .justify_center()
            .text_color(theme::TEXT_FAINT)
            .child(if has_selection {
                "Loading…"
            } else {
                "No conversation selected"
            })
            .into_any_element();
    };

    let pane = div()
        // A new id per mail resets the scroll position when the selection changes.
        .id(ElementId::NamedInteger("reader".into(), email.id.0 as u64))
        .size_full()
        .overflow_y_scroll()
        .child(
            div()
                .max_w(px(780.))
                .px_8()
                .py_6()
                .flex()
                .flex_col()
                .gap_5()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .text_xl()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::TEXT_STRONG)
                        .child(div().min_w_0().child(email.subject.clone()))
                        .when(email.flagged, |title| {
                            title.child(div().flex_none().text_color(theme::STAR).child("★"))
                        }),
                )
                .children(before)
                .child(header(email))
                .children(attachments)
                .child(div().h(px(1.)).bg(theme::BORDER))
                .child(match body {
                    Some(body) => body,
                    None => div()
                        .text_color(theme::TEXT_FAINT)
                        .child("Loading…")
                        .into_any_element(),
                })
                .children(after),
        );
    div()
        .relative()
        .flex_1()
        .min_w_0()
        .h_full()
        .bg(theme::READER_BG)
        .child(pane)
        .when_some(link_hint, |reader, (hint, misleading)| {
            reader.child(
                div()
                    .absolute()
                    .bottom_2()
                    .left_2()
                    .max_w(px(520.))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(theme::INPUT_BG)
                    .border_1()
                    .border_color(if misleading {
                        theme::ERROR
                    } else {
                        theme::BORDER
                    })
                    .text_xs()
                    .truncate()
                    .text_color(if misleading {
                        theme::ERROR
                    } else {
                        theme::TEXT_MUTED
                    })
                    .child(hint),
            )
        })
        .into_any_element()
}

fn header(email: &MailSummary) -> impl IntoElement {
    let recipients = email
        .to
        .iter()
        .map(Contact::display_name)
        .collect::<Vec<_>>()
        .join(", ");

    div()
        .flex()
        .items_center()
        .gap_3()
        .child(avatar(&email.from))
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
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::TEXT_STRONG)
                                .child(email.from.display_name().to_string()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .child(format::full_date(&email.date)),
                        ),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .text_color(theme::TEXT_MUTED)
                        .child(format!("{} · to {recipients}", email.from.email)),
                ),
        )
}

fn avatar(contact: &Contact) -> impl IntoElement {
    div()
        .flex_none()
        .size(px(36.))
        .rounded_full()
        .bg(theme::avatar_color(&contact.email))
        .flex()
        .items_center()
        .justify_center()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::TEXT_STRONG)
        .child(contact.initials())
}
