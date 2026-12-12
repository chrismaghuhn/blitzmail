//! Account passwords in the OS keychain (Windows Credential Manager, macOS
//! Keychain, Secret Service on Linux). Never in config.toml, never on disk.

use anyhow::{Context as _, Result};

const SERVICE: &str = "BlitzMail";

/// What the user knows the keychain as, for messages.
pub const KEYCHAIN_NAME: &str = if cfg!(target_os = "windows") {
    "Windows Credential Manager"
} else if cfg!(target_os = "macos") {
    "macOS Keychain"
} else {
    "system keyring"
};

/// Makes the platform's keychain the store for all [`Credentials`]. Call
/// once at startup.
pub fn use_platform_keychain() -> Result<()> {
    #[cfg(target_os = "windows")]
    let store = windows_native_keyring_store::Store::new()?;
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new()?;
    #[cfg(target_os = "linux")]
    let store = zbus_secret_service_keyring_store::Store::new()?;
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    anyhow::bail!("no keychain support on this platform");

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    {
        keyring_core::set_default_store(store);
        Ok(())
    }
}

/// The password of one login.
#[derive(Clone, Debug)]
pub struct Credentials {
    user: String,
}

impl Credentials {
    pub fn imap(username: &str, host: &str) -> Self {
        Self {
            user: format!("imap:{username}@{host}"),
        }
    }

    pub fn smtp(username: &str, host: &str) -> Self {
        Self {
            user: format!("smtp:{username}@{host}"),
        }
    }

    /// The OAuth2 refresh token of an account.
    pub fn oauth(email: &str, token_url: &str) -> Self {
        let provider = token_url
            .split_once("//")
            .map_or(token_url, |(_, rest)| rest)
            .split('/')
            .next()
            .unwrap_or_default();
        Self {
            user: format!("oauth:{email}@{provider}"),
        }
    }

    fn entry(&self) -> Result<keyring_core::Entry> {
        keyring_core::Entry::new(SERVICE, &self.user).context("opening the keychain")
    }

    /// The saved password, if there is one.
    pub fn get(&self) -> Result<Option<String>> {
        match self.entry()?.get_password() {
            Ok(password) => Ok(Some(password)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(error) => Err(error).context("reading the password from the keychain"),
        }
    }

    pub fn set(&self, password: &str) -> Result<()> {
        self.entry()?
            .set_password(password)
            .context("saving the password in the keychain")
    }

    /// Removes the entry (gone already is fine).
    pub fn delete(&self) -> Result<()> {
        match self.entry()?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// An in-memory keychain for tests, shared by all of them.
#[cfg(test)]
pub fn use_mock_keychain() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| keyring_core::set_default_store(keyring_core::mock::Store::new().unwrap()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stores_and_replaces_passwords_per_login() {
        use_mock_keychain();
        let credentials = Credentials::imap("max@example.com", "credentials-test.example.com");
        let other = Credentials::imap("anna@example.com", "credentials-test.example.com");
        let smtp = Credentials::smtp("max@example.com", "credentials-test.example.com");
        assert_eq!(credentials.get().unwrap(), None);
        credentials.set("geheim").unwrap();
        credentials.set("neu").unwrap();
        assert_eq!(credentials.get().unwrap().as_deref(), Some("neu"));
        assert_eq!(other.get().unwrap(), None);
        assert_eq!(smtp.get().unwrap(), None, "SMTP passwords are kept apart");
    }
}
