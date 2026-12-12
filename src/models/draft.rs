//! Mail being written: new messages, replies and forwards, before they are
//! parsed and sent.

use std::path::PathBuf;

use chrono::{DateTime, Local};

use super::Contact;
use super::attachment::{Attachment, AttachmentId};

/// How many earlier Message-IDs a reply carries in References.
const MAX_REFERENCES: usize = 20;

/// What a reply or forward needs to know about the original message.
#[derive(Clone, Debug, PartialEq)]
pub struct Original {
    pub from: Contact,
    /// Where replies should go instead of the sender (Reply-To), if anywhere.
    pub reply_to: Vec<Contact>,
    /// To and Cc.
    pub recipients: Vec<Contact>,
    pub subject: String,
    pub date: DateTime<Local>,
    pub body: String,
    /// Without angle brackets, like all Message-IDs here.
    pub message_id: Option<String>,
    /// The thread before the original (its References).
    pub references: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DraftKind {
    New,
    Reply,
    ReplyAll,
    Forward,
}

impl DraftKind {
    pub fn title(self) -> &'static str {
        match self {
            DraftKind::New => "New message",
            DraftKind::Reply => "Reply",
            DraftKind::ReplyAll => "Reply all",
            DraftKind::Forward => "Forward",
        }
    }
}

/// A file going out with a draft.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DraftAttachment {
    /// A file from disk, read when sending.
    File {
        path: PathBuf,
        name: String,
        size: u64,
    },
    /// An attachment of the mail being forwarded, fetched when sending.
    Forwarded {
        id: AttachmentId,
        name: String,
        size: u64,
    },
}

impl DraftAttachment {
    pub fn name(&self) -> &str {
        match self {
            DraftAttachment::File { name, .. } | DraftAttachment::Forwarded { name, .. } => name,
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            DraftAttachment::File { size, .. } | DraftAttachment::Forwarded { size, .. } => *size,
        }
    }
}

/// A message being written. Recipients stay as typed (`Name <a@b.c>, d@e.f`)
/// until it is sent.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Draft {
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body: String,
    /// Threading headers of a reply.
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<DraftAttachment>,
}

impl Draft {
    /// A reply to the sender (`all == false`) or to everyone on the original.
    /// `me` is the account's address: it never gets a copy of its own reply.
    pub fn reply(original: &Original, me: &str, all: bool) -> Draft {
        let is_me = |contact: &Contact| contact.email.eq_ignore_ascii_case(me);
        let to: Vec<Contact> = if !original.reply_to.is_empty() {
            original.reply_to.clone()
        } else if is_me(&original.from) {
            // A reply to one's own message goes to its recipients.
            original.recipients.clone()
        } else {
            vec![original.from.clone()]
        };
        let cc: Vec<Contact> = if all {
            let mut cc: Vec<Contact> = Vec::new();
            for contact in &original.recipients {
                let known = |other: &Contact| other.email.eq_ignore_ascii_case(&contact.email);
                if !is_me(contact) && !to.iter().any(known) && !cc.iter().any(known) {
                    cc.push(contact.clone());
                }
            }
            cc
        } else {
            Vec::new()
        };

        let mut references = original.references.clone();
        if let Some(id) = &original.message_id {
            references.retain(|reference| reference != id);
            references.push(id.clone());
        }
        let skip = references.len().saturating_sub(MAX_REFERENCES);
        references.drain(..skip);

        Draft {
            to: format_contacts(&to),
            cc: format_contacts(&cc),
            subject: reply_subject(&original.subject),
            body: format!(
                "\n\nOn {}, {} wrote:\n{}",
                format_date(original.date),
                format_contact(&original.from),
                quote(&original.body)
            ),
            in_reply_to: original.message_id.clone(),
            references,
            attachments: Vec::new(),
        }
    }

    /// A forward, with the original's attachments (embedded images aside).
    pub fn forward(original: &Original, attachments: &[Attachment]) -> Draft {
        let mut header = format!(
            "\n\n---------- Forwarded message ----------\nFrom: {}\nDate: {}\nSubject: {}\n",
            format_contact(&original.from),
            format_date(original.date),
            original.subject
        );
        if !original.recipients.is_empty() {
            header.push_str(&format!("To: {}\n", format_contacts(&original.recipients)));
        }
        Draft {
            subject: forward_subject(&original.subject),
            body: format!("{header}\n{}", original.body),
            attachments: attachments
                .iter()
                .filter(|attachment| !attachment.embedded)
                .map(|attachment| DraftAttachment::Forwarded {
                    id: attachment.id,
                    name: attachment.name.clone(),
                    size: attachment.file_size(),
                })
                .collect(),
            ..Draft::default()
        }
    }
}

/// "Re: " in front, unless the subject already says it's a reply (also in
/// German: Outlook writes "AW:").
pub fn reply_subject(subject: &str) -> String {
    if has_prefix(subject, &["re:", "aw:"]) {
        subject.to_string()
    } else {
        format!("Re: {subject}")
    }
}

/// "Fwd: " in front, unless the subject already says it's forwarded.
pub fn forward_subject(subject: &str) -> String {
    if has_prefix(subject, &["fwd:", "fw:", "wg:"]) {
        subject.to_string()
    } else {
        format!("Fwd: {subject}")
    }
}

/// The subject without reply and forward prefixes ("Re: AW: Fwd: x" → "x").
pub fn base_subject(subject: &str) -> &str {
    let mut rest = subject.trim();
    loop {
        let lower = rest.get(..4).unwrap_or(rest).to_ascii_lowercase();
        let cut = ["re:", "aw:", "fw:", "wg:"]
            .iter()
            .find(|prefix| lower.starts_with(**prefix))
            .map(|prefix| prefix.len())
            .or_else(|| lower.starts_with("fwd:").then_some(4));
        match cut {
            Some(cut) => rest = rest[cut..].trim_start(),
            None => return rest,
        }
    }
}

