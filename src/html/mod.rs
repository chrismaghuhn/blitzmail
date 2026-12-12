//! Mail bodies as a small document model for the reading pane.
//!
//! HTML mail is reduced to what mail needs: paragraphs and headings with
//! styled text and links, lists, quotes, images, data tables and boxes with a
//! background. Layout tables (most newsletters) are read cell by cell, which
//! suits a narrow pane. Nothing is fetched here: images are only described;
//! remote ones stay blocked until the user loads them, and tracking pixels are
//! dropped. Plain-text mail goes through the same model, so both get quotes,
//! clickable links and text selection.

mod color;
mod convert;
mod css;
mod plain;

use std::ops::Range;
use std::sync::Arc;

pub use color::Color;
pub use convert::parse;
pub use plain::plain;

/// More tags than this and the HTML is shown as text instead: real mail has
/// a few thousand, and the parser gets slow on deeply nested piles of them.
const MAX_TAGS: usize = 20_000;

/// Whether HTML is too big a pile of tags to render (a hostile mail).
pub fn too_complex(html: &str) -> bool {
    html.bytes().filter(|&byte| byte == b'<').count() > MAX_TAGS
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Document {
    pub blocks: Vec<Block>,
    /// Link targets; text runs and images point into this list.
    pub links: Vec<Link>,
    /// Remote images (not counting trackers), each address once.
    pub remote_images: Vec<String>,
    /// Tracking pixels that were taken out. They are never loaded.
    pub trackers: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub href: String,
    /// What the link said, to warn when it names another site.
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Text(TextBlock),
    List {
        ordered: bool,
        start: u32,
        items: Vec<Vec<Block>>,
    },
    Quote(Vec<Block>),
    Rule,
    Image(Image),
    /// A table of data, shown as a grid: rows of cells.
    Table(Vec<Vec<Cell>>),
    /// Content on a colored background: banners, notes, buttons.
    Box {
        background: Color,
        blocks: Vec<Block>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextBlock {
    pub text: String,
    /// Styled stretches of `text`, sorted and not overlapping; text outside
    /// any run is plain.
    pub runs: Vec<Run>,
    pub kind: TextKind,
    pub align: Align,
    /// Font size relative to the pane's (1.0).
    pub size: f32,
}

impl Default for TextBlock {
    fn default() -> Self {
        Self {
            text: String::new(),
            runs: Vec::new(),
            kind: TextKind::Paragraph,
            align: Align::Start,
            size: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextKind {
    #[default]
    Paragraph,
    Heading(u8),
    /// Whitespace kept as written; shown in a monospace font.
    Preformatted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Start,
    Center,
    End,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub range: Range<usize>,
    pub style: Style,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub mono: bool,
    pub color: Option<Color>,
    pub background: Option<Color>,
    /// Index into [`Document::links`].
    pub link: Option<usize>,
}

impl Style {
    fn is_plain(&self) -> bool {
        *self == Style::default()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub source: ImageSource,
    pub alt: String,
    /// Size in CSS pixels, from the attributes or the style.
    pub width: Option<f32>,
    pub height: Option<f32>,
    /// Index into [`Document::links`] when the image is a link.
    pub link: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ImageSource {
    /// Blocked until the user loads remote images.
    Remote(String),
    /// An image attached to the mail (`cid:`), by Content-ID.
    Cid(String),
    /// Inline data (`data:` address), decoded.
    Data(Arc<[u8]>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub blocks: Vec<Block>,
    pub header: bool,
    pub background: Option<Color>,
}

impl Document {
    /// The text blocks in reading order: what selection and copying address.
    pub fn text_blocks(&self) -> Vec<&TextBlock> {
        fn collect<'a>(blocks: &'a [Block], out: &mut Vec<&'a TextBlock>) {
            for block in blocks {
                match block {
                    Block::Text(text) => out.push(text),
                    Block::List { items, .. } => {
                        for item in items {
                            collect(item, out);
                        }
                    }
                    Block::Quote(blocks) | Block::Box { blocks, .. } => collect(blocks, out),
                    Block::Table(rows) => {
                        for cell in rows.iter().flatten() {
                            collect(&cell.blocks, out);
                        }
                    }
                    Block::Rule | Block::Image(_) => {}
                }
            }
        }
        let mut out = Vec::new();
        collect(&self.blocks, &mut out);
        out
    }

    /// All text, one block per line: what "copy all" copies.
    pub fn text(&self) -> String {
        self.text_blocks()
            .iter()
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Link {
    /// The site the link goes to, for the status bar.
    pub fn host(&self) -> Option<String> {
        host_of(&self.href)
    }

    /// When the link's text names another site than the one it goes to,
    /// that site: the classic phishing link.
    pub fn misleading(&self) -> Option<String> {
        let target = self.host()?;
        let named = named_host(&self.text)?;
        let same = target == named
            || target.ends_with(&format!(".{named}"))
            || named.ends_with(&format!(".{target}"));
        (!same).then_some(named)
    }
}

/// The host of an http(s) address, lower case, without `www.`.
fn host_of(href: &str) -> Option<String> {
    let lower = href.get(..8).unwrap_or(href).to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return None;
    }
    let rest = &href[href.find("//")? + 2..];
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?.split(':').next()?;
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    (!host.is_empty()).then_some(host)
}

/// The site a link's text names, if it looks like an address
/// ("www.bank.com", "https://bank.com/login", "bank.com").
fn named_host(text: &str) -> Option<String> {
    let text = text.trim();
    if text.contains(char::is_whitespace) || !text.contains('.') {
        return None;
    }
    let candidate = if text.contains("://") {
        text.to_string()
    } else {
        format!("http://{text}")
    };
    let host = host_of(&candidate)?;
    // A domain: letters, digits, dots and dashes, with a top-level part.
    let (_, tld) = host.rsplit_once('.')?;
    let looks_like_domain = tld.len() >= 2
        && tld.chars().all(|c| c.is_ascii_alphabetic())
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    looks_like_domain.then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(href: &str, text: &str) -> Link {
        Link {
            href: href.into(),
            text: text.into(),
        }
    }

    #[test]
    fn links_naming_another_site_are_misleading() {
        assert_eq!(
            link("http://evil.example/login", "www.paypal.com").misleading(),
            Some("paypal.com".into())
        );
        assert_eq!(
            link("https://login.paypal.com/x", "https://www.paypal.com").misleading(),
            None
        );
        assert_eq!(link("https://example.com", "Click here").misleading(), None);
        assert_eq!(link("https://t.co/abc", "Read more.").misleading(), None);
        assert_eq!(
            link(
                "https://user@sparkasse.de.evil.example:8080/",
                "sparkasse.de"
            )
            .misleading(),
            Some("sparkasse.de".into())
        );
        assert_eq!(link("https://example.com", "v1.2").misleading(), None);
        assert_eq!(
            link("HTTPS://WWW.Example.COM/a", "x").host(),
            Some("example.com".into())
        );
    }
}
