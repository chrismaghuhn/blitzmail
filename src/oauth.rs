//! OAuth2 sign-in for providers that want it instead of passwords (Gmail,
//! Microsoft 365): the authorization code flow with PKCE and a loopback
//! redirect, as RFC 8252 describes for installed apps. The browser shows the
//! provider's own sign-in page; BlitzMail never sees the password. The
//! refresh token is kept in the OS keychain, access tokens only in memory.
//! IMAP and SMTP then sign in with XOAUTH2.
//!
//! Everything here blocks: call it off the UI thread.

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use log::{info, warn};
use ring::rand::SecureRandom as _;
use serde::Deserialize;

use crate::config::OAuth;
use crate::credentials::Credentials;

/// How long the browser has for the sign-in.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Access tokens are renewed this long before they expire.
const RENEW_EARLY: Duration = Duration::from_secs(60);

/// Why there is no access token.
#[derive(Debug)]
pub enum TokenError {
    /// Nobody signed in yet, or the provider revoked the sign-in: the user
    /// has to sign in in the browser (again).
    SignInNeeded(String),
    /// The provider couldn't be reached, or answered nonsense: try later.
    Failed(anyhow::Error),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::SignInNeeded(reason) => write!(f, "sign-in needed: {reason}"),
            TokenError::Failed(error) => write!(f, "{error:#}"),
        }
    }
}

/// An account's OAuth2 client. Cheap to clone.
#[derive(Clone)]
pub struct OAuthClient(Arc<Inner>);

impl std::fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClient")
            .field("token_url", &self.0.config.token_url)
            .finish_non_exhaustive()
    }
}

struct Inner {
    config: OAuth,
    email: String,
    agent: ureq::Agent,
    credentials: Credentials,
    access: Mutex<Option<(String, Instant)>>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
}

#[derive(Deserialize)]
struct ErrorResponse {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

/// A sign-in in progress: the address for the browser, and the loopback
/// listener waiting for the provider to send the browser back.
pub struct SignIn {
    pub url: String,
    listener: TcpListener,
    redirect_uri: String,
    verifier: String,
    state: String,
}

impl OAuthClient {
    pub fn new(config: OAuth, email: &str) -> Self {
        let credentials = Credentials::oauth(email, &config.token_url);
        Self(Arc::new(Inner {
            agent: crate::web::agent(),
            config,
            email: email.to_string(),
            credentials,
            access: Mutex::new(None),
        }))
    }

    /// A valid access token: the one in memory, or a new one for the
    /// refresh token in the keychain.
    pub fn access_token(&self) -> Result<String, TokenError> {
        if let Some((token, until)) = self.0.access.lock().expect("token lock").clone()
            && Instant::now() + RENEW_EARLY < until
        {
            return Ok(token);
        }
        let refresh = match self.0.credentials.get() {
            Ok(Some(refresh)) => refresh,
            Ok(None) => return Err(TokenError::SignInNeeded("not signed in yet".into())),
            Err(error) => return Err(TokenError::Failed(error)),
        };
        let mut form = vec![
            ("grant_type", "refresh_token".to_string()),
            ("refresh_token", refresh),
            ("client_id", self.0.config.client_id.clone()),
        ];
        if let Some(secret) = &self.0.config.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        let response = self.token_request(&form)?;
        info!("oauth: access token renewed");
        Ok(self.keep(response))
    }

    /// Forgets the access token in memory (the server refused it).
    pub fn forget_access_token(&self) {
        *self.0.access.lock().expect("token lock") = None;
    }

