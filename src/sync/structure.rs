//! What a mail carries besides its text, read from the server's
//! BODYSTRUCTURE: names, types, sizes and part numbers of its attachments.
//! The text itself (`text/plain`, `text/html` without a file name) is not an
//! attachment; parts the HTML shows by Content-ID are marked embedded.

use std::borrow::Cow;

use async_imap::imap_proto::{BodyContentCommon, BodyStructure, ContentEncoding};
use mail_parser::MessageParser;

use crate::models::attachment::NewAttachment;

/// The attachments described by `structure`, in part order.
pub fn attachments(structure: &BodyStructure<'_>) -> Vec<NewAttachment> {
    let mut found = Vec::new();
    match structure {
        BodyStructure::Multipart { bodies, .. } => children(bodies, &[], &mut found),
        // A message that is a single part has that part as number 1.
        single => part(single, "1".into(), &mut found),
    }
    found
}

fn children(bodies: &[BodyStructure<'_>], parent: &[u32], found: &mut Vec<NewAttachment>) {
    for (ix, body) in bodies.iter().enumerate() {
        let mut path = parent.to_vec();
        path.push(ix as u32 + 1);
        match body {
            BodyStructure::Multipart { bodies, .. } => children(bodies, &path, found),
            single => {
                let section = path
                    .iter()
                    .map(u32::to_string)
                    .collect::<Vec<_>>()
                    .join(".");
                part(single, section, found);
            }
        }
    }
}

fn part(structure: &BodyStructure<'_>, section: String, found: &mut Vec<NewAttachment>) {
    let (common, single, subject) = match structure {
        BodyStructure::Basic { common, other, .. } | BodyStructure::Text { common, other, .. } => {
            (common, other, None)
        }
        BodyStructure::Message {
            common,
            other,
            envelope,
            ..
        } => (common, other, envelope.subject.as_deref()),
        BodyStructure::Multipart { .. } => return,
    };
    let content_type = format!("{}/{}", common.ty.ty, common.ty.subtype).to_lowercase();
    let disposition = common
        .disposition
        .as_ref()
        .map(|disposition| disposition.ty.to_lowercase());
    let attached = disposition.as_deref() == Some("attachment");
    let file_name = file_name(common);
    let text = matches!(content_type.as_str(), "text/plain" | "text/html");
    if text && !attached && file_name.is_none() {
        return;
    }
    let content_id = single
        .id
        .as_deref()
        .map(|id| {
            id.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        })
        .filter(|id| !id.is_empty());
    let name = file_name.unwrap_or_else(|| match subject {
        Some(subject) if content_type == "message/rfc822" => {
            format!("{}.eml", decode_words(&String::from_utf8_lossy(subject)))
        }
        _ => format!("attachment{}", extension_for(&content_type)),
    });
    found.push(NewAttachment {
        section: Some(section),
        name,
        embedded: content_id.is_some() && !attached,
        content_id,
        size: u64::from(single.octets),
        encoding: encoding(&single.transfer_encoding),
        content_type,
    });
}

fn encoding(encoding: &ContentEncoding<'_>) -> String {
    match encoding {
        ContentEncoding::SevenBit => "7bit".into(),
        ContentEncoding::EightBit => "8bit".into(),
        ContentEncoding::Binary => "binary".into(),
        ContentEncoding::Base64 => "base64".into(),
        ContentEncoding::QuotedPrintable => "quoted-printable".into(),
        ContentEncoding::Other(other) => other.to_lowercase(),
    }
}

/// The file name from the disposition (`filename`) or the type (`name`).
fn file_name(common: &BodyContentCommon<'_>) -> Option<String> {
    let disposition = common
        .disposition
        .as_ref()
        .and_then(|disposition| disposition.params.as_ref());
    param(disposition, "filename")
        .or_else(|| param(common.ty.params.as_ref(), "name"))
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
}

type Params<'a> = Vec<(Cow<'a, str>, Cow<'a, str>)>;

/// A parameter's value, in any of the ways mail encodes them: RFC 2231
/// (`filename*=UTF-8''…`, maybe in numbered pieces) or plain, maybe with RFC
/// 2047 encoded words (`=?UTF-8?Q?…?=`).
fn param(params: Option<&Params<'_>>, key: &str) -> Option<String> {
    let params = params?;
    let mut pieces: Vec<(u32, bool, &str)> = Vec::new();
    for (name, value) in params {
        let name = name.to_lowercase();
        let Some(rest) = name
            .strip_prefix(key)
            .and_then(|rest| rest.strip_prefix('*'))
        else {
            continue;
        };
        if rest.is_empty() {
            pieces.push((0, true, value));
        } else if let Ok(index) = rest.trim_end_matches('*').parse() {
            pieces.push((index, rest.ends_with('*'), value));
        }
    }
    if !pieces.is_empty() {
        pieces.sort_by_key(|(index, ..)| *index);
        let (mut bytes, mut charset) = (Vec::new(), String::from("utf-8"));
        for (ix, (_, encoded, value)) in pieces.into_iter().enumerate() {
            if !encoded {
                bytes.extend(value.as_bytes());
                continue;
            }
            let mut value = value;
            // charset'language'value, in the first piece only.
            if ix == 0
                && let Some((set, rest)) = value.split_once('\'')
                && let Some((_language, rest)) = rest.split_once('\'')
            {
                charset = set.to_lowercase();
                value = rest;
            }
            bytes.extend(percent_decode(value));
        }
        return Some(match charset.as_str() {
            "iso-8859-1" | "latin1" | "windows-1252" => {
                bytes.iter().map(|&b| char::from(b)).collect()
            }
            _ => String::from_utf8_lossy(&bytes).into_owned(),
        });
    }
    let (_, value) = params
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(key))?;
    Some(decode_words(value))
}

fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut ix = 0;
    while ix < bytes.len() {
        if bytes[ix] == b'%'
            && let Some(hex) = text.get(ix + 1..ix + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            ix += 3;
            continue;
        }
        out.push(bytes[ix]);
        ix += 1;
    }
    out
}

/// Decodes RFC 2047 encoded words, as in `=?UTF-8?Q?Gr=C3=BC=C3=9Fe.pdf?=`.
fn decode_words(text: &str) -> String {
    if !text.contains("=?") {
        return text.to_string();
    }
    let header = format!("Subject: {text}\r\n\r\n");
    MessageParser::new()
        .parse(header.as_bytes())
        .and_then(|message| message.subject().map(str::to_string))
        .unwrap_or_else(|| text.to_string())
}

fn extension_for(content_type: &str) -> &'static str {
    match content_type {
        "application/pdf" => ".pdf",
        "image/png" => ".png",
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/gif" => ".gif",
        "text/calendar" => ".ics",
        "text/plain" => ".txt",
        "text/html" => ".html",
        "message/rfc822" => ".eml",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use async_imap::imap_proto::{AttributeValue, Response};

    use super::*;

    /// The attachments of a BODYSTRUCTURE as a server would send it.
    fn of(structure: &str) -> Vec<NewAttachment> {
        let line = format!("* 1 FETCH (UID 1 BODYSTRUCTURE {structure})\r\n");
        let (_, response) = Response::parse(line.as_bytes()).expect("a valid FETCH response");
        let Response::Fetch(_, attributes) = response else {
            panic!("not a FETCH response");
        };
        attributes
            .iter()
            .find_map(|attribute| match attribute {
                AttributeValue::BodyStructure(structure) => Some(attachments(structure)),
                _ => None,
            })
            .expect("a BODYSTRUCTURE")
    }

    fn names(found: &[NewAttachment]) -> Vec<(&str, &str)> {
        found
            .iter()
            .map(|a| (a.section.as_deref().unwrap(), a.name.as_str()))
            .collect()
    }

    #[test]
    fn a_pdf_next_to_text_and_html() {
        let found = of(
            r#"((("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 25 1 NIL NIL NIL)("TEXT" "HTML" ("CHARSET" "UTF-8") NIL NIL "QUOTED-PRINTABLE" 40 1 NIL NIL NIL) "ALTERNATIVE" ("BOUNDARY" "b1") NIL NIL)("APPLICATION" "PDF" ("NAME" "Rechnung.pdf") NIL NIL "BASE64" 4000 NIL ("ATTACHMENT" ("FILENAME" "Rechnung.pdf")) NIL) "MIXED" ("BOUNDARY" "b0") NIL NIL)"#,
        );
        assert_eq!(
            found,
            [NewAttachment {
                section: Some("2".into()),
                name: "Rechnung.pdf".into(),
                content_type: "application/pdf".into(),
                size: 4000,
                encoding: "base64".into(),
                content_id: None,
                embedded: false,
            }]
        );
    }

    #[test]
    fn images_the_html_shows_are_embedded() {
        let found = of(
            r#"(("TEXT" "HTML" ("CHARSET" "UTF-8") NIL NIL "QUOTED-PRINTABLE" 1200 30 NIL NIL NIL)("IMAGE" "PNG" ("NAME" "logo.png") "<logo@example.com>" NIL "BASE64" 800 NIL ("INLINE" ("FILENAME" "logo.png")) NIL) "RELATED" ("BOUNDARY" "r") NIL NIL)"#,
        );
        assert_eq!(names(&found), [("2", "logo.png")]);
        assert!(found[0].embedded);
        assert_eq!(found[0].content_id.as_deref(), Some("logo@example.com"));
    }

    #[test]
    fn a_message_that_is_a_single_file() {
        let found = of(
            r#"("APPLICATION" "PDF" ("NAME" "scan.pdf") NIL NIL "BASE64" 9000 NIL ("ATTACHMENT" ("FILENAME" "scan.pdf")) NIL)"#,
        );
        assert_eq!(names(&found), [("1", "scan.pdf")]);
        assert!(
            of(r#"("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 25 1 NIL NIL NIL)"#)
                .is_empty()
        );
    }

    #[test]
    fn encoded_names_are_decoded() {
        let found = of(
            r#"(("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 25 1 NIL NIL NIL)("APPLICATION" "PDF" NIL NIL NIL "BASE64" 100 NIL ("ATTACHMENT" ("FILENAME*" "UTF-8''Rechnung%20M%C3%A4rz.pdf")) NIL)("APPLICATION" "PDF" ("NAME" "=?UTF-8?Q?Gr=C3=BC=C3=9Fe.pdf?=") NIL NIL "BASE64" 100 NIL NIL NIL)("APPLICATION" "PDF" NIL NIL NIL "BASE64" 100 NIL ("ATTACHMENT" ("FILENAME*0*" "UTF-8''Sehr%20langer%20" "FILENAME*1*" "Name.pdf")) NIL)("APPLICATION" "OCTET-STREAM" NIL NIL NIL "BASE64" 100 NIL NIL NIL) "MIXED" ("BOUNDARY" "b") NIL NIL)"#,
        );
        assert_eq!(
            names(&found),
            [
                ("2", "Rechnung März.pdf"),
                ("3", "Grüße.pdf"),
                ("4", "Sehr langer Name.pdf"),
                ("5", "attachment"),
            ]
        );
    }

    #[test]
    fn attached_text_files_and_mails_are_attachments() {
        let found = of(
            r#"(("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 25 1 NIL NIL NIL)("TEXT" "PLAIN" ("CHARSET" "UTF-8" "NAME" "notes.txt") NIL NIL "7BIT" 50 3 NIL ("ATTACHMENT" ("FILENAME" "notes.txt")) NIL)("MESSAGE" "RFC822" NIL NIL NIL "7BIT" 342 ("Fri, 11 Dec 2026 10:00:00 +0100" "Alte Mail" (("Anna" NIL "anna" "example.com")) (("Anna" NIL "anna" "example.com")) (("Anna" NIL "anna" "example.com")) ((NIL NIL "max" "example.com")) NIL NIL NIL "<old@example.com>") ("TEXT" "PLAIN" ("CHARSET" "UTF-8") NIL NIL "7BIT" 12 1 NIL NIL NIL) 15 NIL NIL NIL) "MIXED" ("BOUNDARY" "b") NIL NIL)"#,
        );
        assert_eq!(names(&found), [("2", "notes.txt"), ("3", "Alte Mail.eml")]);
        assert_eq!(found[1].content_type, "message/rfc822");
    }
}
