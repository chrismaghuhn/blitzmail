//! `config.toml`: the account and its IMAP/SMTP servers, plus where BlitzMail
//! keeps its files. A login UI replaces hand-editing later.
//!
//! Passwords are deliberately not part of the file: they belong in the OS
//! keychain (Windows Credential Manager, macOS Keychain, Secret Service).

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

/// Name of BlitzMail's folders in the platform config and data directories.
const APP_DIR: &str = if cfg!(target_os = "linux") {
    "blitzmail"
} else {
    "BlitzMail"
};

/// Where the config file and the mail cache live.
#[derive(Clone, Debug)]
pub struct Paths {
    pub config_file: PathBuf,
    pub data_dir: PathBuf,
}

impl Paths {
    /// The platform defaults, unless overridden:
    /// - config: `%APPDATA%\BlitzMail\config.toml`, `~/Library/Application
    ///   Support/BlitzMail/config.toml`, `~/.config/blitzmail/config.toml`
    /// - data: `%LOCALAPPDATA%\BlitzMail`, `~/Library/Application
    ///   Support/BlitzMail`, `~/.local/share/blitzmail`
    pub fn new(config_file: Option<PathBuf>, data_dir: Option<PathBuf>) -> Result<Self> {
        let config_file = match config_file {
            Some(path) => path,
            None => dirs::config_dir()
                .context("this system has no config directory; pass --config")?
                .join(APP_DIR)
                .join("config.toml"),
        };
        let data_dir = match data_dir {
            Some(path) => path,
            None => dirs::data_local_dir()
                .context("this system has no data directory; pass --data-dir")?
                .join(APP_DIR),
        };
        Ok(Self {
            config_file,
            data_dir,
        })
    }
}

/// The accounts, in the order of the file (the sidebar's order).
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub accounts: Vec<AccountConfig>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AccountConfig {
    pub account: Account,
    pub imap: Server,
    pub smtp: Server,
    /// Sign in with OAuth2 (XOAUTH2) instead of a password.
    pub oauth: Option<OAuth>,
}

/// An OAuth2 client registered with the mail provider (an "installed app"
/// client: its secret, if the provider issues one, is not a user secret).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuth {
    pub client_id: String,
    pub client_secret: Option<String>,
    pub auth_url: String,
    pub token_url: String,
    pub scope: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    /// Display name for outgoing mail; may be empty.
    pub name: String,
    pub email: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub username: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    /// TLS from the first byte (IMAP 993, SMTP 465).
    #[default]
    Tls,
    /// Plain connection upgraded with STARTTLS (IMAP 143, SMTP 587).
    Starttls,
}

impl Config {
    /// Reads and validates the config file. `Ok(None)` if there is none.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        };
        Self::parse(&text)
            .with_context(|| format!("invalid {}", path.display()))
            .map(Some)
    }

    pub fn parse(text: &str) -> Result<Self> {
        // Editors may save UTF-8 with a byte order mark ("UTF-8 with BOM").
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let raw: RawConfig = toml::from_str(text)?;
        let accounts = match raw.accounts {
            Some(entries) => {
                if raw.account.is_some() || raw.imap.is_some() || raw.smtp.is_some() {
                    bail!("use either [[accounts]] or [account]/[imap]/[smtp], not both");
                }
                if entries.is_empty() {
                    bail!("[[accounts]] lists no account");
                }
                entries
                    .into_iter()
                    .enumerate()
                    .map(|(index, entry)| {
                        let at = format!("accounts[{}]", index + 1);
                        resolve_account(
                            &at,
                            RawAccount {
                                name: entry.name,
                                email: entry.email,
                            },
                            entry.imap,
                            entry.smtp,
                            entry.oauth,
                        )
                    })
                    .collect::<Result<Vec<_>>>()?
            }
            None => {
                let (Some(account), Some(imap), Some(smtp)) = (raw.account, raw.imap, raw.smtp)
                else {
                    bail!("config.toml needs [account], [imap] and [smtp] (or [[accounts]])");
                };
                vec![resolve_account("account", account, imap, smtp, raw.oauth)?]
            }
        };
        let mut emails: Vec<&str> = accounts.iter().map(|a| a.account.email.as_str()).collect();
        emails.sort_unstable();
        if let Some(twice) = emails
            .windows(2)
            .find(|pair| pair[0].eq_ignore_ascii_case(pair[1]))
        {
            bail!("the account {} is listed twice", twice[0]);
        }
        Ok(Self { accounts })
    }

    /// The first account (the one a single-account file describes).
    #[cfg(test)]
    pub fn first(&self) -> &AccountConfig {
        &self.accounts[0]
    }
}

