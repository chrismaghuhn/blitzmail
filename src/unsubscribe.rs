//! How to unsubscribe from a mailing list, from its mail's headers.
//!
//! One-click unsubscribing (RFC 8058: an HTTPS POST, no page to visit) is
//! only done when the list headers come with a DKIM signature that the
//! user's own mail server verified for the sender's domain: otherwise anyone
//! could make BlitzMail post to any address by sending a mail. Without that,
//! a `mailto:` address gets a mail (through the outbox, so `z` takes it
//! back), and a web address opens in the browser.

use crate::db::UnsubscribeInfo;
use crate::models::draft::Draft;

#[derive(Clone, Debug, PartialEq)]
pub enum Method {
    /// POST `List-Unsubscribe=One-Click` to this HTTPS address.
    OneClick(String),
    /// A mail to the list's unsubscribe address.
    Mail(Draft),
    /// The list's unsubscribe page, for the browser.
    Web(String),
}

/// The way to unsubscribe, if the mail offers one. `imap_host` tells which
/// Authentication-Results header is the user's own server's (none in demo
/// mode: then nothing is one-click).
pub fn plan(info: &UnsubscribeInfo, imap_host: Option<&str>) -> Option<Method> {
    let addresses = addresses(info.headers.unsubscribe.as_deref()?);
    let https = addresses
        .iter()
        .find(|address| starts_with_ignore_case(address, "https://"));
    let one_click = info
        .headers
        .unsubscribe_post
        .as_deref()
        .is_some_and(|post| {
            post.to_ascii_lowercase()
                .contains("list-unsubscribe=one-click")
        });
    if let (Some(url), true) = (https, one_click)
        && verified(info, imap_host)
    {
        return Some(Method::OneClick(url.clone()));
    }
    if let Some(mailto) = addresses
        .iter()
        .find(|address| starts_with_ignore_case(address, "mailto:"))
    {
        return Some(Method::Mail(mail_to(&mailto[7..])));
    }
    addresses
        .iter()
        .find(|address| {
            starts_with_ignore_case(address, "https://")
                || starts_with_ignore_case(address, "http://")
        })
        .map(|url| Method::Web(url.clone()))
}

