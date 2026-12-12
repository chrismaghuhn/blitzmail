//! Opening an IMAP connection: TCP, then TLS right away (port 993) or after
//! STARTTLS (port 143). Certificates are checked against the OS trust store.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use async_imap::imap_proto::{Response, Status};
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::config::Security;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

pub type Client = async_imap::Client<Stream>;
pub type Session = async_imap::Session<Stream>;

/// How the connection is secured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Tls,
    StartTls,
    /// Unencrypted, for the fake server in tests only.
    #[cfg(test)]
    Plain,
}

impl From<Security> for Transport {
    fn from(security: Security) -> Self {
        match security {
            Security::Tls => Transport::Tls,
            Security::Starttls => Transport::StartTls,
        }
    }
}

/// The connection under the IMAP client: plain TCP until TLS is up.
#[derive(Debug)]
pub enum Stream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

/// Connects and reads the server's greeting; the client is ready to log in.
pub async fn connect(host: &str, port: u16, transport: Transport) -> Result<Client> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| anyhow!("{host}:{port} did not answer"))?
        .with_context(|| format!("connecting to {host}:{port}"))?;

    match transport {
        Transport::Tls => {
            let tls = secure(host, tcp).await?;
            let mut client = Client::new(Stream::Tls(Box::new(tls)));
            greeting(&mut client).await?;
            Ok(client)
        }
        Transport::StartTls => {
            let mut client = Client::new(Stream::Plain(tcp));
            greeting(&mut client).await?;
            client
                .run_command_and_check_ok("STARTTLS", None)
                .await
                .context("the server refused STARTTLS")?;
            let Stream::Plain(tcp) = client.into_inner() else {
                unreachable!("STARTTLS starts from a plain connection");
            };
            let tls = secure(host, tcp).await?;
            Ok(Client::new(Stream::Tls(Box::new(tls))))
        }
        #[cfg(test)]
        Transport::Plain => {
            let mut client = Client::new(Stream::Plain(tcp));
            greeting(&mut client).await?;
            Ok(client)
        }
    }
}

async fn greeting(client: &mut Client) -> Result<()> {
    let response = tokio::time::timeout(CONNECT_TIMEOUT, client.read_response())
        .await
        .map_err(|_| anyhow!("the server sent no greeting"))??
        .context("the server closed the connection")?;
    match response.parsed() {
        Response::Data {
            status: Status::Ok | Status::PreAuth,
            ..
        } => Ok(()),
        other => bail!("unexpected greeting: {other:?}"),
    }
}

async fn secure(host: &str, tcp: TcpStream) -> Result<TlsStream<TcpStream>> {
    let name = ServerName::try_from(host.to_string())
        .with_context(|| format!("{host:?} is not a valid host name"))?;
    let connector = TlsConnector::from(tls_config()?);
    tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(name, tcp))
        .await
        .map_err(|_| anyhow!("the TLS handshake with {host} timed out"))?
        .with_context(|| format!("TLS handshake with {host}"))
}

fn tls_config() -> Result<Arc<ClientConfig>> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    // rustls deprecates ring because it lacks post-quantum key exchange. The
    // alternative, aws-lc-rs, adds a C and assembly build; few mail servers
    // offer hybrid ML-KEM yet. Revisit when that changes.
    #[allow(deprecated)]
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth();
    Ok(CONFIG.get_or_init(|| Arc::new(config)).clone())
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Stream::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Stream::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Stream::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Stream::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}
