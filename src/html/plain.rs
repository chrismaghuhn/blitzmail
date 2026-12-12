//! Plain-text mail as a document: paragraphs at blank lines, `>` quotes as
//! (nested) quote blocks, web and mail addresses as links.

use std::ops::Range;

use super::{Block, Document, Link, Run, Style, TextBlock};

pub fn plain(text: &str) -> Document {
    let mut document = Document::default();
    document.blocks = blocks(text, &mut document.links, 0);
    document
}

/// Quotes nested deeper than this stay flat.
const MAX_QUOTE_DEPTH: usize = 8;

fn blocks(text: &str, links: &mut Vec<Link>, depth: usize) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if depth < MAX_QUOTE_DEPTH && is_quoted(lines[i]) {
            let start = i;
            while i < lines.len() && is_quoted(lines[i]) {
                i += 1;
            }
            let inner = lines[start..i]
                .iter()
                .map(|line| unquote(line))
                .collect::<Vec<_>>()
                .join("\n");
            let inner = blocks(&inner, links, depth + 1);
            if !inner.is_empty() {
                found.push(Block::Quote(inner));
            }
        } else if lines[i].trim().is_empty() {
            i += 1;
        } else {
            let start = i;
            while i < lines.len()
                && !lines[i].trim().is_empty()
                && !(depth < MAX_QUOTE_DEPTH && is_quoted(lines[i]))
            {
                i += 1;
            }
            let paragraph = lines[start..i]
                .iter()
                .map(|line| line.trim_end())
                .collect::<Vec<_>>()
                .join("\n");
            found.push(Block::Text(text_block(paragraph, links)));
        }
    }
    found
}

fn is_quoted(line: &str) -> bool {
    line.trim_start().starts_with('>')
}

fn unquote(line: &str) -> &str {
    let line = &line.trim_start()[1..];
    line.strip_prefix(' ').unwrap_or(line)
}

fn text_block(text: String, links: &mut Vec<Link>) -> TextBlock {
    let mut runs = Vec::new();
    for range in find_links(&text) {
        let found = &text[range.clone()];
        let href = if found.contains('@') && !found.contains("://") {
            format!("mailto:{found}")
        } else if found
            .get(..4)
            .is_some_and(|start| start.eq_ignore_ascii_case("www."))
        {
            format!("https://{found}")
        } else {
            found.to_string()
        };
        links.push(Link {
            href,
            text: found.to_string(),
        });
        runs.push(Run {
            range,
            style: Style {
                underline: true,
                link: Some(links.len() - 1),
                ..Style::default()
            },
        });
    }
    TextBlock {
        text,
        runs,
        ..TextBlock::default()
    }
}

/// Web addresses (`https://…`, `www.…`) and mail addresses in text.
pub fn find_links(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut offset = 0;
    for word in text.split_inclusive(char::is_whitespace) {
        let start = offset;
        offset += word.len();
        let word = word.trim_end();
        let lead = word.len() - word.trim_start_matches(['(', '<', '[', '"', '\'']).len();
        let mut candidate = &word[lead..];
        while let Some(last) = candidate.chars().last() {
            let strip = match last {
                '.' | ',' | ';' | ':' | '!' | '?' | '>' | ']' | '"' | '\'' => true,
                ')' => candidate.matches('(').count() < candidate.matches(')').count(),
                _ => false,
            };
            if !strip {
                break;
            }
            candidate = &candidate[..candidate.len() - last.len_utf8()];
        }
        if is_web_address(candidate) || is_mail_address(candidate) {
            let at = start + lead;
            found.push(at..at + candidate.len());
        }
    }
    found
}

fn is_web_address(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .or_else(|| lower.strip_prefix("www.").filter(|rest| rest.contains('.')));
    rest.is_some_and(|rest| rest.len() > 2 && !rest.starts_with('.'))
}

fn is_mail_address(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    let local_ok = !local.is_empty()
        && local
            .chars()
            .all(|c| c.is_alphanumeric() || "._%+-".contains(c));
    let Some((_, tld)) = domain.rsplit_once('.') else {
        return false;
    };
    let domain_ok = domain
        .chars()
        .all(|c| c.is_alphanumeric() || c == '.' || c == '-')
        && !domain.starts_with(['.', '-']);
    local_ok && domain_ok && tld.len() >= 2 && tld.chars().all(char::is_alphabetic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_nest_and_paragraphs_split() {
        let document = plain(
            "Danke!\nBis bald\n\nOn Mon, Anna wrote:\n> Hallo\n> > Frage?\n>\n> Antwort\n\nMax",
        );
        assert_eq!(document.blocks.len(), 4);
        let Block::Quote(quote) = &document.blocks[2] else {
            panic!("{:?}", document.blocks)
        };
        assert!(matches!(&quote[1], Block::Quote(_)), "{quote:?}");
        assert_eq!(
            document.text(),
            "Danke!\nBis bald\nOn Mon, Anna wrote:\nHallo\nFrage?\nAntwort\nMax"
        );
    }

    #[test]
    fn addresses_become_links() {
        let text =
            "Siehe (https://example.com/a_(b)), www.example.org. oder max@example.com! v1.2 a@b";
        let found: Vec<&str> = find_links(text).into_iter().map(|r| &text[r]).collect();
        assert_eq!(
            found,
            [
                "https://example.com/a_(b)",
                "www.example.org",
                "max@example.com"
            ]
        );
        let document = plain(text);
        let hrefs: Vec<&str> = document.links.iter().map(|l| l.href.as_str()).collect();
        assert_eq!(
            hrefs,
            [
                "https://example.com/a_(b)",
                "https://www.example.org",
                "mailto:max@example.com"
            ]
        );
    }
}
