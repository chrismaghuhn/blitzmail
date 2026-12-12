//! Attachments: what the server says a mail carries, and the rules for
//! handing them to the system (safe file names, what is never opened).

use super::MailId;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct AttachmentId(pub i64);

/// An attachment as the server describes it, before the cache stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewAttachment {
    /// IMAP part number ("2", "1.3"); `None` while the mail exists only here.
    pub section: Option<String>,
    pub name: String,
    /// Lowercase, like `application/pdf`.
    pub content_type: String,
    /// Bytes as sent (encoded).
    pub size: u64,
    /// Transfer encoding, lowercase: `base64`, `quoted-printable`, `7bit`…
    pub encoding: String,
    /// Without angle brackets; what HTML refers to as `cid:`.
    pub content_id: Option<String>,
    /// Part of the text (an image the HTML shows) rather than attached.
    pub embedded: bool,
}

/// A stored attachment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub id: AttachmentId,
    pub mail: MailId,
    pub section: Option<String>,
    pub name: String,
    pub content_type: String,
    pub size: u64,
    pub encoding: String,
    pub content_id: Option<String>,
    pub embedded: bool,
}

impl Attachment {
    /// About how big the file is: base64 makes 3 bytes into 4.
    pub fn file_size(&self) -> u64 {
        if self.encoding == "base64" {
            self.size * 3 / 4
        } else {
            self.size
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(
            self.content_type.as_str(),
            "image/png" | "image/jpeg" | "image/jpg" | "image/gif" | "image/webp" | "image/bmp"
        )
    }
}

/// What most mail servers take in attachments per message (Gmail: 25 MB).
pub const SEND_LIMIT: u64 = 25 * 1024 * 1024;

/// File types that run code when opened. BlitzMail never opens them; saving
/// is up to the user.
const RISKY_EXTENSIONS: &[&str] = &[
    "exe",
    "com",
    "scr",
    "pif",
    "msi",
    "msp",
    "bat",
    "cmd",
    "ps1",
    "psm1",
    "vbs",
    "vbe",
    "js",
    "jse",
    "wsf",
    "wsh",
    "hta",
    "cpl",
    "msc",
    "jar",
    "lnk",
    "url",
    "scf",
    "reg",
    "inf",
    "dll",
    "sys",
    "chm",
    "iso",
    "img",
    "vhd",
    "vhdx",
    "application",
    "appref-ms",
    "app",
    "command",
    "sh",
    "pkg",
    "dmg",
];

/// Web pages open in the browser, where a page from a mail can pose as a
/// sign-in page: the classic phishing attachment.
const WEB_PAGE_EXTENSIONS: &[&str] = &[
    "html", "htm", "xhtml", "xht", "shtml", "svg", "svgz", "mht", "mhtml",
];

/// The extension of a file name, lower case, as Windows sees it (trailing
/// dots and spaces don't count).
fn extension(name: &str) -> Option<String> {
    let name = name.trim_end_matches(['.', ' ']).to_lowercase();
    name.rsplit_once('.')
        .map(|(_, extension)| extension.to_string())
}

/// Whether opening a file of this name would run code.
pub fn is_risky(name: &str) -> bool {
    extension(name).is_some_and(|extension| RISKY_EXTENSIONS.contains(&extension.as_str()))
}

/// Whether a file of this name opens as a web page.
pub fn is_web_page(name: &str) -> bool {
    extension(name).is_some_and(|extension| WEB_PAGE_EXTENSIONS.contains(&extension.as_str()))
}

/// A name that is safe as a file name on every system: no folders, no
/// characters Windows rejects, no reserved names, not too long.
pub fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // No hidden files, no trailing dots (Windows drops them).
    let mut name = cleaned
        .trim()
        .trim_start_matches('.')
        .trim_end_matches(['.', ' '])
        .to_string();
    if name.is_empty() || name.chars().all(|c| c == '.' || c == '_') {
        name = "attachment".into();
    }
    let stem = name.split('.').next().unwrap_or_default().to_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    if reserved {
        name.insert(0, '_');
    }
    // Keep the extension when shortening.
    const MAX_CHARS: usize = 120;
    if name.chars().count() > MAX_CHARS {
        let extension = name
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_string())
            .filter(|extension| extension.chars().count() <= 10);
        let keep = MAX_CHARS - extension.as_ref().map_or(0, |e| e.chars().count() + 1);
        let stem: String = name.chars().take(keep).collect();
        name = match extension {
            Some(extension) => format!("{stem}.{extension}"),
            None => stem,
        };
    }
    name
}

/// The content type a file is sent as, from its extension.
pub fn content_type_for(name: &str) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "pdf" => "application/pdf",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "ics" => "text/calendar",
        "eml" => "message/rfc822",
        "zip" => "application/zip",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odt" => "application/vnd.oasis.opendocument.text",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "mp3" => "audio/mpeg",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn programs_are_risky_documents_are_not() {
        assert!(is_risky("rechnung.pdf.exe"));
        assert!(is_risky("Setup.MSI"));
        assert!(is_risky("link.lnk. "));
        assert!(!is_risky("Rechnung.pdf"));
        assert!(!is_risky("foto.jpeg"));
        assert!(!is_risky("ohne-endung"));
        assert!(is_web_page("Login.HTML"));
        assert!(is_web_page("rechnung.pdf.htm. "));
        assert!(!is_web_page("Rechnung.pdf"));
        assert!(!is_risky("Login.html"));
    }

    #[test]
    fn file_names_are_made_safe() {
        assert_eq!(
            safe_file_name("Rechnung 12/2026.pdf"),
            "Rechnung 12_2026.pdf"
        );
        assert_eq!(safe_file_name("..\\..\\boot.ini"), "_.._boot.ini");
        assert_eq!(safe_file_name("con.txt"), "_con.txt");
        assert_eq!(safe_file_name("COM1"), "_COM1");
        assert_eq!(safe_file_name("  "), "attachment");
        assert_eq!(safe_file_name("bericht.pdf. . "), "bericht.pdf");
        let long = format!("{}.pdf", "x".repeat(300));
        let short = safe_file_name(&long);
        assert_eq!(short.chars().count(), 120);
        assert!(short.ends_with(".pdf"));
    }

    #[test]
    fn content_types_follow_the_extension() {
        assert_eq!(content_type_for("Rechnung.PDF"), "application/pdf");
        assert_eq!(content_type_for("foto.jpeg"), "image/jpeg");
        assert_eq!(content_type_for("daten"), "application/octet-stream");
    }

    #[test]
    fn base64_sizes_shrink_to_file_sizes() {
        let attachment = Attachment {
            id: AttachmentId(1),
            mail: MailId(1),
            section: Some("2".into()),
            name: "a.pdf".into(),
            content_type: "application/pdf".into(),
            size: 4000,
            encoding: "base64".into(),
            content_id: None,
            embedded: false,
        };
        assert_eq!(attachment.file_size(), 3000);
        assert!(!attachment.is_image());
    }
}
