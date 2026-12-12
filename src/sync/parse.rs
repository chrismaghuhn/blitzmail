//! Turns a downloaded message (RFC 5322 + MIME) into what the cache stores:
//! sender, recipients, subject, date, a plain-text body (HTML-only mails are
//! converted with html2text) and the HTML part for the reading pane. Nothing
//! remote is ever loaded.

use std::borrow::Cow;

use chrono::{DateTime, Local, TimeZone};
use mail_parser::{AddressList, MessageParser, PartKind};

use crate::db::SyncedMail;
use crate::models::{Contact, Folder, ListHeaders, NewMail};

/// Parses `raw`, which may be cut off for very large messages (only the
/// beginning is downloaded). `server_date` (INTERNALDATE) stands in for a
/// missing or unreadable Date header.
pub fn parse_message(
    uid: u32,
    raw: &[u8],
    folder: Folder,
    seen: bool,
    server_date: Option<DateTime<Local>>,
) -> SyncedMail {
    let Some(message) = MessageParser::new().parse(raw) else {
        return SyncedMail {
            uid,
            message_id: None,
            reply_to: Vec::new(),
            references: Vec::new(),
            flagged: false,
            attachments: None,
            html: None,
            headers: ListHeaders::default(),
            mail: NewMail {
                folder,
                from: Contact::new("", "unknown sender"),
                to: Vec::new(),
                subject: "(unreadable message)".into(),
                body: String::new(),
                date: server_date.unwrap_or_else(Local::now),
                unread: !seen,
            },
        };
    };

    let from = message
        .from()
        .and_then(|list| contacts(&list).into_iter().next())
        .unwrap_or_else(|| Contact::new("", "unknown sender"));
    let mut to = message.to().map(|list| contacts(&list)).unwrap_or_default();
    to.extend(message.cc().map(|list| contacts(&list)).unwrap_or_default());

    let subject = message
        .subject()
        .map(str::trim)
        .filter(|subject| !subject.is_empty())
        .unwrap_or("(no subject)")
        .to_string();
    let date = message
        .date()
        .and_then(|date| Local.timestamp_opt(date.to_timestamp(), 0).single())
        .or(server_date)
        .unwrap_or_else(Local::now);

    let body = match message.text_body().next() {
        Some(part) if matches!(part.kind(), PartKind::Html) => {
            part.text().map(|html| html_to_text(&html))
        }
        Some(part) => part.text().map(Cow::into_owned),
        None => None,
    };

    // Only a real HTML part: for text-only mail the parser offers the text
    // converted to HTML, which adds nothing.
    let html = message
        .html_body()
        .find(|part| matches!(part.kind(), PartKind::Html))
        .and_then(|part| part.text())
        .map(|html| truncate(html.into_owned(), MAX_HTML))
        .filter(|html| !html.trim().is_empty());

    // The thread a reply continues; some clients only set In-Reply-To.
    let references: Vec<String> = message
        .references()
        .filter(|list| !list.is_empty())
        .or_else(|| message.in_reply_to())
        .map(|list| list.iter().map(str::to_string).collect())
        .unwrap_or_default();

    SyncedMail {
        uid,
        message_id: message.message_id().map(str::to_string),
        reply_to: message
            .reply_to()
            .map(|list| contacts(&list))
            .unwrap_or_default(),
        references,
        // From the server's flags and BODYSTRUCTURE, not the message.
        flagged: false,
        attachments: None,
        html,
        headers: list_headers(&message),
        mail: NewMail {
            folder,
            from,
            to,
            subject,
            body: tidy(body.as_deref().unwrap_or_default()),
            date,
            unread: !seen,
        },
    }
}

fn contacts(list: &AddressList<'_>) -> Vec<Contact> {
    list.mailboxes()
        .filter_map(|mailbox| {
            let email = mailbox.address().unwrap_or_default().trim();
            let name = mailbox.name().unwrap_or_default().trim();
            (!email.is_empty() || !name.is_empty()).then(|| Contact::new(name, email))
        })
        .collect()
}

/// The raw value of a header, unfolded, if present and not empty. The
/// topmost one when there are several: that is the one the receiving server
/// added (anything below may come from the sender).
fn header_text(message: &mail_parser::Message<'_>, name: &str) -> Option<String> {
    let header = message.headers().all(name).next()?;
    let raw = String::from_utf8_lossy(header.raw_value());
    let unfolded = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    (!unfolded.is_empty()).then_some(unfolded)
}

/// The list headers of a header block (or a whole message).
pub fn headers_of(raw: &[u8]) -> ListHeaders {
    MessageParser::new()
        .parse(raw)
        .map(|message| list_headers(&message))
        .unwrap_or_default()
}

