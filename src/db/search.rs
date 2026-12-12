//! What the search box understands, turned into a query.
//!
//! Words match the start of words anywhere in a mail ("rech dez" finds
//! "Rechnung Dezember"); quotes make a phrase ("rechnung dezember"). Operators
//! narrow it down: `from:` `to:` `subject:` (words in that field),
//! `is:unread` `is:read` `is:starred`, `is:snoozed`, `is:newsletter`
//! `is:personal` (mail from a mailing list or not), `has:attachment`,
//! `before:` `after:` (a day, as 2026-01-31 or 31.1.2026; before is
//! exclusive, after inclusive), and `in:` a folder or `in:all`. Anything it
//! doesn't know is searched as words.

use chrono::{Local, NaiveDate, TimeZone};

use crate::models::Folder;

/// Where to search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Folder(Folder),
    All,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Search {
    /// The FTS5 expression for `mails_fts`, if there is text to match.
    pub fts: Option<String>,
    pub unread: Option<bool>,
    pub starred: Option<bool>,
    pub attachments: Option<bool>,
    /// `Some(true)`: only snoozed mail (else snoozed mail is left out).
    pub snoozed: Option<bool>,
    /// Mail from a mailing list (`Some(true)`) or not.
    pub newsletter: Option<bool>,
    /// Unix seconds: mails before (exclusive) and from (inclusive).
    pub before: Option<i64>,
    pub after: Option<i64>,
    /// `None`: the folder on screen.
    pub scope: Option<Scope>,
}

impl Search {
    pub fn parse(input: &str) -> Search {
        let mut search = Search::default();
        let mut terms = Vec::new();
        for token in tokens(input) {
            let Some((key, value)) = token
                .split_once(':')
                .filter(|(key, value)| !key.is_empty() && !value.is_empty())
            else {
                terms.extend(phrase(None, &token));
                continue;
            };
            let value_lower = value.to_lowercase();
            let column = match key.to_lowercase().as_str() {
                "from" => Some("sender"),
                "to" => Some("recipients"),
                "subject" => Some("subject"),
                _ => None,
            };
            let understood = match (key.to_lowercase().as_str(), value_lower.as_str()) {
                (_, _) if column.is_some() => {
                    terms.extend(phrase(column, value));
                    true
                }
                ("is", "unread") => {
                    search.unread = Some(true);
                    true
                }
                ("is", "read") => {
                    search.unread = Some(false);
                    true
                }
                ("is", "starred" | "flagged") => {
                    search.starred = Some(true);
                    true
                }
                ("is", "snoozed") => {
                    search.snoozed = Some(true);
                    true
                }
                ("is", "newsletter" | "newsletters" | "list") => {
                    search.newsletter = Some(true);
                    true
                }
                ("is", "personal") => {
                    search.newsletter = Some(false);
                    true
                }
                ("has", "attachment" | "attachments") => {
                    search.attachments = Some(true);
                    true
                }
                ("before", _) => day_start(value)
                    .map(|at| search.before = Some(at))
                    .is_some(),
                ("after", _) => day_start(value).map(|at| search.after = Some(at)).is_some(),
                ("in", "all" | "anywhere") => {
                    search.scope = Some(Scope::All);
                    true
                }
                ("in", folder) => Folder::from_key(folder)
                    .map(|folder| search.scope = Some(Scope::Folder(folder)))
                    .is_some(),
                _ => false,
            };
            if !understood {
                terms.extend(phrase(None, &token));
            }
        }
        search.fts = (!terms.is_empty()).then(|| terms.join(" "));
        search
    }
}

/// Splits at whitespace outside quotes; the quotes themselves go.
fn tokens(input: &str) -> Vec<String> {
    let (mut tokens, mut token, mut quoted) = (Vec::new(), String::new(), false);
    for c in input.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !token.is_empty() {
                    tokens.push(std::mem::take(&mut token));
                }
            }
            c => token.push(c),
        }
    }
    if !token.is_empty() {
        tokens.push(token);
    }
    tokens
}

/// An FTS5 phrase whose last word may be the start of a word, optionally
/// limited to one column. `None` if there is nothing to search in `text`.
fn phrase(column: Option<&str>, text: &str) -> Option<String> {
    if !text.chars().any(char::is_alphanumeric) {
        return None;
    }
    let quoted = format!("\"{}\"*", text.replace('"', "\"\""));
    Some(match column {
        Some(column) => format!("{column} : {quoted}"),
        None => quoted,
    })
}

/// The start of the day `text` names (2026-01-31 or 31.1.2026), local time.
fn day_start(text: &str) -> Option<i64> {
    let day = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(text, "%d.%m.%Y"))
        .ok()?;
    let midnight = day.and_hms_opt(0, 0, 0)?;
    Some(Local.from_local_datetime(&midnight).earliest()?.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> i64 {
        day_start(text).unwrap()
    }

    #[test]
    fn words_match_word_starts_and_quotes_make_phrases() {
        let search = Search::parse("rech  dez \"guten morgen\"");
        assert_eq!(
            search.fts.as_deref(),
            Some(r#""rech"* "dez"* "guten morgen"*"#)
        );
        assert_eq!(Search::parse("").fts, None);
        assert_eq!(Search::parse(" - & ").fts, None, "nothing searchable");
    }

    #[test]
    fn operators_become_filters() {
        let search = Search::parse(
            "from:anna to:\"max mustermann\" subject:rechnung is:unread is:starred \
             after:2026-01-01 before:31.1.2026 in:archive angebot",
        );
        assert_eq!(
            search.fts.as_deref(),
            Some(
                r#"sender : "anna"* recipients : "max mustermann"* subject : "rechnung"* "angebot"*"#
            )
        );
        assert_eq!(search.unread, Some(true));
        assert_eq!(search.starred, Some(true));
        assert_eq!(search.after, Some(day("2026-01-01")));
        assert_eq!(search.before, Some(day("2026-01-31")));
        assert_eq!(search.scope, Some(Scope::Folder(Folder::Archive)));

        assert_eq!(Search::parse("is:read").unread, Some(false));
        assert_eq!(Search::parse("IN:ALL").scope, Some(Scope::All));
        assert_eq!(
            Search::parse("from:anna@example.org").fts.as_deref(),
            Some(r#"sender : "anna@example.org"*"#)
        );
    }

    #[test]
    fn unknown_operators_and_bad_values_are_words() {
        let search = Search::parse("re: is:urgent before:soon has:pdf");
        assert_eq!(
            search.fts.as_deref(),
            Some(r#""re:"* "is:urgent"* "before:soon"* "has:pdf"*"#)
        );
        assert_eq!(Search::parse("has:attachment").attachments, Some(true));
        assert_eq!(search.unread, None);
        assert_eq!(search.before, None);
    }

    #[test]
    fn single_digit_german_dates_work() {
        assert_eq!(day("1.2.2026"), day("2026-02-01"));
    }
}
