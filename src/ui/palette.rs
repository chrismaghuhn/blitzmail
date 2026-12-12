//! The command palette (Ctrl+K): every action by name, with its shortcut.
//! Typing filters by words of the name (and a few synonyms: "trash" finds
//! Delete); ↑↓ choose, Enter runs. The window runs the chosen action on the
//! mail list, as if its shortcut had been pressed there.

use std::ops::Range;

use gpui::{
    Action, AnyElement, Context, Entity, EventEmitter, Focusable, FontWeight, ScrollStrategy,
    Subscription, UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};

use super::actions::{
    AllowImages, Archive, ClearSearch, CloseOverlay, CopySelection, Delete, FocusSearch, Forward,
    GoToArchive, GoToInbox, GoToSent, GoToTrash, LoadImages, NewMessage, NextAccount, NextSplit,
    PreviousAccount, Quit, RemindMe, Reply, ReplyAll, RunCommand, SaveAttachments, SelectAllText,
    SelectFirst, SelectLast, SelectNext, SelectNextCommand, SelectPrev, SelectPrevCommand,
    ShowOriginal, ShowOutbox, ShowShortcuts, ShowSnoozed, Snooze, ToggleOriginalColors, ToggleRead,
    ToggleStar, Undo, Unsubscribe,
};
use super::text_input::{TextInput, TextInputEvent};
use super::theme;

const ROW_HEIGHT: f32 = 34.;
/// Rows on screen before the list scrolls.
const VISIBLE_ROWS: usize = 9;

pub struct Command {
    pub label: &'static str,
    pub keys: &'static str,
    /// More words it is found by.
    pub synonyms: &'static str,
    pub action: Box<dyn Action>,
}

fn command(
    label: &'static str,
    keys: &'static str,
    synonyms: &'static str,
    action: impl Action,
) -> Command {
    Command {
        label,
        keys,
        synonyms,
        action: Box::new(action),
    }
}

/// Everything the palette offers, in the order shown before typing.
pub fn commands() -> Vec<Command> {
    let quit = if cfg!(target_os = "macos") {
        "⌘Q"
    } else {
        "Ctrl+Q"
    };
    vec![
        command("New message", "c", "compose write", NewMessage),
        command("Reply", "r", "answer", Reply),
        command("Reply all", "a", "answer everyone", ReplyAll),
        command("Forward", "f", "send on", Forward),
        command("Archive", "e", "done", Archive),
        command("Delete", "#", "trash remove bin", Delete),
        command("Mark as read or unread", "u", "unread seen", ToggleRead),
        command("Star or unstar", "s", "flag favorite", ToggleStar),
        command("Undo", "z", "back revert", Undo),
        command("Snooze", "h", "later remind hide defer", Snooze),
        command(
            "Remind me if no reply",
            "⇧H",
            "follow up reminder answer",
            RemindMe,
        ),
        command(
            "Unsubscribe",
            if cfg!(target_os = "macos") {
                "⌘U"
            } else {
                "Ctrl+U"
            },
            "newsletter list stop opt out",
            Unsubscribe,
        ),
        command("Next split", "Tab", "important newsletters tab", NextSplit),
        command("Snoozed mail", "g h", "later hidden", ShowSnoozed),
        command("Next account", "g n", "switch mailbox other", NextAccount),
        command(
            "Previous account",
            "g p",
            "switch mailbox other",
            PreviousAccount,
        ),
        command(
            "Save all attachments",
            "",
            "download files",
            SaveAttachments,
        ),
        command("Load images", "i", "pictures remote show", LoadImages),
        command(
            "Always load images from this sender",
            "",
            "pictures remote trust allow",
            AllowImages,
        ),
        command(
            "Show original in browser",
            "",
            "html source view web",
            ShowOriginal,
        ),
        command(
            "Original colors",
            "",
            "light white design theme",
            ToggleOriginalColors,
        ),
        command(
            "Copy text",
            if cfg!(target_os = "macos") {
                "⌘C"
            } else {
                "Ctrl+C"
            },
            "clipboard selection",
            CopySelection,
        ),
        command(
            "Select all text",
            if cfg!(target_os = "macos") {
                "⌘A"
            } else {
                "Ctrl+A"
            },
            "mark everything",
            SelectAllText,
        ),
        command("Search", "/", "find filter", FocusSearch),
        command("Clear search", "Esc", "reset filter", ClearSearch),
        command("Go to Inbox", "g i", "folder", GoToInbox),
        command("Go to Sent", "g s", "folder", GoToSent),
        command("Go to Archive", "g a", "folder", GoToArchive),
        command("Go to Trash", "g t", "folder bin", GoToTrash),
        command(
            "Outbox and drafts",
            "g o",
            "scheduled queue later unsent",
            ShowOutbox,
        ),
        command("Next mail", "j", "down", SelectNext),
        command("Previous mail", "k", "up", SelectPrev),
        command("First mail", "g g", "top", SelectFirst),
        command("Last mail", "G", "bottom end", SelectLast),
        command("Keyboard shortcuts", "?", "help keys", ShowShortcuts),
        command("Quit BlitzMail", quit, "exit close", Quit),
    ]
}