fn has_prefix(subject: &str, prefixes: &[&str]) -> bool {
    let subject = subject.trim_start();
    prefixes.iter().any(|prefix| {
        subject
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    })
}

/// `> ` before every line; quotes inside quotes stay compact (`>> `).
fn quote(body: &str) -> String {
    body.lines()
        .map(|line| {
            if line.is_empty() {
                ">".to_string()
            } else if line.starts_with('>') {
                format!(">{line}")
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_date(date: DateTime<Local>) -> String {
    date.format("%a, %-d %b %Y at %H:%M").to_string()
}

/// A recipient as one would type it: `Name <address>`, the name quoted if it
/// contains characters with a meaning in address lists.
pub fn format_contact(contact: &Contact) -> String {
    let name = contact.name.trim();
    if name.is_empty() || name == contact.email {
        return contact.email.clone();
    }
    if name.contains([',', ';', '"', '<', '>', '@', '(', ')', ':', '\\', '[', ']']) {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\" <{}>", contact.email)
    } else {
        format!("{name} <{}>", contact.email)
    }
}

pub fn format_contacts(contacts: &[Contact]) -> String {
    contacts
        .iter()
        .map(format_contact)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    const ME: &str = "me@example.com";

    fn original() -> Original {
        Original {
            from: Contact::new("Erika Musterfrau", "erika@example.org"),
            reply_to: Vec::new(),
            recipients: vec![
                Contact::new("Me", "ME@example.com"),
                Contact::new("Doe, John", "john@example.net"),
                Contact::new("", "team@example.org"),
            ],
            subject: "Quarterly report".into(),
            date: Local.with_ymd_and_hms(2026, 12, 7, 14, 3, 0).unwrap(),
            body: "Hi,\n\nnumbers attached.\n> earlier quote".into(),
            message_id: Some("abc@example.org".into()),
            references: vec!["root@example.org".into()],
        }
    }

    #[test]
    fn replies_go_to_the_sender_and_quote_the_original() {
        let draft = Draft::reply(&original(), ME, false);
        assert_eq!(draft.to, "Erika Musterfrau <erika@example.org>");
        assert_eq!(draft.cc, "");
        assert_eq!(draft.subject, "Re: Quarterly report");
        assert_eq!(
            draft.body,
            "\n\nOn Mon, 7 Dec 2026 at 14:03, Erika Musterfrau <erika@example.org> wrote:\n\
             > Hi,\n>\n> numbers attached.\n>> earlier quote"
        );
        assert_eq!(draft.in_reply_to.as_deref(), Some("abc@example.org"));
        assert_eq!(draft.references, ["root@example.org", "abc@example.org"]);
    }

    #[test]
    fn reply_all_copies_everyone_but_me() {
        let draft = Draft::reply(&original(), ME, true);
        assert_eq!(draft.to, "Erika Musterfrau <erika@example.org>");
        assert_eq!(
            draft.cc,
            "\"Doe, John\" <john@example.net>, team@example.org"
        );
    }

    #[test]
    fn reply_to_and_own_messages_change_the_recipient() {
        let mut mail = original();
        mail.reply_to = vec![Contact::new("", "list@example.org")];
        assert_eq!(Draft::reply(&mail, ME, false).to, "list@example.org");

        let mut own = original();
        own.from = Contact::new("Me", ME);
        own.recipients = vec![Contact::new("", "erika@example.org")];
        assert_eq!(Draft::reply(&own, ME, false).to, "erika@example.org");
    }

    #[test]
    fn subjects_get_one_prefix() {
        assert_eq!(reply_subject("Re: Lunch"), "Re: Lunch");
        assert_eq!(reply_subject("AW: Angebot"), "AW: Angebot");
        assert_eq!(reply_subject("Ready?"), "Re: Ready?");
        assert_eq!(forward_subject("WG: Rechnung"), "WG: Rechnung");
        assert_eq!(forward_subject("Re: Lunch"), "Fwd: Re: Lunch");
    }

    #[test]
    fn forwards_carry_the_original() {
        let pdf = Attachment {
            id: AttachmentId(7),
            mail: crate::models::MailId(1),
            section: Some("2".into()),
            name: "Rechnung.pdf".into(),
            content_type: "application/pdf".into(),
            size: 4000,
            encoding: "base64".into(),
            content_id: None,
            embedded: false,
        };
        let logo = Attachment {
            id: AttachmentId(8),
            embedded: true,
            ..pdf.clone()
        };
        let draft = Draft::forward(&original(), &[pdf, logo]);
        assert_eq!(
            draft.attachments,
            [DraftAttachment::Forwarded {
                id: AttachmentId(7),
                name: "Rechnung.pdf".into(),
                size: 3000
            }]
        );
        assert_eq!(draft.to, "");
        assert_eq!(draft.subject, "Fwd: Quarterly report");
        assert!(
            draft
                .body
                .contains("From: Erika Musterfrau <erika@example.org>\n")
        );
        assert!(
            draft
                .body
                .ends_with("\n\nHi,\n\nnumbers attached.\n> earlier quote")
        );
        assert_eq!(draft.in_reply_to, None);
    }

    #[test]
    fn references_stay_bounded() {
        let mut mail = original();
        mail.references = (0..30).map(|n| format!("{n}@example.org")).collect();
        let references = Draft::reply(&mail, ME, false).references;
        assert_eq!(references.len(), MAX_REFERENCES);
        assert_eq!(references.last().unwrap(), "abc@example.org");
    }
}