fn list_headers(message: &mail_parser::Message<'_>) -> ListHeaders {
    ListHeaders {
        list_id: header_text(message, "List-Id"),
        unsubscribe: header_text(message, "List-Unsubscribe"),
        unsubscribe_post: header_text(message, "List-Unsubscribe-Post"),
        dkim: header_text(message, "Authentication-Results").and_then(|value| dkim_passes(&value)),
    }
}

/// `authserv-id|domain,domain` for the DKIM signatures an
/// Authentication-Results header reports as passing, e.g. from
/// `mx.google.com; dkim=pass header.i=@example.com header.s=s1; spf=pass …`.
pub fn dkim_passes(value: &str) -> Option<String> {
    let mut parts = value.split(';');
    let authserv = parts
        .next()?
        .split_whitespace()
        .next()?
        .to_ascii_lowercase();
    let mut domains: Vec<String> = Vec::new();
    for result in parts {
        let mut tokens = result.split_whitespace();
        if tokens.next().map(str::to_ascii_lowercase).as_deref() != Some("dkim=pass") {
            continue;
        }
        for token in tokens {
            let lower = token.to_ascii_lowercase();
            let domain = lower
                .strip_prefix("header.d=")
                .or_else(|| lower.strip_prefix("header.i="))
                .map(|value| value.rsplit('@').next().unwrap_or(value))
                .map(|value| value.trim_matches(|c: char| c == '"' || c == '(' || c == ')'));
            if let Some(domain) = domain.filter(|domain| !domain.is_empty())
                && !domains.iter().any(|known| known == domain)
            {
                domains.push(domain.to_string());
            }
        }
    }
    (!domains.is_empty()).then(|| format!("{authserv}|{}", domains.join(",")))
}

/// HTML kept per mail at most; the renderer cuts there anyway.
const MAX_HTML: usize = 2 * 1024 * 1024;