    /// Starts a sign-in: open `url` in the browser, then call
    /// [`OAuthClient::finish`].
    pub fn begin(&self) -> Result<SignIn> {
        let listener =
            TcpListener::bind("127.0.0.1:0").context("no loopback port for the sign-in")?;
        let redirect_uri = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
        let verifier = random_text(64)?;
        let state = random_text(24)?;
        let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()),
        );
        let config = &self.0.config;
        let mut url = format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}\
             &code_challenge={}&code_challenge_method=S256&login_hint={}",
            config.auth_url,
            encode(&config.client_id),
            encode(&redirect_uri),
            encode(&config.scope),
            state,
            challenge,
            encode(&self.0.email),
        );
        // Google hands out a refresh token only when asked for "offline".
        if config.auth_url.contains("google") {
            url.push_str("&access_type=offline&prompt=consent");
        }
        Ok(SignIn {
            url,
            listener,
            redirect_uri,
            verifier,
            state,
        })
    }

    /// Waits for the browser to come back with the code, trades it for
    /// tokens and keeps the refresh token in the keychain.
    pub fn finish(&self, sign_in: SignIn) -> Result<()> {
        let code = wait_for_code(&sign_in.listener, &sign_in.state)?;
        let mut form = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", code),
            ("redirect_uri", sign_in.redirect_uri.clone()),
            ("client_id", self.0.config.client_id.clone()),
            ("code_verifier", sign_in.verifier.clone()),
        ];
        if let Some(secret) = &self.0.config.client_secret {
            form.push(("client_secret", secret.clone()));
        }
        let response = self
            .token_request(&form)
            .map_err(|error| anyhow!("{error}"))?;
        if response.refresh_token.is_none() {
            bail!(
                "the provider gave no refresh token: BlitzMail would have to ask again within the hour"
            );
        }
        self.keep(response);
        info!("oauth: signed in");
        Ok(())
    }

    /// Keeps an access token (and a new refresh token, if any).
    fn keep(&self, response: TokenResponse) -> String {
        let lifetime = Duration::from_secs(response.expires_in.unwrap_or(3600));
        *self.0.access.lock().expect("token lock") =
            Some((response.access_token.clone(), Instant::now() + lifetime));
        if let Some(refresh) = &response.refresh_token
            && let Err(error) = self.0.credentials.set(refresh)
        {
            warn!("oauth: refresh token not saved: {error:#}");
        }
        response.access_token
    }

    fn token_request(&self, form: &[(&str, String)]) -> Result<TokenResponse, TokenError> {
        let body = form
            .iter()
            .map(|(key, value)| format!("{key}={}", encode(value)))
            .collect::<Vec<_>>()
            .join("&");
        let response = self
            .0
            .agent
            .post(&self.0.config.token_url)
            .config()
            .http_status_as_error(false)
            .build()
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .send(body);
        let mut response = response.map_err(|error| TokenError::Failed(error.into()))?;
        let status = response.status().as_u16();
        let text = response
            .body_mut()
            .with_config()
            .limit(64 * 1024)
            .read_to_string()
            .map_err(|error| TokenError::Failed(error.into()))?;
        if (200..300).contains(&status) {
            return serde_json::from_str(&text)
                .map_err(|error| TokenError::Failed(anyhow!("odd token answer: {error}")));
        }
        let error: Option<ErrorResponse> = serde_json::from_str(&text).ok();
        match error {
            // The refresh token is revoked or expired: sign in again.
            Some(error) if error.error == "invalid_grant" => {
                let _ = self.0.credentials.delete();
                Err(TokenError::SignInNeeded(
                    error.error_description.unwrap_or(error.error),
                ))
            }
            Some(error) => Err(TokenError::Failed(anyhow!(
                "{}: {}",
                error.error,
                error.error_description.unwrap_or_default()
            ))),
            None => Err(TokenError::Failed(anyhow!(
                "the provider answered {status}"
            ))),
        }
    }
}

/// The XOAUTH2 initial response (Google's and Microsoft's SASL mechanism).
pub fn xoauth2(user: &str, token: &str) -> String {
    format!("user={user}\x01auth=Bearer {token}\x01\x01")
}

/// async-imap's side of `AUTHENTICATE XOAUTH2`.
pub struct XOAuth2 {
    pub user: String,
    pub token: String,
}

impl async_imap::Authenticator for XOAuth2 {
    type Response = String;

    fn process(&mut self, _challenge: &[u8]) -> Self::Response {
        xoauth2(&self.user, &self.token)
    }
}

/// Waits (up to five minutes) for the browser's request to the loopback
/// address and answers it with a page saying it can be closed.
fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    let deadline = Instant::now() + SIGN_IN_TIMEOUT;
    listener.set_nonblocking(true)?;
    loop {
        let (stream, _) = match listener.accept() {
            Ok(connection) => connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    bail!("the sign-in in the browser took too long");
                }
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut request_line = String::new();
        reader.read_line(&mut request_line)?;
        let target = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_string();
        let query = target
            .split_once('?')
            .map(|(_, query)| query)
            .unwrap_or_default();
        let param = |name: &str| {
            query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .find(|(key, _)| *key == name)
                .map(|(_, value)| decode(value))
        };
        // Browsers also ask for /favicon.ico and the like: not ours.
        if param("code").is_none() && param("error").is_none() {
            let _ = respond(stream, "404 Not Found", "");
            continue;
        }
        if param("state").as_deref() != Some(state) {
            let _ = respond(
                stream,
                "400 Bad Request",
                "This sign-in doesn't belong to BlitzMail.",
            );
            continue;
        }
        if let Some(error) = param("error") {
            let _ = respond(
                stream,
                "200 OK",
                "Sign-in cancelled. You can close this tab.",
            );
            bail!("the sign-in was cancelled ({error})");
        }
        let _ = respond(
            stream,
            "200 OK",
            "BlitzMail is signed in. You can close this tab and go back to BlitzMail.",
        );
        return param("code").ok_or_else(|| anyhow!("no code in the answer"));
    }
}

fn respond(mut stream: std::net::TcpStream, status: &str, text: &str) -> std::io::Result<()> {
    let page = format!(
        "<!DOCTYPE html><meta charset=utf-8><title>BlitzMail</title>\
         <body style='font-family:sans-serif;padding:3em'><p>{text}</p></body>"
    );
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{page}",
        page.len()
    )
}

