//! Inbox zero in the window: snoozing (`h`), "remind me if no reply"
//! (`Shift+H`), the split inbox (Important / Newsletters / Everything, Tab
//! switches), unsubscribing (`Ctrl+U`), and waking what is due once a
//! minute.

use std::time::Duration;

use chrono::{DateTime, Datelike, Local, NaiveTime, TimeZone, Weekday};
use gpui::{AnyElement, Context, ElementId, FocusHandle, FontWeight, Window, div, prelude::*, px};

use super::MailboxView;
use crate::models::draft::DraftKind;
use crate::models::{Folder, MailId};
use crate::ui::actions::{CloseOverlay, RunCommand, SelectNextCommand, SelectPrevCommand};
use crate::ui::{format, theme};
use crate::unsubscribe::{self, Method};

/// How often due snoozes and reminders are looked for.
const WAKE_EVERY: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Split {
    /// Mail from people: no mailing-list headers.
    #[default]
    Important,
    /// Mail from mailing lists and newsletters.
    Newsletters,
    Everything,
}

impl Split {
    pub const ALL: [Split; 3] = [Split::Important, Split::Newsletters, Split::Everything];

    pub fn label(self) -> &'static str {
        match self {
            Split::Important => "Important",
            Split::Newsletters => "Newsletters",
            Split::Everything => "Everything",
        }
    }

    /// The search operator the split adds to the inbox's query.
    pub fn operator(self) -> &'static str {
        match self {
            Split::Important => "is:personal",
            Split::Newsletters => "is:newsletter",
            Split::Everything => "",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Purpose {
    Snooze,
    Remind,
}

/// The time picker for snoozing and reminders.
pub(super) struct Picker {
    pub purpose: Purpose,
    pub choices: Vec<(&'static str, DateTime<Local>)>,
    pub selected: usize,
    pub focus: FocusHandle,
}

fn at_hour(day: chrono::NaiveDate, hour: u32) -> Option<DateTime<Local>> {
    Local
        .from_local_datetime(&day.and_time(NaiveTime::from_hms_opt(hour, 0, 0)?))
        .earliest()
}

/// When a snoozed mail can come back.
pub fn snooze_choices(now: DateTime<Local>) -> Vec<(&'static str, DateTime<Local>)> {
    let today = now.date_naive();
    let mut choices = vec![("In 3 hours", now + chrono::Duration::hours(3))];
    if let Some(evening) =
        at_hour(today, 18).filter(|evening| *evening > now + chrono::Duration::hours(3))
    {
        choices.push(("This evening", evening));
    }
    if let Some(tomorrow) = today.succ_opt().and_then(|day| at_hour(day, 8)) {
        choices.push(("Tomorrow morning", tomorrow));
    }
    let to_monday = (7 - today.weekday().num_days_from_monday()) % 7;
    let to_monday = if to_monday == 0 { 7 } else { to_monday };
    let monday = today + chrono::Duration::days(to_monday.into());
    if to_monday > 1
        && monday.weekday() == Weekday::Mon
        && let Some(monday) = at_hour(monday, 8)
    {
        choices.push(("Monday morning", monday));
    }
    if let Some(week) = at_hour(today + chrono::Duration::days(7), 8) {
        choices.push(("In a week", week));
    }
    choices
}

/// When to be reminded if nobody answers.
pub fn remind_choices(now: DateTime<Local>) -> Vec<(&'static str, DateTime<Local>)> {
    vec![
        ("Tomorrow", now + chrono::Duration::days(1)),
        ("In 3 days", now + chrono::Duration::days(3)),
        ("In a week", now + chrono::Duration::days(7)),
        ("In 2 weeks", now + chrono::Duration::days(14)),
    ]
}

impl MailboxView {
    /// Looks for due snoozes and reminders once a minute.
    pub(super) fn keep_waking(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(WAKE_EVERY).await;
                let woken = this.update(cx, |view, cx| {
                    view.wake_due(cx);
                    view.refresh_other_counts(cx);
                });
                if woken.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Brings back what is due now: snoozed mail and unanswered reminders.
    pub(super) fn wake_due(&mut self, cx: &mut Context<Self>) {
        let me = self.session.account.clone();
        self.run(
            cx,
            move |db| async move { db.wake_due(Local::now(), &me).await },
            |view, result, cx| match result {
                Ok(back) if back.is_empty() => {}
                Ok(back) => {
                    view.status = Some(
                        match back.len() {
                            1 => format!("Back in your inbox: “{}”", back[0]),
                            n => format!("{n} mails are back in your inbox"),
                        }
                        .into(),
                    );
                    if let Some(sync) = &view.session.sync {
                        sync.changes_queued();
                    }
                    let request = view.state.refresh();
                    view.load(request, cx);
                    cx.notify();
                }
                Err(error) => log::warn!("waking snoozed mail: {error:#}"),
            },
        );
    }

    pub(super) fn open_picker(
        &mut self,
        purpose: Purpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.overlay_open() {
            return;
        }
        let Some(mail) = self.state.selected_mail() else {
            return;
        };
        if purpose == Purpose::Snooze
            && (mail.folder != Folder::Inbox || self.state.folder() != Folder::Inbox)
        {
            self.status = Some("Only mail in the inbox can be snoozed".into());
            cx.notify();
            return;
        }
        let now = Local::now();
        let choices = match purpose {
            Purpose::Snooze => snooze_choices(now),
            Purpose::Remind => remind_choices(now),
        };
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.picker = Some(Picker {
            purpose,
            choices,
            selected: 0,
            focus,
        });
        cx.notify();
    }

    fn close_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    fn picker_next(&mut self, _: &SelectNextCommand, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = &mut self.picker {
            picker.selected = (picker.selected + 1).min(picker.choices.len().saturating_sub(1));
            cx.notify();
        }
    }

    fn picker_prev(&mut self, _: &SelectPrevCommand, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(picker) = &mut self.picker {
            picker.selected = picker.selected.saturating_sub(1);
            cx.notify();
        }
    }

    fn picker_run(&mut self, _: &RunCommand, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = &self.picker else {
            return;
        };
        let index = picker.selected;
        self.pick(index, window, cx);
    }

    fn picker_close(&mut self, _: &CloseOverlay, window: &mut Window, cx: &mut Context<Self>) {
        self.close_picker(window, cx);
    }

    /// Takes the picker's choice `index`.
    pub(super) fn pick(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.picker.take() else {
            return;
        };
        window.focus(&self.list_focus, cx);
        let Some(&(label, at)) = picker.choices.get(index) else {
            return;
        };
        match picker.purpose {
            Purpose::Snooze => {
                if let Some(mail) = self.state.snooze_selected(at.timestamp()) {
                    self.status = Some(
                        format!(
                            "“{}” snoozed until {} · z to undo",
                            mail.subject,
                            format::full_date(&at)
                        )
                        .into(),
                    );
                    self.changed(cx);
                }
            }
            Purpose::Remind => {
                let Some(id) = self.state.selected_id() else {
                    return;
                };
                let note = format!(
                    "Reminding you {} ({}) unless someone replies",
                    label.to_lowercase(),
                    format::full_date(&at)
                );
                self.run(
                    cx,
                    move |db| async move { db.set_reminder(id, at).await },
                    move |view, result, cx| {
                        match result {
                            Ok(()) => view.status = Some(note.into()),
                            Err(error) => view.show_error("Couldn't set the reminder", &error),
                        }
                        cx.notify();
                    },
                );
            }
        }
        cx.notify();
    }

    pub(super) fn render_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let picker = self.picker.as_ref()?;
        let title = match picker.purpose {
            Purpose::Snooze => "Snooze until…",
            Purpose::Remind => "Remind me if nobody replies…",
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_start()
                .justify_center()
                .pt(px(120.))
                .bg(theme::OVERLAY)
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.close_picker(window, cx)),
                )
                .child(
                    div()
                        .key_context("Picker")
                        .track_focus(&picker.focus)
                        .on_action(cx.listener(Self::picker_next))
                        .on_action(cx.listener(Self::picker_prev))
                        .on_action(cx.listener(Self::picker_run))
                        .on_action(cx.listener(Self::picker_close))
                        .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .w(px(380.))
                        .max_w_full()
                        .h_auto()
                        .p_2()
                        .rounded_lg()
                        .bg(theme::SIDEBAR_BG)
                        .border_1()
                        .border_color(theme::BORDER)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme::TEXT_STRONG)
                                .child(title),
                        )
                        .children(
                            picker
                                .choices
                                .iter()
                                .enumerate()
                                .map(|(index, (label, at))| {
                                    let selected = index == picker.selected;
                                    div()
                                        .id(ElementId::NamedInteger("choice".into(), index as u64))
                                        .px_2()
                                        .py(px(6.))
                                        .rounded_md()
                                        .flex()
                                        .justify_between()
                                        .gap_4()
                                        .cursor_pointer()
                                        .when(selected, |row| row.bg(theme::ROW_SELECTED))
                                        .when(!selected, |row| {
                                            row.hover(|style| style.bg(theme::ROW_HOVER))
                                        })
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.pick(index, window, cx)
                                        }))
                                        .child(div().text_color(theme::TEXT).child(*label))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme::TEXT_MUTED)
                                                .child(format::full_date(at)),
                                        )
                                }),
                        )
                        .child(
                            div()
                                .px_2()
                                .pt_1()
                                .text_xs()
                                .text_color(theme::TEXT_FAINT)
                                .child("↑↓ choose · Enter take · Esc close"),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Switches the inbox split (Tab: next).
    pub(super) fn switch_split(&mut self, step: isize, cx: &mut Context<Self>) {
        if self.state.folder() != Folder::Inbox || self.outbox.open {
            return;
        }
        let at = Split::ALL
            .iter()
            .position(|split| *split == self.split)
            .unwrap_or(0) as isize;
        let next = (at + step).rem_euclid(Split::ALL.len() as isize) as usize;
        self.set_split(Split::ALL[next], cx);
    }

    pub(super) fn set_split(&mut self, split: Split, cx: &mut Context<Self>) {
        if self.split == split {
            return;
        }
        self.split = split;
        let request = self.state.reload();
        self.load(request, cx);
        cx.notify();
    }

    /// Unread mails per split, for the tabs.
    pub(super) fn load_split_counts(&mut self, cx: &mut Context<Self>) {
        self.run(
            cx,
            |db| async move {
                let personal = db.list_ids(Folder::Inbox, "is:personal is:unread").await?;
                let lists = db
                    .list_ids(Folder::Inbox, "is:newsletter is:unread")
                    .await?;
                Ok((personal.len(), lists.len()))
            },
            |view, result, cx| {
                if let Ok(counts) = result {
                    view.split_unread = counts;
                    cx.notify();
                }
            },
        );
    }

    /// The tabs above the inbox list.
    pub(super) fn render_split_tabs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.state.folder() != Folder::Inbox
            || self.outbox.open
            || !self.state.query().is_empty()
        {
            return None;
        }
        Some(
            div()
                .flex_none()
                .flex()
                .gap_1()
                .px_3()
                .pb_2()
                .children(Split::ALL.into_iter().map(|split| {
                    let active = split == self.split;
                    let unread = match split {
                        Split::Important => self.split_unread.0,
                        Split::Newsletters => self.split_unread.1,
                        Split::Everything => 0,
                    };
                    div()
                        .id(split.label())
                        .px_2()
                        .py(px(3.))
                        .rounded_md()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .cursor_pointer()
                        .text_color(if active {
                            theme::TEXT_STRONG
                        } else {
                            theme::TEXT_MUTED
                        })
                        .when(active, |tab| tab.bg(theme::FOLDER_ACTIVE))
                        .when(!active, |tab| tab.hover(|style| style.bg(theme::ROW_HOVER)))
                        .on_click(cx.listener(move |this, _, _, cx| this.set_split(split, cx)))
                        .child(split.label())
                        .when(unread > 0, |tab| {
                            tab.child(div().text_color(theme::ACCENT).child(unread.to_string()))
                        })
                }))
                .into_any_element(),
        )
    }

    /// The query a list load runs: the search plus the inbox split.
    pub(super) fn effective_query(&self, folder: Folder, query: &str) -> String {
        if folder != Folder::Inbox || query.contains("is:snoozed") || query.contains("in:") {
            return query.to_string();
        }
        match self.split.operator() {
            "" => query.to_string(),
            operator => format!("{query} {operator}"),
        }
    }

    /// Unsubscribes from the selected mail's list (see `unsubscribe`).
    pub(super) fn unsubscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.state.selected_id() else {
            return;
        };
        let downloads = self.session.downloads.clone();
        let pending = self.storage.run(move |db| async move {
            let info = db.unsubscribe_info(id).await?;
            // Mail cached before BlitzMail kept list headers: look them up.
            match info {
                Some(info) if !info.known && info.on_server => {
                    let _ = downloads.html(id).result().await;
                    db.unsubscribe_info(id).await
                }
                other => Ok(other),
            }
        });
        let host = self.session.imap_host.clone();
        cx.spawn_in(window, async move |this, cx| {
            let info = pending.result().await;
            this.update_in(cx, |view, window, cx| {
                match info {
                    Ok(Some(info)) => match unsubscribe::plan(&info, host.as_deref()) {
                        Some(method) => view.unsubscribe_with(id, method, window, cx),
                        None => {
                            view.status = Some("This mail offers no way to unsubscribe".into());
                        }
                    },
                    Ok(None) => {}
                    Err(error) => view.show_error("Couldn't unsubscribe", &error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn unsubscribe_with(
        &mut self,
        id: MailId,
        method: Method,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match method {
            Method::OneClick(url) => {
                let posting = self.session.web.one_click_unsubscribe(&url);
                let host = host_of(&url);
                self.status = Some(format!("Unsubscribing at {host}…").into());
                cx.spawn_in(window, async move |this, cx| {
                    let result = posting.await;
                    this.update_in(cx, |view, window, cx| {
                        match result {
                            Ok(()) => {
                                view.archive_after_unsubscribe(id, window, cx);
                                view.status =
                                    Some(format!("Unsubscribed ({host}) and archived").into());
                            }
                            Err(error) => view.show_error("Unsubscribing failed", &error),
                        }
                        cx.notify();
                    })
                    .ok();
                })
                .detach();
            }
            Method::Mail(draft) => {
                let note = format!(
                    "Unsubscribe mail to {} goes out in a moment (z to undo); archived",
                    draft.to
                );
                self.archive_after_unsubscribe(id, window, cx);
                self.queue(DraftKind::New, draft, None, Some(note), cx);
            }
            Method::Web(url) => {
                (self.open_url)(&url, cx);
                self.status = Some(
                    format!(
                        "Opened the unsubscribe page at {} in your browser",
                        host_of(&url)
                    )
                    .into(),
                );
            }
        }
    }

    fn archive_after_unsubscribe(&mut self, id: MailId, _: &mut Window, cx: &mut Context<Self>) {
        if self.state.selected_id() == Some(id) && self.state.folder() == Folder::Inbox {
            self.state.archive_selected();
            self.changed(cx);
        }
    }
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("//").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#'])
        .next()
        .unwrap_or(rest)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snooze_offers_sensible_times() {
        let friday = Local.with_ymd_and_hms(2026, 12, 11, 12, 0, 0).unwrap();
        let labels: Vec<String> = snooze_choices(friday)
            .iter()
            .map(|(label, at)| format!("{label} {}", at.format("%a %H:%M")))
            .collect();
        assert_eq!(
            labels,
            [
                "In 3 hours Fri 15:00",
                "This evening Fri 18:00",
                "Tomorrow morning Sat 08:00",
                "Monday morning Mon 08:00",
                "In a week Fri 08:00"
            ]
        );
    }
}