/// The `<…>` addresses of a List-Unsubscribe header.
fn addresses(header: &str) -> Vec<String> {
    header
        .split('<')
        .skip(1)
        .filter_map(|part| part.split_once('>'))
        .map(|(address, _)| address.trim().to_string())
        .filter(|address| !address.is_empty())
        .collect()
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// Whether the user's own server verified a DKIM signature of the sender's
/// domain (or its organization's).
fn verified(info: &UnsubscribeInfo, imap_host: Option<&str>) -> bool {
    let Some((authserv, domains)) = info
        .headers
        .dkim
        .as_deref()
        .and_then(|dkim| dkim.split_once('|'))
    else {
        return false;
    };
    let Some(host) = imap_host else {
        return false;
    };
    if !own_server(authserv, host) {
        return false;
    }
    let Some(sender) = info
        .from_email
        .rsplit_once('@')
        .map(|(_, domain)| domain.to_ascii_lowercase())
    else {
        return false;
    };
    domains
        .split(',')
        .any(|domain| organization(domain) == organization(&sender))
}

/// Whether an Authentication-Results header's authserv-id belongs to the
/// mail provider behind `imap_host`.
fn own_server(authserv: &str, imap_host: &str) -> bool {
    let authserv = authserv.to_ascii_lowercase();
    let host = imap_host.to_ascii_lowercase();
    let both = |hosts: &[&str], servers: &[&str]| {
        hosts.iter().any(|known| host.ends_with(known))
            && servers.iter().any(|known| authserv.ends_with(known))
    };
    organization(&authserv) == organization(&host)
        || both(&["gmail.com", "googlemail.com"], &["google.com"])
        || both(
            &["outlook.com", "office365.com", "hotmail.com", "live.com"],
            &["outlook.com", "microsoft.com"],
        )
        || both(
            &["icloud.com", "me.com", "mac.com"],
            &["icloud.com", "apple.com"],
        )
}

/// The last two labels of a domain ("mail.news.example.com" → "example.com").
/// Good enough to compare senders and servers; country domains like
/// "co.uk" keep three.
fn organization(domain: &str) -> String {
    let domain = domain.trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = domain.split('.').collect();
    let keep = match labels.as_slice() {
        [.., second, top]
            if top.len() == 2 && matches!(*second, "co" | "com" | "org" | "net" | "ac" | "gov") =>
        {
            3
        }
        _ => 2,
    };
    labels[labels.len().saturating_sub(keep)..].join(".")
}

/// A draft from a `mailto:` address with its `subject` and `body`.
fn mail_to(address: &str) -> Draft {
    let (to, query) = address.split_once('?').unwrap_or((address, ""));
    let mut draft = Draft {
        to: decode(to),
        subject: "unsubscribe".into(),
        body: "unsubscribe".into(),
        ..Draft::default()
    };
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = decode(&value.replace('+', " "));
        match key.to_ascii_lowercase().as_str() {
            "subject" if !value.is_empty() => draft.subject = value,
            "body" if !value.is_empty() => draft.body = value,
            _ => {}
        }
    }
    draft
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ListHeaders;

    fn info(unsubscribe: &str, post: Option<&str>, dkim: Option<&str>) -> UnsubscribeInfo {
        UnsubscribeInfo {
            from_email: "news@mail.example.com".into(),
            headers: ListHeaders {
                unsubscribe: Some(unsubscribe.into()),
                unsubscribe_post: post.map(str::to_string),
                dkim: dkim.map(str::to_string),
                ..ListHeaders::default()
            },
            known: true,
            on_server: true,
        }
    }

    const BOTH: &str = "<https://example.com/u?id=1>, <mailto:off@example.com?subject=stop%20it>";
    const ONE_CLICK: Option<&str> = Some("List-Unsubscribe=One-Click");

    #[test]
    fn one_click_only_with_a_signature_the_own_server_verified() {
        let gmail = Some("imap.gmail.com");
        let signed = Some("mx.google.com|example.com");
        assert_eq!(
            plan(&info(BOTH, ONE_CLICK, signed), gmail),
            Some(Method::OneClick("https://example.com/u?id=1".into()))
        );
        // No signature, a signature of another domain, a header from
        // somewhere else, or demo mode: no one-click, the mail instead.
        for (dkim, host) in [
            (None, gmail),
            (Some("mx.google.com|evil.example"), gmail),
            (Some("fake.example|example.com"), gmail),
            (signed, None),
        ] {
            let method = plan(&info(BOTH, ONE_CLICK, dkim), host);
            assert!(
                matches!(method, Some(Method::Mail(_))),
                "{dkim:?} {host:?}: {method:?}"
            );
        }
    }

    #[test]
    fn mail_and_web_fallbacks() {
        let Some(Method::Mail(draft)) = plan(&info(BOTH, None, None), Some("imap.gmail.com"))
        else {
            panic!()
        };
        assert_eq!(
            (draft.to.as_str(), draft.subject.as_str()),
            ("off@example.com", "stop it")
        );
        assert_eq!(
            plan(&info("<http://example.com/u>", ONE_CLICK, None), None),
            Some(Method::Web("http://example.com/u".into()))
        );
        assert_eq!(plan(&info("nothing useful", None, None), None), None);
    }

    #[test]
    fn servers_and_senders_match_by_organization() {
        assert!(own_server("mx.posteo.de", "posteo.de"));
        assert!(own_server("mx.google.com", "imap.googlemail.com"));
        assert!(own_server(
            "BN8NAM12.prod.protection.outlook.com",
            "outlook.office365.com"
        ));
        assert!(!own_server("mx.google.com", "imap.posteo.de"));
        assert_eq!(organization("mail.news.example.co.uk"), "example.co.uk");
        assert_eq!(organization("example.com."), "example.com");
    }
}
