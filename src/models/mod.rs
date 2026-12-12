//! Domain types shared by the UI, the local store and the sync engine.
//!
//! Nothing in here depends on GPUI, Tokio or SQLite.

pub mod attachment;
pub mod draft;
pub mod mock;

use chrono::{DateTime, Local};

/// Identifier of a message in the local cache: its SQLite row id. The IMAP
/// `UIDVALIDITY`/`UID` pair will be stored next to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MailId(pub i64);

/// The folders of the MVP. Real IMAP mailboxes are mapped onto these via their
/// special-use flags (`\Sent`, `\Archive`, `\Trash`) during sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Folder {
    Inbox,
    Sent,
    Archive,
    Trash,
}

impl Folder {
    pub const ALL: [Folder; 4] = [Folder::Inbox, Folder::Sent, Folder::Archive, Folder::Trash];

    pub fn label(self) -> &'static str {
        match self {
            Folder::Inbox => "Inbox",
            Folder::Sent => "Sent",
            Folder::Archive => "Archive",
            Folder::Trash => "Trash",
        }
    }

    /// Position in [`Folder::ALL`], for per-folder arrays.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Stable name, as stored in the database.
    pub fn key(self) -> &'static str {
        match self {
            Folder::Inbox => "inbox",
            Folder::Sent => "sent",
            Folder::Archive => "archive",
            Folder::Trash => "trash",
        }
    }

    pub fn from_key(key: &str) -> Option<Folder> {
        Folder::ALL.into_iter().find(|folder| folder.key() == key)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderCounts {
    pub total: usize,
    pub unread: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contact {
    pub name: String,
    pub email: String,
}

impl Contact {
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            email: email.into(),
        }
    }

    /// The display name, falling back to the address.
    pub fn display_name(&self) -> &str {
        if self.name.is_empty() {
            &self.email
        } else {
            &self.name
        }
    }

    /// Up to two initials for the avatar.
    pub fn initials(&self) -> String {
        self.display_name()
            .split_whitespace()
            .filter_map(|word| word.chars().next())
            .take(2)
            .flat_map(char::to_uppercase)
            .collect()
    }
}

/// Everything the mail list shows about a message. The body is loaded
/// separately, only for the mails around the selection.
#[derive(Clone, Debug, PartialEq)]
pub struct MailSummary {
    pub id: MailId,
    pub folder: Folder,
    pub from: Contact,
    pub to: Vec<Contact>,
    pub subject: String,
    /// One line of the body, shown in the mail list.
    pub preview: String,
    pub date: DateTime<Local>,
    pub unread: bool,
    pub flagged: bool,
    /// Attachments besides embedded images.
    pub has_attachments: bool,
    /// As a list row: the conversation's mails in this mail's folder, newest
    /// first, this one included. Archiving, deleting and marking read act
    /// on all of them; `unread` and `flagged` above say whether any is.
    pub members: Vec<Member>,
    /// Messages in the whole conversation (all folders but Trash).
    pub thread_size: usize,
    /// Listed in the inbox because a reminder came due without a reply,
    /// though the mail lives elsewhere (Sent): "done" dismisses it.
    pub reminded: bool,
}

/// Mailing-list headers and the DKIM verdict of the user's own server,
/// raw (see `sync::parse`), for newsletters and unsubscribing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ListHeaders {
    pub list_id: Option<String>,
    /// `List-Unsubscribe`: `<https://…>, <mailto:…>`.
    pub unsubscribe: Option<String>,
    /// `List-Unsubscribe-Post`: `List-Unsubscribe=One-Click` (RFC 8058).
    pub unsubscribe_post: Option<String>,
    /// From the topmost `Authentication-Results` (added by the receiving
    /// server): `authserv-id|domain,domain` of the passing DKIM signatures.
    pub dkim: Option<String>,
}

/// A mail of a conversation, as far as the list needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Member {
    pub id: MailId,
    pub unread: bool,
    pub flagged: bool,
}

/// A message to store in the cache; the database assigns its id.
#[derive(Clone, Debug)]
pub struct NewMail {
    pub folder: Folder,
    pub from: Contact,
    pub to: Vec<Contact>,
    pub subject: String,
    /// Plain-text body. HTML mails are converted to text before they get here.
    pub body: String,
    pub date: DateTime<Local>,
    pub unread: bool,
}

/// Collapses a body into a single line of at most `max_chars` characters.
/// Quoted lines (`> ...`) are skipped.
pub fn preview_of(body: &str, max_chars: usize) -> String {
    let mut preview = String::new();
    let mut len = 0;
    let words = body
        .lines()
        .filter(|line| !line.trim_start().starts_with('>'))
        .flat_map(str::split_whitespace);
    for word in words {
        let word_len = word.chars().count();
        let needed = if preview.is_empty() {
            word_len
        } else {
            word_len + 1
        };
        if len + needed > max_chars {
            preview.push('…');
            break;
        }
        if !preview.is_empty() {
            preview.push(' ');
        }
        preview.push_str(word);
        len += needed;
    }
    preview
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_is_single_line_and_truncated() {
        let body = "Hallo zusammen,\n\nanbei die Agenda.\n> zitierter Text\nBis morgen";
        assert_eq!(
            preview_of(body, 100),
            "Hallo zusammen, anbei die Agenda. Bis morgen"
        );
        assert_eq!(preview_of(body, 16), "Hallo zusammen,…");
    }

    #[test]
    fn initials_use_first_two_words() {
        assert_eq!(
            Contact::new("lena hoffmann", "l@example.com").initials(),
            "LH"
        );
        assert_eq!(Contact::new("", "ci@example.com").initials(), "C");
    }
}
