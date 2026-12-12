//! The `?` overlay: every shortcut and search operator at a glance.

use gpui::{FontWeight, IntoElement, div, prelude::*, px};

use super::theme;

const MAC: bool = cfg!(target_os = "macos");

/// Groups of (keys, what they do).
fn sections() -> [(&'static str, Vec<(&'static str, &'static str)>); 4] {
    [
        (
            "Moving around",
            vec![
                ("j  k", "next / previous mail"),
                ("g g  G", "first / last mail"),
                ("g i  g s  g a  g t", "Inbox, Sent, Archive, Trash"),
                ("/", "search"),
                (if MAC { "⌘K" } else { "Ctrl+K" }, "all commands"),
                ("?", "this overview"),
            ],
        ),
        (
            "Mail",
            vec![
                ("e", "archive"),
                ("#  Del", "delete"),
                ("u", "read / unread"),
                ("s", "star"),
                ("z", "undo"),
                ("h  ⇧H", "snooze, remind me if no reply"),
                (if MAC { "⌘U" } else { "Ctrl+U" }, "unsubscribe"),
                ("Tab", "inbox split: important, newsletters"),
                ("r  a  f", "reply, reply all, forward"),
                ("c", "new message"),
            ],
        ),
        (
            "Writing",
            vec![
                (if MAC { "⌘↵" } else { "Ctrl+Enter" }, "send"),
                ("Tab  Shift+Tab", "next / previous field"),
                (
                    if MAC { "⇧⌘A" } else { "Ctrl+Shift+A" },
                    "attach files (or drop them)",
                ),
                ("Esc", "discard (asks once you typed)"),
            ],
        ),
        (
            "Search",
            vec![
                ("from:anna  to:max", "sender, recipients"),
                ("subject:rechnung", "subject"),
                ("is:unread  is:starred", "unread, starred"),
                ("has:attachment", "with attachments"),
                ("is:newsletter  is:snoozed", "lists, snoozed"),
                ("after:2026-01-01", "from that day on"),
                ("before:31.1.2026", "before that day"),
                ("in:archive  in:all", "another folder, all"),
                ("\"exact words\"", "as a phrase"),
            ],
        ),
    ]
}

/// The overview's panel; the window puts it over a dimmed backdrop.
pub fn panel() -> impl IntoElement {
    div()
        .w_full()
        .max_w(px(780.))
        .max_h_full()
        .p_5()
        .flex()
        .flex_col()
        .gap_4()
        .rounded_lg()
        .bg(theme::SIDEBAR_BG)
        .border_1()
        .border_color(theme::BORDER)
        .shadow_lg()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme::TEXT_STRONG)
                        .child("Keyboard shortcuts"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme::TEXT_FAINT)
                        .child("Esc to close"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_x_8()
                .gap_y_4()
                .children(sections().into_iter().map(|(title, rows)| {
                    div()
                        .w(px(340.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .pb_1()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::TEXT_MUTED)
                                .child(title),
                        )
                        .children(rows.into_iter().map(|(keys, what)| {
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .child(
                                    // A flex row: the keycap is as wide as its keys.
                                    div().w(px(170.)).flex_none().flex().child(
                                        div()
                                            .px(px(5.))
                                            .rounded(px(4.))
                                            .bg(theme::KEYCAP_BG)
                                            .border_1()
                                            .border_color(theme::KEYCAP_BORDER)
                                            .text_xs()
                                            .text_color(theme::TEXT)
                                            .child(keys),
                                    ),
                                )
                                .child(div().text_color(theme::TEXT_MUTED).child(what))
                        }))
                })),
        )
}
