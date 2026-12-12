//! Actions of the mailbox window and their default key bindings.
//!
//! Bindings are scoped by key context so the single-letter shortcuts only work
//! while the mail list has focus and never fire while typing: `BlitzMail` is
//! the whole window, `MailList` the list, `SearchBar` the search field (a
//! sibling of the list, not a child), `PasswordPrompt` the sign-in dialog,
//! `Compose` the compose dialog (with `ComposePassword` around its password
//! field), `CommandPalette` and `Help` the two overlays. The text fields themselves use `TextInput` (see `text_input.rs`);
//! where a binding of a field and of its dialog share a key, the field's wins,
//! so Enter in the message body starts a new line.

use gpui::{App, KeyBinding, actions};

actions!(
    blitzmail,
    [
        SelectNext,
        SelectPrev,
        SelectFirst,
        SelectLast,
        Archive,
        FocusSearch,
        ConfirmSearch,
        CancelSearch,
        ClearSearch,
        GoToInbox,
        GoToSent,
        GoToArchive,
        GoToTrash,
        SubmitPassword,
        CancelSignIn,
        NewMessage,
        Reply,
        ReplyAll,
        Forward,
        SendMail,
        Discard,
        NextField,
        PreviousField,
        Delete,
        ToggleRead,
        ToggleStar,
        Undo,
        ShowShortcuts,
        OpenCommandPalette,
        SelectNextCommand,
        SelectPrevCommand,
        RunCommand,
        CloseOverlay,
        SaveAttachments,
        AttachFiles,
        LoadImages,
        AllowImages,
        ShowOriginal,
        ToggleOriginalColors,
        CopySelection,
        SelectAllText,
        SendLater,
        ShowOutbox,
        Snooze,
        RemindMe,
        Unsubscribe,
        NextSplit,
        PreviousSplit,
        ShowSnoozed,
        NextAccount,
        PreviousAccount,
        Quit,
    ]
);

/// `KeyBinding::new` does not resolve `secondary-`, so pick the platform's
/// primary modifier here.
const fn secondary(mac: &'static str, other: &'static str) -> &'static str {
    if cfg!(target_os = "macos") {
        mac
    } else {
        other
    }
}

pub fn bind_keys(cx: &mut App) {
    let list = Some("MailList");
    let search = Some("SearchBar");
    let prompt = Some("PasswordPrompt");
    let compose = Some("Compose");
    let palette = Some("CommandPalette");
    let help = Some("Help");
    let window = Some("BlitzMail");

    cx.bind_keys([
        KeyBinding::new("j", SelectNext, list),
        KeyBinding::new("down", SelectNext, list),
        KeyBinding::new("k", SelectPrev, list),
        KeyBinding::new("up", SelectPrev, list),
        KeyBinding::new("g g", SelectFirst, list),
        KeyBinding::new("home", SelectFirst, list),
        KeyBinding::new("shift-g", SelectLast, list),
        KeyBinding::new("end", SelectLast, list),
        KeyBinding::new("e", Archive, list),
        KeyBinding::new("i", LoadImages, list),
        KeyBinding::new(secondary("cmd-c", "ctrl-c"), CopySelection, list),
        KeyBinding::new(secondary("cmd-a", "ctrl-a"), SelectAllText, list),
        KeyBinding::new("/", FocusSearch, list),
        KeyBinding::new("escape", ClearSearch, list),
        KeyBinding::new("g i", GoToInbox, list),
        KeyBinding::new("g s", GoToSent, list),
        KeyBinding::new("g a", GoToArchive, list),
        KeyBinding::new("g t", GoToTrash, list),
        KeyBinding::new("g o", ShowOutbox, list),
        KeyBinding::new("g h", ShowSnoozed, list),
        KeyBinding::new("g n", NextAccount, list),
        KeyBinding::new("g p", PreviousAccount, list),
        KeyBinding::new("h", Snooze, list),
        KeyBinding::new("shift-h", RemindMe, list),
        KeyBinding::new(secondary("cmd-u", "ctrl-u"), Unsubscribe, list),
        KeyBinding::new("tab", NextSplit, list),
        KeyBinding::new("shift-tab", PreviousSplit, list),
        KeyBinding::new("up", SelectPrevCommand, Some("Picker")),
        KeyBinding::new("k", SelectPrevCommand, Some("Picker")),
        KeyBinding::new("down", SelectNextCommand, Some("Picker")),
        KeyBinding::new("j", SelectNextCommand, Some("Picker")),
        KeyBinding::new("enter", RunCommand, Some("Picker")),
        KeyBinding::new("escape", CloseOverlay, Some("Picker")),
        KeyBinding::new("c", NewMessage, list),
        KeyBinding::new("r", Reply, list),
        KeyBinding::new("a", ReplyAll, list),
        KeyBinding::new("f", Forward, list),
        // `#` as on a German keyboard (and in Superhuman); Delete everywhere.
        KeyBinding::new("#", Delete, list),
        KeyBinding::new("delete", Delete, list),
        KeyBinding::new("u", ToggleRead, list),
        KeyBinding::new("s", ToggleStar, list),
        KeyBinding::new("z", Undo, list),
        KeyBinding::new("?", ShowShortcuts, list),
        KeyBinding::new("enter", ConfirmSearch, search),
        KeyBinding::new("down", ConfirmSearch, search),
        KeyBinding::new("escape", CancelSearch, search),
        KeyBinding::new("enter", SubmitPassword, prompt),
        KeyBinding::new("escape", CancelSignIn, prompt),
        KeyBinding::new(secondary("cmd-enter", "ctrl-enter"), SendMail, compose),
        KeyBinding::new(
            secondary("cmd-shift-enter", "ctrl-shift-enter"),
            SendLater,
            compose,
        ),
        KeyBinding::new("escape", Discard, compose),
        KeyBinding::new("tab", NextField, compose),
        KeyBinding::new("enter", NextField, compose),
        KeyBinding::new("shift-tab", PreviousField, compose),
        KeyBinding::new(
            secondary("cmd-shift-a", "ctrl-shift-a"),
            AttachFiles,
            compose,
        ),
        KeyBinding::new("enter", SendMail, Some("ComposePassword")),
        KeyBinding::new("up", SelectPrevCommand, palette),
        KeyBinding::new("down", SelectNextCommand, palette),
        KeyBinding::new("enter", RunCommand, palette),
        KeyBinding::new("escape", CloseOverlay, palette),
        KeyBinding::new(secondary("cmd-k", "ctrl-k"), CloseOverlay, palette),
        KeyBinding::new("escape", CloseOverlay, help),
        KeyBinding::new("?", CloseOverlay, help),
        KeyBinding::new(secondary("cmd-f", "ctrl-f"), FocusSearch, window),
        KeyBinding::new(secondary("cmd-k", "ctrl-k"), OpenCommandPalette, window),
        KeyBinding::new(secondary("cmd-q", "ctrl-q"), Quit, None),
    ]);
}