fn resolve_account(
    at: &str,
    account: RawAccount,
    imap: RawServer,
    smtp: RawServer,
    oauth: Option<RawOAuth>,
) -> Result<AccountConfig> {
    let email = account.email.trim().to_string();
    if email.contains(char::is_whitespace) || !email.contains('@') {
        bail!("{at}: email {email:?} is not an email address");
    }
    Ok(AccountConfig {
        imap: imap.resolve("imap", Protocol::Imap, &email)?,
        smtp: smtp.resolve("smtp", Protocol::Smtp, &email)?,
        oauth: oauth.map(RawOAuth::resolve).transpose()?,
        account: Account {
            name: account.name.unwrap_or_default().trim().to_string(),
            email,
        },
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    account: Option<RawAccount>,
    imap: Option<RawServer>,
    smtp: Option<RawServer>,
    oauth: Option<RawOAuth>,
    accounts: Option<Vec<RawEntry>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    name: Option<String>,
    email: String,
    imap: RawServer,
    smtp: RawServer,
    oauth: Option<RawOAuth>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawOAuth {
    /// "google" or "microsoft"; or give the three addresses yourself.
    provider: Option<String>,
    client_id: String,
    client_secret: Option<String>,
    auth_url: Option<String>,
    token_url: Option<String>,
    scope: Option<String>,
}

impl RawOAuth {
    fn resolve(self) -> Result<OAuth> {
        let (auth_url, token_url, scope) = match self
            .provider
            .as_deref()
            .map(str::to_lowercase)
            .as_deref()
        {
            Some("google" | "gmail") => (
                "https://accounts.google.com/o/oauth2/v2/auth",
                "https://oauth2.googleapis.com/token",
                "https://mail.google.com/",
            ),
            Some("microsoft" | "outlook" | "office365") => (
                "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
                "https://login.microsoftonline.com/common/oauth2/v2.0/token",
                "https://outlook.office.com/IMAP.AccessAsUser.All \
                 https://outlook.office.com/SMTP.Send offline_access",
            ),
            Some(other) => bail!(
                "[oauth] provider {other:?} is unknown: use \"google\" or \"microsoft\", or give auth_url, token_url and scope"
            ),
            None => ("", "", ""),
        };
        let pick = |own: Option<String>, preset: &str, name: &str| -> Result<String> {
            match own.filter(|value| !value.trim().is_empty()) {
                Some(value) => Ok(value.trim().to_string()),
                None if !preset.is_empty() => Ok(preset.to_string()),
                None => bail!("[oauth] needs {name} (or a provider)"),
            }
        };
        let oauth = OAuth {
            auth_url: pick(self.auth_url, auth_url, "auth_url")?,
            token_url: pick(self.token_url, token_url, "token_url")?,
            scope: pick(self.scope, scope, "scope")?,
            client_id: self.client_id.trim().to_string(),
            client_secret: self
                .client_secret
                .filter(|secret| !secret.trim().is_empty()),
        };
        for url in [&oauth.auth_url, &oauth.token_url] {
            if !url.starts_with("https://") && !url.starts_with("http://127.0.0.1") {
                bail!("[oauth] {url} must be an https:// address");
            }
        }
        if oauth.client_id.is_empty() {
            bail!("[oauth] client_id is empty");
        }
        Ok(oauth)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAccount {
    name: Option<String>,
    email: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServer {
    host: String,
    port: Option<u16>,
    #[serde(default)]
    security: Security,
    username: Option<String>,
    /// Accepted only to refuse it with a clear message.
    password: Option<toml::Value>,
}

#[derive(Clone, Copy)]
enum Protocol {
    Imap,
    Smtp,
}

impl RawServer {
    fn resolve(self, section: &str, protocol: Protocol, email: &str) -> Result<Server> {
        if self.password.is_some() {
            bail!(
                "[{section}] contains a password. Passwords don't belong in config.toml; \
                 BlitzMail keeps them in the OS keychain."
            );
        }
        let host = self.host.trim().to_string();
        if host.is_empty() || host.contains(char::is_whitespace) || host.contains("://") {
            bail!("[{section}] host must be a plain host name like \"imap.example.com\"");
        }
        let port = match self.port {
            Some(0) => bail!("[{section}] port must not be 0"),
            Some(port) => port,
            None => match (protocol, self.security) {
                (Protocol::Imap, Security::Tls) => 993,
                (Protocol::Imap, Security::Starttls) => 143,
                (Protocol::Smtp, Security::Tls) => 465,
                (Protocol::Smtp, Security::Starttls) => 587,
            },
        };
        let username = match self.username {
            Some(username) if !username.trim().is_empty() => username.trim().to_string(),
            _ => email.to_string(),
        };
        Ok(Server {
            host,
            port,
            security: self.security,
            username,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
        [account]
        email = "max@example.com"

        [imap]
        host = "imap.example.com"

        [smtp]
        host = "smtp.example.com"
        security = "starttls"
    "#;

    #[test]
    fn a_byte_order_mark_is_fine() {
        let config = Config::parse(
            "\u{feff}[account]\nemail = \"max@example.com\"\n\
             [imap]\nhost = \"imap.example.com\"\n[smtp]\nhost = \"smtp.example.com\"\n",
        )
        .unwrap();
        assert_eq!(config.first().account.email, "max@example.com");
    }

    #[test]
    fn example_file_is_valid() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(config.first().account.email, "max@example.com");
        assert_eq!(config.first().imap.port, 993);
    }

    #[test]
    fn fills_in_defaults() {
        let config = Config::parse(MINIMAL).unwrap();
        let config = config.first();
        assert_eq!(config.account.name, "");
        assert_eq!(
            config.imap,
            Server {
                host: "imap.example.com".into(),
                port: 993,
                security: Security::Tls,
                username: "max@example.com".into(),
            }
        );
        assert_eq!(config.smtp.port, 587);
        assert_eq!(config.smtp.security, Security::Starttls);
    }

    #[test]
    fn explicit_values_win() {
        let text = MINIMAL.replace(
            "host = \"imap.example.com\"",
            "host = \"imap.example.com\"\nport = 1993\nusername = \"max\"",
        );
        let config = Config::parse(&text).unwrap();
        assert_eq!(
            (
                config.first().imap.port,
                config.first().imap.username.as_str()
            ),
            (1993, "max")
        );
    }

    #[test]
    fn rejects_mistakes_with_helpful_messages() {
        let error = |text: &str| format!("{:#}", Config::parse(text).unwrap_err());

        let with_password = MINIMAL.replace("[smtp]", "password = \"hunter2\"\n[smtp]");
        assert!(error(&with_password).contains("OS keychain"));

        let typo = MINIMAL.replace("[smtp]", "prot = 993\n[smtp]");
        assert!(error(&typo).contains("unknown field `prot`"));

        let url = MINIMAL.replace("imap.example.com", "imaps://imap.example.com");
        assert!(error(&url).contains("plain host name"));

        let bad_email = MINIMAL.replace("max@example.com", "max at example");
        assert!(error(&bad_email).contains("not an email address"));

        let bad_security = MINIMAL.replace("\"starttls\"", "\"ssl\"");
        assert!(error(&bad_security).contains("unknown variant `ssl`"));
    }

    #[test]
    fn several_accounts_and_oauth() {
        let config = Config::parse(
            r#"
            [[accounts]]
            name = "Max"
            email = "max@gmail.com"
            imap = { host = "imap.gmail.com" }
            smtp = { host = "smtp.gmail.com" }
            oauth = { provider = "google", client_id = "123.apps.googleusercontent.com", client_secret = "GOCSPX-x" }

            [[accounts]]
            email = "max@posteo.de"
            imap = { host = "posteo.de" }
            smtp = { host = "posteo.de", security = "starttls" }
            "#,
        )
        .unwrap();
        assert_eq!(config.accounts.len(), 2);
        let gmail = config.accounts[0].oauth.as_ref().unwrap();
        assert_eq!(gmail.scope, "https://mail.google.com/");
        assert_eq!(gmail.client_secret.as_deref(), Some("GOCSPX-x"));
        assert_eq!(config.accounts[1].smtp.port, 587);
        assert!(config.accounts[1].oauth.is_none());

        let error = |text: &str| format!("{:#}", Config::parse(text).unwrap_err());
        let twice = "[[accounts]]\nemail = \"a@b.c\"\nimap = { host = \"i\" }\nsmtp = { host = \"s\" }\n\
                     [[accounts]]\nemail = \"A@b.c\"\nimap = { host = \"i\" }\nsmtp = { host = \"s\" }\n";
        assert!(error(twice).contains("listed twice"));
        let mixed = format!(
            "{MINIMAL}\n[[accounts]]\nemail = \"a@b.c\"\nimap = {{ host = \"i\" }}\nsmtp = {{ host = \"s\" }}\n"
        );
        assert!(error(&mixed).contains("not both"));
        let unknown = MINIMAL.replace(
            "[smtp]",
            "[oauth]\nprovider = \"yahoo\"\nclient_id = \"x\"\n[smtp]",
        );
        assert!(error(&unknown).contains("unknown"));
    }

    #[test]
    fn missing_file_means_no_config() {
        let path = std::env::temp_dir().join("blitzmail-does-not-exist/config.toml");
        assert_eq!(Config::load(&path).unwrap(), None);
    }

    #[test]
    fn overrides_replace_platform_paths() {
        let paths = Paths::new(Some("my.toml".into()), Some("cache".into())).unwrap();
        assert_eq!(paths.config_file, PathBuf::from("my.toml"));
        assert_eq!(paths.data_dir, PathBuf::from("cache"));

        let defaults = Paths::new(None, None).unwrap();
        assert!(
            defaults
                .config_file
                .ends_with(Path::new(APP_DIR).join("config.toml"))
        );
        assert!(defaults.data_dir.ends_with(APP_DIR));
    }
}