/// The commands matching `query`, best first: every word of it must start a
/// word of the name or a synonym. Names that start with the first word come
/// first; otherwise the order of `commands` stays.
pub fn matching(commands: &[Command], query: &str) -> Vec<usize> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<(bool, usize)> = commands
        .iter()
        .enumerate()
        .filter_map(|(ix, command)| {
            let label = command.label.to_lowercase();
            let text = format!("{label} {}", command.synonyms);
            let starts_a_word = |word: &String| {
                text.split_whitespace()
                    .any(|w| w.starts_with(word.as_str()))
            };
            words.iter().all(starts_a_word).then(|| {
                let leading = words
                    .first()
                    .is_none_or(|first| label.starts_with(first.as_str()));
                (!leading, ix)
            })
        })
        .collect();
    found.sort();
    found.into_iter().map(|(_, ix)| ix).collect()
}

pub enum PaletteEvent {
    /// Run this on the mail list.
    Run(Box<dyn Action>),
    Closed,
}

pub struct CommandPalette {
    input: Entity<TextInput>,
    commands: Vec<Command>,
    /// Indices into `commands`, best first.
    matches: Vec<usize>,
    /// Index into `matches`.
    selected: usize,
    scroll: UniformListScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<PaletteEvent> for CommandPalette {}

impl CommandPalette {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextInput::new("Type a command…", cx));
        window.focus(&input.focus_handle(cx), cx);
        let subscription = cx.subscribe(&input, |this, input, _: &TextInputEvent, cx| {
            this.matches = matching(&this.commands, input.read(cx).text());
            this.select(0);
            cx.notify();
        });
        let commands = commands();
        Self {
            input,
            matches: (0..commands.len()).collect(),
            commands,
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            _subscription: subscription,
        }
    }

    fn select(&mut self, ix: usize) {
        self.selected = ix;
        self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
    }

    fn select_next(&mut self, _: &SelectNextCommand, _: &mut Window, cx: &mut Context<Self>) {
        if !self.matches.is_empty() {
            self.select((self.selected + 1) % self.matches.len());
            cx.notify();
        }
    }

    fn select_prev(&mut self, _: &SelectPrevCommand, _: &mut Window, cx: &mut Context<Self>) {
        if !self.matches.is_empty() {
            self.select((self.selected + self.matches.len() - 1) % self.matches.len());
            cx.notify();
        }
    }

    fn run(&mut self, _: &RunCommand, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(&ix) = self.matches.get(self.selected) {
            cx.emit(PaletteEvent::Run(self.commands[ix].action.boxed_clone()));
        }
    }

    fn close(&mut self, _: &CloseOverlay, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(PaletteEvent::Closed);
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        range
            .map(|ix| {
                let command = &self.commands[self.matches[ix]];
                let selected = ix == self.selected;
                div()
                    .id(ix)
                    .h(px(ROW_HEIGHT))
                    .px_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |row| row.bg(theme::ROW_SELECTED))
                    .when(!selected, |row| {
                        row.hover(|style| style.bg(theme::ROW_HOVER))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(ix);
                        this.run(&RunCommand, window, cx);
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(if selected {
                                theme::TEXT_STRONG
                            } else {
                                theme::TEXT
                            })
                            .child(command.label),
                    )
                    .when(!command.keys.is_empty(), |row| {
                        row.child(
                            div()
                                .flex_none()
                                .px(px(5.))
                                .rounded(px(4.))
                                .bg(theme::KEYCAP_BG)
                                .border_1()
                                .border_color(theme::KEYCAP_BORDER)
                                .text_xs()
                                .text_color(theme::TEXT_MUTED)
                                .child(command.keys),
                        )
                    })
                    .into_any_element()
            })
            .collect()
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = if self.matches.is_empty() {
            div()
                .h(px(ROW_HEIGHT))
                .px_3()
                .flex()
                .items_center()
                .text_color(theme::TEXT_FAINT)
                .child("No command matches")
                .into_any_element()
        } else {
            let rows = self.matches.len().min(VISIBLE_ROWS);
            uniform_list(
                "commands",
                self.matches.len(),
                cx.processor(|this, range: Range<usize>, _window, cx| this.render_rows(range, cx)),
            )
            .track_scroll(&self.scroll)
            .h(px(ROW_HEIGHT * rows as f32))
            .into_any_element()
        };

        div()
            .key_context("CommandPalette")
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_prev))
            .on_action(cx.listener(Self::run))
            .on_action(cx.listener(Self::close))
            .w_full()
            .max_w(px(560.))
            .flex()
            .flex_col()
            .rounded_lg()
            .bg(theme::SIDEBAR_BG)
            .border_1()
            .border_color(theme::BORDER)
            .shadow_lg()
            .child(
                div()
                    .h(px(44.))
                    .px_4()
                    .flex()
                    .items_center()
                    .border_b_1()
                    .border_color(theme::BORDER)
                    .child(div().flex_1().h_full().child(self.input.clone())),
            )
            .child(div().p_2().child(list))
            .child(
                div()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(theme::BORDER_SUBTLE)
                    .text_xs()
                    .text_color(theme::TEXT_FAINT)
                    .font_weight(FontWeight::NORMAL)
                    .child("↑↓ choose · Enter run · Esc close"),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(query: &str) -> Vec<&'static str> {
        let commands = commands();
        matching(&commands, query)
            .into_iter()
            .map(|ix| commands[ix].label)
            .collect()
    }

    #[test]
    fn words_match_the_start_of_words_in_names_and_synonyms() {
        assert_eq!(labels("arch"), ["Archive", "Go to Archive"]);
        assert_eq!(labels("trash"), ["Delete", "Go to Trash"]);
        assert_eq!(labels("go in"), ["Go to Inbox"]);
        assert_eq!(labels("unread"), ["Mark as read or unread"]);
        assert!(labels("xyz").is_empty());
        assert_eq!(labels("").len(), commands().len());
    }
}
