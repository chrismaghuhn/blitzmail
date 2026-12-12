//! Which server mailbox backs which folder: special-use attributes (RFC 6154)
//! first, common names second.

use async_imap::types::{Name, NameAttribute};

use crate::models::Folder;

/// A special use a server announces for a mailbox.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialUse {
    Sent,
    Archive,
    /// All messages (Gmail's "All Mail"): the archive if there is no real one.
    All,
    Trash,
}

/// One mailbox from a LIST response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    pub delimiter: Option<String>,
    pub special_use: Option<SpecialUse>,
    pub selectable: bool,
}

impl Listed {
    pub fn from_name(name: &Name) -> Self {
        let attributes = name.attributes();
        let special_use = attributes.iter().find_map(|attribute| match attribute {
            NameAttribute::Sent => Some(SpecialUse::Sent),
            NameAttribute::Archive => Some(SpecialUse::Archive),
            NameAttribute::All => Some(SpecialUse::All),
            NameAttribute::Trash => Some(SpecialUse::Trash),
            _ => None,
        });
        Self {
            name: name.name().to_string(),
            delimiter: name.delimiter().map(str::to_string),
            special_use,
            selectable: !attributes.contains(&NameAttribute::NoSelect),
        }
    }

    /// The last part of a hierarchical name: "Sent" for "INBOX.Sent".
    fn leaf(&self) -> String {
        let leaf = match &self.delimiter {
            Some(delimiter) if !delimiter.is_empty() => self
                .name
                .rsplit(delimiter.as_str())
                .next()
                .unwrap_or(&self.name),
            _ => &self.name,
        };
        leaf.to_lowercase()
    }
}

const SENT_NAMES: &[&str] = &[
    "sent",
    "sent items",
    "sent messages",
    "sent mail",
    "gesendet",
    "gesendete objekte",
    "gesendete elemente",
];
const ARCHIVE_NAMES: &[&str] = &["archive", "archives", "archiv"];
const TRASH_NAMES: &[&str] = &[
    "trash",
    "deleted items",
    "deleted messages",
    "bin",
    "papierkorb",
];

/// The server mailbox behind each folder, if the server has one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mailboxes {
    names: [Option<String>; Folder::ALL.len()],
    /// The archive is a mailbox of all mail (Gmail's "All Mail"), which
    /// holds what other folders show, too.
    archive_is_all_mail: bool,
}

impl Mailboxes {
    pub fn get(&self, folder: Folder) -> Option<&str> {
        self.names[folder.index()].as_deref()
    }

    pub fn set(&mut self, folder: Folder, name: String) {
        self.names[folder.index()] = Some(name);
        if folder == Folder::Archive {
            self.archive_is_all_mail = false;
        }
    }

    pub fn archive_is_all_mail(&self) -> bool {
        self.archive_is_all_mail
    }

    /// Picks the mailboxes from a LIST response.
    pub fn from_list(listed: &[Listed]) -> Self {
        let selectable: Vec<&Listed> = listed.iter().filter(|mailbox| mailbox.selectable).collect();
        let by_use = |special_use: SpecialUse| {
            selectable
                .iter()
                .find(|mailbox| mailbox.special_use == Some(special_use))
                .map(|mailbox| mailbox.name.clone())
        };
        let by_name = |names: &[&str]| {
            selectable
                .iter()
                .find(|mailbox| names.contains(&mailbox.leaf().as_str()))
                .map(|mailbox| mailbox.name.clone())
        };

        let mut mailboxes = Mailboxes::default();
        // INBOX is the one name IMAP fixes, in any case.
        if let Some(inbox) = selectable
            .iter()
            .find(|mailbox| mailbox.name.eq_ignore_ascii_case("INBOX"))
        {
            mailboxes.set(Folder::Inbox, inbox.name.clone());
        }
        let sent = by_use(SpecialUse::Sent).or_else(|| by_name(SENT_NAMES));
        let real_archive = by_use(SpecialUse::Archive).or_else(|| by_name(ARCHIVE_NAMES));
        let all_mail = by_use(SpecialUse::All);
        let archive_is_all_mail = real_archive.is_none() && all_mail.is_some();
        let archive = real_archive.or(all_mail);
        let trash = by_use(SpecialUse::Trash).or_else(|| by_name(TRASH_NAMES));
        for (folder, name) in [
            (Folder::Sent, sent),
            (Folder::Archive, archive),
            (Folder::Trash, trash),
        ] {
            if let Some(name) = name {
                mailboxes.set(folder, name);
            }
        }
        mailboxes.archive_is_all_mail = archive_is_all_mail;
        mailboxes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(name: &str, special_use: Option<SpecialUse>) -> Listed {
        Listed {
            name: name.into(),
            delimiter: Some("/".into()),
            special_use,
            selectable: true,
        }
    }

    #[test]
    fn special_use_wins_over_names() {
        let mailboxes = Mailboxes::from_list(&[
            listed("INBOX", None),
            listed("Sent", None),
            listed("Postausgang", Some(SpecialUse::Sent)),
            listed("Archive", Some(SpecialUse::Archive)),
            listed("Trash", Some(SpecialUse::Trash)),
        ]);
        assert_eq!(mailboxes.get(Folder::Inbox), Some("INBOX"));
        assert_eq!(mailboxes.get(Folder::Sent), Some("Postausgang"));
        assert_eq!(mailboxes.get(Folder::Archive), Some("Archive"));
        assert_eq!(mailboxes.get(Folder::Trash), Some("Trash"));
        assert!(!mailboxes.archive_is_all_mail());
    }

    #[test]
    fn falls_back_to_common_names_under_inbox() {
        let mailboxes = Mailboxes::from_list(&[
            Listed {
                delimiter: Some(".".into()),
                ..listed("INBOX", None)
            },
            Listed {
                delimiter: Some(".".into()),
                ..listed("INBOX.Gesendet", None)
            },
            Listed {
                delimiter: Some(".".into()),
                ..listed("INBOX.Papierkorb", None)
            },
        ]);
        assert_eq!(mailboxes.get(Folder::Sent), Some("INBOX.Gesendet"));
        assert_eq!(mailboxes.get(Folder::Trash), Some("INBOX.Papierkorb"));
        assert_eq!(
            mailboxes.get(Folder::Archive),
            None,
            "nothing to archive into yet"
        );
    }

    #[test]
    fn uses_all_mail_as_archive_like_gmail() {
        let mailboxes = Mailboxes::from_list(&[
            listed("INBOX", None),
            Listed {
                selectable: false,
                ..listed("[Gmail]", None)
            },
            listed("[Gmail]/All Mail", Some(SpecialUse::All)),
            listed("[Gmail]/Sent Mail", Some(SpecialUse::Sent)),
            listed("[Gmail]/Bin", Some(SpecialUse::Trash)),
        ]);
        assert_eq!(mailboxes.get(Folder::Archive), Some("[Gmail]/All Mail"));
        assert_eq!(mailboxes.get(Folder::Sent), Some("[Gmail]/Sent Mail"));
        assert_eq!(mailboxes.get(Folder::Trash), Some("[Gmail]/Bin"));
        assert!(mailboxes.archive_is_all_mail());

        // A Gmail label named "Archive" is a real archive.
        let with_label = Mailboxes::from_list(&[
            listed("INBOX", None),
            listed("Archive", None),
            listed("[Gmail]/All Mail", Some(SpecialUse::All)),
        ]);
        assert_eq!(with_label.get(Folder::Archive), Some("Archive"));
        assert!(!with_label.archive_is_all_mail());
    }
}