fn random_text(bytes: usize) -> Result<String> {
    let mut buffer = vec![0u8; bytes];
    ring::rand::SystemRandom::new()
        .fill(&mut buffer)
        .map_err(|_| anyhow!("no randomness"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buffer))
}

/// Percent-encodes a form or query value.
fn encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn decode(value: &str) -> String {
    let value = value.replace('+', " ");
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = value.get(i + 1..i + 3)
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
pub mod tests {
    use std::io::Read as _;
    use std::net::TcpStream;

    use super::*;

    /// A token endpoint: answers each POST with the next of `answers`
    /// (status, JSON) and records the request bodies.
    pub fn token_server(answers: Vec<(u16, String)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://127.0.0.1:{}/token",
            listener.local_addr().unwrap().port()
        );
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let seen = bodies.clone();
        std::thread::spawn(move || {
            for ((status, json), stream) in answers.into_iter().zip(listener.incoming()) {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                seen.lock().unwrap().push(String::from_utf8(body).unwrap());
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}",
                    json.len()
                )
                .unwrap();
            }
        });
        (url, bodies)
    }

    pub fn client(token_url: &str, email: &str) -> OAuthClient {
        crate::credentials::use_mock_keychain();
        OAuthClient::new(
            OAuth {
                client_id: "blitzmail-test".into(),
                client_secret: Some("not-secret".into()),
                auth_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
                token_url: token_url.into(),
                scope: "https://mail.google.com/".into(),
            },
            email,
        )
    }

    /// Plays the browser: follows the provider's redirect to the loopback
    /// address with `code` (and the right state).
    fn browser_returns(sign_in: &SignIn, code: &str) {
        let port = sign_in.redirect_uri.rsplit(':').next().unwrap().to_string();
        let state = sign_in.state.clone();
        let code = code.to_string();
        std::thread::spawn(move || {
            // The browser asks for the favicon first, then for the page.
            for path in [
                "/favicon.ico".to_string(),
                format!("/?state={state}&code={code}&scope=x"),
            ] {
                let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
                write!(stream, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
                let mut answer = String::new();
                let _ = stream.read_to_string(&mut answer);
            }
        });
    }

    #[test]
    fn signing_in_keeps_the_refresh_token_and_renews_access() {
        let (token_url, bodies) = token_server(vec![
            (
                200,
                r#"{"access_token":"a1","expires_in":3599,"refresh_token":"r1"}"#.into(),
            ),
            (200, r#"{"access_token":"a2","expires_in":3599}"#.into()),
            (
                400,
                r#"{"error":"invalid_grant","error_description":"Token has been revoked."}"#.into(),
            ),
        ]);
        let email = format!("oauth+{}@example.com", std::process::id());
        let oauth = client(&token_url, &email);
        assert!(matches!(
            oauth.access_token(),
            Err(TokenError::SignInNeeded(_))
        ));

        let sign_in = oauth.begin().unwrap();
        assert!(
            sign_in
                .url
                .starts_with("https://accounts.google.com/o/oauth2/v2/auth?response_type=code")
        );
        assert!(
            sign_in.url.contains("code_challenge_method=S256")
                && sign_in.url.contains("access_type=offline")
        );
        assert!(
            sign_in
                .url
                .contains(&format!("redirect_uri={}", encode(&sign_in.redirect_uri)))
        );
        browser_returns(&sign_in, "the%2Fcode");
        oauth.finish(sign_in).unwrap();
        assert_eq!(oauth.access_token().unwrap(), "a1", "kept in memory");
        let exchange = bodies.lock().unwrap()[0].clone();
        assert!(
            exchange.contains("grant_type=authorization_code")
                && exchange.contains("code=the%2Fcode")
        );
        assert!(
            exchange.contains("code_verifier=") && exchange.contains("client_secret=not-secret")
        );

        // Expired: renewed with the refresh token from the keychain.
        oauth.forget_access_token();
        assert_eq!(oauth.access_token().unwrap(), "a2");
        assert!(bodies.lock().unwrap()[1].contains("refresh_token=r1"));
        // Revoked: back to signing in, the dead token gone.
        oauth.forget_access_token();
        assert!(
            matches!(oauth.access_token(), Err(TokenError::SignInNeeded(reason)) if reason.contains("revoked"))
        );
        assert!(matches!(
            oauth.access_token(),
            Err(TokenError::SignInNeeded(_))
        ));
    }

    #[test]
    fn xoauth2_strings_follow_the_spec() {
        assert_eq!(
            xoauth2("max@gmail.com", "ya29.x"),
            "user=max@gmail.com\x01auth=Bearer ya29.x\x01\x01"
        );
        assert_eq!(encode("a b/ü"), "a%20b%2F%C3%BC");
        assert_eq!(decode("a%20b%2F%C3%BC+c"), "a b/ü c");
    }
}
