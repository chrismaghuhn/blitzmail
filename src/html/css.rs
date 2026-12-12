//! The bit of CSS mail needs: declarations from `style` attributes and
//! `<style>` sheets (rules matched with scraper's selectors, later rules and
//! inline styles winning, `!important` above both), plus lengths.
//! `@media` and other at-rules are skipped: mail shows its desktop version.

use std::collections::HashMap;

use ego_tree::NodeId;
use scraper::{Html, Selector};

/// A sheet bigger than this is cut: nobody needs 2000 rules for a mail.
const MAX_RULES: usize = 600;

#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    pub property: String,
    pub value: String,
    pub important: bool,
}

/// `color: red; font-weight: bold !important` → declarations, properties
/// lower case. Broken parts are skipped.
pub fn declarations(text: &str) -> Vec<Declaration> {
    strip_comments(text)
        .split(';')
        .filter_map(|part| {
            let (property, value) = part.split_once(':')?;
            let property = property.trim().to_ascii_lowercase();
            let value = value.trim();
            if property.is_empty() || value.is_empty() {
                return None;
            }
            let (value, important) = match value.to_ascii_lowercase().rfind("!important") {
                Some(at) => (value[..at].trim(), true),
                None => (value, false),
            };
            Some(Declaration {
                property,
                value: value.to_string(),
                important,
            })
        })
        .collect()
}

/// The style rules of a document's `<style>` elements, matched against its
/// elements once.
#[derive(Default)]
pub struct Sheet {
    rules: Vec<Vec<Declaration>>,
    /// Element → indices of the rules that match it, in sheet order.
    matches: HashMap<NodeId, Vec<usize>>,
}

impl Sheet {
    pub fn for_document(html: &Html) -> Self {
        let style = Selector::parse("style").expect("valid selector");
        let css: String = html
            .select(&style)
            .map(|element| element.text().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        let mut sheet = Sheet::default();
        for (selectors, body) in rules(&css).into_iter().take(MAX_RULES) {
            let declarations = declarations(&body);
            if declarations.is_empty() {
                continue;
            }
            let index = sheet.rules.len();
            sheet.rules.push(declarations);
            // One selector at a time: a part scraper can't parse
            // (`a:hover`, vendor prefixes) loses only itself.
            for selector in selectors.split(',') {
                let Ok(selector) = Selector::parse(selector.trim()) else {
                    continue;
                };
                for element in html.select(&selector) {
                    let matched = sheet.matches.entry(element.id()).or_default();
                    if matched.last() != Some(&index) {
                        matched.push(index);
                    }
                }
            }
        }
        sheet
    }

    /// Everything that applies to an element, weakest first: sheet rules,
    /// the style attribute, then `!important` ones.
    pub fn declarations_for(&self, id: NodeId, inline: Option<&str>) -> Vec<Declaration> {
        let matched = self
            .matches
            .get(&id)
            .into_iter()
            .flatten()
            .flat_map(|&rule| self.rules[rule].iter());
        let inline = inline.map(declarations).unwrap_or_default();
        let (sheet_important, sheet_normal): (Vec<&Declaration>, Vec<&Declaration>) =
            matched.partition(|declaration| declaration.important);
        let (inline_important, inline_normal): (Vec<&Declaration>, Vec<&Declaration>) =
            inline.iter().partition(|declaration| declaration.important);
        sheet_normal
            .into_iter()
            .chain(inline_normal)
            .chain(sheet_important)
            .chain(inline_important)
            .cloned()
            .collect()
    }
}

/// `selectors { body }` pairs of a style sheet, at-rules left out.
fn rules(css: &str) -> Vec<(String, String)> {
    // HTML comment markers some mail still wraps its CSS in.
    let css = strip_comments(css).replace("<!--", " ").replace("-->", " ");
    let mut rules = Vec::new();
    let mut rest = css.as_str();
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        if rest.starts_with('@') {
            // `@import …;` ends at a semicolon, `@media … { … }` at its
            // matching brace.
            let semicolon = rest.find(';');
            let brace = rest.find('{');
            match (semicolon, brace) {
                (Some(semicolon), Some(brace)) if semicolon < brace => {
                    rest = &rest[semicolon + 1..];
                }
                (_, Some(brace)) => match matching_brace(rest, brace) {
                    Some(end) => rest = &rest[end + 1..],
                    None => break,
                },
                (Some(semicolon), None) => rest = &rest[semicolon + 1..],
                (None, None) => break,
            }
            continue;
        }
        let Some(open) = rest.find('{') else { break };
        let Some(close) = rest[open..].find('}').map(|at| open + at) else {
            break;
        };
        let selectors = rest[..open].trim();
        if !selectors.is_empty() {
            rules.push((selectors.to_string(), rest[open + 1..close].to_string()));
        }
        rest = &rest[close + 1..];
    }
    rules
}

fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + at);
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// A length in CSS pixels: `12px`, `12`, `9pt`, `1.5em` (16 px each);
/// percentages and `auto` are no length.
pub fn px(value: &str) -> Option<f32> {
    let value = value.trim().to_ascii_lowercase();
    let value = value.split_whitespace().next()?;
    let (number, factor) = if let Some(number) = value.strip_suffix("px") {
        (number, 1.0)
    } else if let Some(number) = value.strip_suffix("pt") {
        (number, 4.0 / 3.0)
    } else if let Some(number) = value
        .strip_suffix("rem")
        .or_else(|| value.strip_suffix("em"))
    {
        (number, 16.0)
    } else {
        (value, 1.0)
    };
    let number: f32 = number.trim().parse().ok()?;
    number.is_finite().then_some(number * factor)
}

/// A font size in CSS pixels, keywords included.
pub fn font_size(value: &str) -> Option<f32> {
    match value.trim().to_ascii_lowercase().as_str() {
        "xx-small" => Some(9.0),
        "x-small" => Some(10.0),
        "small" | "smaller" => Some(13.0),
        "medium" => Some(16.0),
        "large" | "larger" => Some(18.0),
        "x-large" => Some(24.0),
        "xx-large" => Some(32.0),
        other => {
            if let Some(percent) = other.strip_suffix('%') {
                return percent.trim().parse::<f32>().ok().map(|p| p * 0.16);
            }
            px(other)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_parse_with_importance() {
        let parsed = declarations("Color: #333; /* c */ font-weight:bold !important;; bad");
        assert_eq!(
            parsed,
            [
                Declaration {
                    property: "color".into(),
                    value: "#333".into(),
                    important: false
                },
                Declaration {
                    property: "font-weight".into(),
                    value: "bold".into(),
                    important: true
                },
            ]
        );
    }

    #[test]
    fn sheets_skip_at_rules_and_match_selectors() {
        let html = Html::parse_document(
            "<style><!-- @import url(x.css); .a, p.b { color: red } \
             @media (max-width: 600px) { .a { color: blue } } \
             .hide { display: none !important } a:hover { color: green } --></style>\
             <p class=a>1</p><p class='b hide' style='display:block'>2</p>",
        );
        let sheet = Sheet::for_document(&html);
        let p = Selector::parse("p").unwrap();
        let paragraphs: Vec<_> = html.select(&p).collect();
        let first = sheet.declarations_for(paragraphs[0].id(), None);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].value, "red");
        let second = sheet.declarations_for(paragraphs[1].id(), Some("display:block"));
        let display: Vec<&str> = second
            .iter()
            .filter(|d| d.property == "display")
            .map(|d| d.value.as_str())
            .collect();
        // The !important rule comes last, so it wins over the inline style.
        assert_eq!(display, ["block", "none"]);
    }

    #[test]
    fn lengths_are_pixels() {
        assert_eq!(px("12px"), Some(12.0));
        assert_eq!(px(" 3 "), Some(3.0));
        assert_eq!(px("9pt"), Some(12.0));
        assert_eq!(px("1.5em"), Some(24.0));
        assert_eq!(px("50%"), None);
        assert_eq!(px("auto"), None);
        assert_eq!(font_size("large"), Some(18.0));
        assert_eq!(font_size("125%"), Some(20.0));
    }
}