fn truncate(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

fn html_to_text(html: &str) -> String {
    // A huge width: the reading pane wraps lines itself.
    html2text::from_read(html.as_bytes(), 10_000).unwrap_or_else(|_| html.to_string())
}

/// Unix line endings, no trailing spaces, at most one blank line in a row.
fn tidy(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut blank_lines = 0;
    for line in body.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank_lines += 1;
            if blank_lines > 1 {
                continue;
            }
        } else {
            blank_lines = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> SyncedMail {
        parse_message(42, raw.as_bytes(), Folder::Inbox, false, None)
    }

    #[test]
    fn list_headers_and_dkim_verdicts_are_kept() {
        let mail = parse(
            "Authentication-Results: mx.google.com;\r\n dkim=pass header.i=@news.example.com header.s=s1;\r\n \
             dkim=fail header.d=evil.example; spf=pass smtp.mailfrom=bounce@news.example.com\r\n\
             Authentication-Results: fake.example; dkim=pass header.d=bank.example\r\n\
             From: News <news@news.example.com>\r\nSubject: Neu\r\n\
             List-Id: Neuigkeiten <news.example.com>\r\n\
             List-Unsubscribe: <https://news.example.com/u?id=1>,\r\n <mailto:off@news.example.com?subject=off>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\nHallo\r\n",
        );
        assert_eq!(
            mail.headers.list_id.as_deref(),
            Some("Neuigkeiten <news.example.com>")
        );
        assert_eq!(
            mail.headers.unsubscribe.as_deref(),
            Some("<https://news.example.com/u?id=1>, <mailto:off@news.example.com?subject=off>")
        );
        assert_eq!(
            mail.headers.unsubscribe_post.as_deref(),
            Some("List-Unsubscribe=One-Click")
        );
        // Only the topmost header, only passing signatures.
        assert_eq!(
            mail.headers.dkim.as_deref(),
            Some("mx.google.com|news.example.com")
        );
        assert_eq!(dkim_passes("x; dkim=none"), None);
    }

    #[test]
    fn html_parts_are_kept_text_only_mail_has_none() {
        let alternative = parse(
            "From: a@example.com\r\nSubject: Newsletter\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/alternative; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHallo Text\r\n\
             --b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hallo <b>HTML</b></p>\r\n\
             --b--\r\n",
        );
        assert_eq!(alternative.mail.body, "Hallo Text");
        assert_eq!(
            alternative.html.as_deref().map(str::trim),
            Some("<p>Hallo <b>HTML</b></p>")
        );

        let text_only = parse("From: a@example.com\r\nSubject: x\r\n\r\nNur Text\r\n");
        assert_eq!(text_only.html, None);

        let html_only = parse(
            "From: a@example.com\r\nSubject: x\r\nContent-Type: text/html\r\n\r\n\
             <p>Nur <i>HTML</i></p>\r\n",
        );
        assert_eq!(html_only.mail.body, "Nur HTML");
        assert!(html_only.html.is_some());
    }

    #[test]
    fn reads_headers_with_encoded_words_and_quoted_printable() {
        let mail = parse(
            "From: =?UTF-8?Q?J=C3=B6rg_M=C3=BCller?= <joerg@example.com>\r\n\
             To: Max <max@example.com>, anna@example.com\r\n\
             Cc: \"Team\" <team@example.com>\r\n\
             Subject: =?UTF-8?B?R3LDvMOfZSBhdXMgTcO8bmNoZW4=?=\r\n\
             Date: Fri, 11 Dec 2026 10:30:00 +0100\r\n\
             Message-ID: <abc@example.com>\r\n\
             Reply-To: Kundenservice <service@example.com>\r\n\
             References: <root@example.com>\r\n <parent@example.com>\r\n\
             In-Reply-To: <parent@example.com>\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: quoted-printable\r\n\
             \r\n\
             Sch=C3=B6ne Gr=C3=BC=C3=9Fe   \r\n\r\n\r\n\r\naus M=C3=BCnchen\r\n",
        );
        assert_eq!(mail.uid, 42);
        assert_eq!(mail.message_id.as_deref(), Some("abc@example.com"));
        assert_eq!(
            mail.reply_to,
            [Contact::new("Kundenservice", "service@example.com")]
        );
        assert_eq!(mail.references, ["root@example.com", "parent@example.com"]);
        let mail = mail.mail;
        assert_eq!(mail.from, Contact::new("Jörg Müller", "joerg@example.com"));
        assert_eq!(
            mail.to,
            [
                Contact::new("Max", "max@example.com"),
                Contact::new("", "anna@example.com"),
                Contact::new("Team", "team@example.com"),
            ]
        );
        assert_eq!(mail.subject, "Grüße aus München");
        assert_eq!(mail.body, "Schöne Grüße\n\naus München");
        assert_eq!(mail.date.timestamp(), 1_796_981_400);
        assert!(mail.unread);
    }

    #[test]
    fn prefers_the_text_part_of_alternatives() {
        let mail = parse(
            "From: a@example.com\r\nSubject: Hi\r\nMIME-Version: 1.0\r\n\
             Content-Type: multipart/alternative; boundary=\"b\"\r\n\r\n\
             --b\r\nContent-Type: text/plain\r\n\r\nPlain version\r\n\
             --b\r\nContent-Type: text/html\r\n\r\n<p>HTML <b>version</b></p>\r\n\
             --b--\r\n",
        );
        assert_eq!(mail.mail.body, "Plain version");
    }

    #[test]
    fn converts_html_only_mail_to_text() {
        let mail = parse(
            "From: shop@example.com\r\nSubject: Order\r\n\
             Content-Type: text/html; charset=utf-8\r\n\r\n\
             <html><head><style>p { color: red }</style></head><body>\
             <p>Hello <b>Max</b>,</p><ul><li>Book</li><li>Pen</li></ul>\
             <img src=\"https://tracker.example.com/pixel.gif\"></body></html>\r\n",
        );
        let body = mail.mail.body;
        assert!(
            body.contains("Hello **Max**,") || body.contains("Hello Max,"),
            "{body}"
        );
        assert!(body.contains("Book") && body.contains("Pen"), "{body}");
        assert!(
            !body.contains("<p>") && !body.contains("color: red"),
            "{body}"
        );
    }

    #[test]
    fn fills_in_missing_headers() {
        let server_date = Local.timestamp_opt(1_700_000_000, 0).unwrap();
        let mail = parse_message(
            7,
            b"\r\nJust a body\r\n",
            Folder::Sent,
            true,
            Some(server_date),
        );
        assert_eq!(mail.mail.from, Contact::new("", "unknown sender"));
        assert_eq!(mail.mail.subject, "(no subject)");
        assert_eq!(mail.mail.date, server_date);
        assert_eq!(mail.mail.folder, Folder::Sent);
        assert!(!mail.mail.unread);
        assert_eq!(mail.message_id, None);
        assert!(mail.reply_to.is_empty() && mail.references.is_empty());
    }

    #[test]
    fn in_reply_to_stands_in_for_missing_references() {
        let mail = parse(
            "From: a@example.com\r\nSubject: Re: Hi\r\n\
             In-Reply-To: <parent@example.com>\r\n\r\nYes\r\n",
        );
        assert_eq!(mail.references, ["parent@example.com"]);
    }

    #[test]
    fn survives_garbage_and_truncation() {
        let mail = parse_message(1, &[0xff, 0xfe, 0x00, 0x13], Folder::Inbox, false, None);
        assert!(!mail.mail.subject.is_empty());

        // A message cut off in the middle of its second part still yields the first.
        let truncated = "From: a@example.com\r\nSubject: Big\r\n\
             Content-Type: multipart/mixed; boundary=\"x\"\r\n\r\n\
             --x\r\nContent-Type: text/plain\r\n\r\nSee attachment\r\n\
             --x\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nJVBERi0xLjQK";
        assert_eq!(parse(truncated).mail.body, "See attachment");
    }
}
