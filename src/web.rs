//! The little HTTP BlitzMail does, and only when the user asks: remote
//! images of a mail ("Load images") and one-click unsubscribing (RFC 8058).
//! No cookies, no referrer, a plain user agent, size and time limits;
//! downloaded images are cached by address. Tracking pixels never get here
//! (see `html`).

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use log::info;
use tokio::sync::oneshot;
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// Bigger images aren't loaded.
const MAX_IMAGE: u64 = 10 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Web {
    agent: Agent,
    cache: PathBuf,
    executor: Executor,
}

#[derive(Clone)]
enum Executor {
    Spawn(tokio::runtime::Handle),
    /// Every fetch runs right away, for GPUI's test executor.
    #[cfg(test)]
    Inline,
}

/// A remote image on disk, with its size in pixels if it could be read.
#[derive(Clone, Debug, PartialEq)]
pub struct CachedImage {
    pub path: PathBuf,
    pub size: Option<(u32, u32)>,
}

impl Web {
    pub fn new(cache: PathBuf, runtime: &tokio::runtime::Handle) -> Self {
        Self {
            agent: agent(),
            cache,
            executor: Executor::Spawn(runtime.clone()),
        }
    }

    #[cfg(test)]
    pub fn inline(cache: PathBuf) -> Self {
        Self {
            agent: agent(),
            cache,
            executor: Executor::Inline,
        }
    }

    /// The image at `url`, from the cache or downloaded into it.
    pub fn image(&self, url: &str) -> impl Future<Output = Result<CachedImage>> + 'static {
        let (sender, receiver) = oneshot::channel();
        let this = self.clone();
        let url = url.to_string();
        let work = move || {
            let _ = sender.send(this.cached_image(&url));
        };
        match &self.executor {
            Executor::Spawn(runtime) => {
                runtime.spawn_blocking(work);
            }
            #[cfg(test)]
            Executor::Inline => work(),
        }
        async move {
            receiver
                .await
                .unwrap_or_else(|_| Err(anyhow!("image loading has stopped")))
        }
    }

    /// Unsubscribes the RFC 8058 way: POST `List-Unsubscribe=One-Click`.
    /// Redirects aren't followed (the RFC asks the address not to need any).
    pub fn one_click_unsubscribe(&self, url: &str) -> impl Future<Output = Result<()>> + 'static {
        let (sender, receiver) = oneshot::channel();
        let agent = self.agent.clone();
        let url = url.to_string();
        let work = move || {
            let result = agent
                .post(&url)
                .config()
                .max_redirects(0)
                .build()
                .header("Content-Type", "application/x-www-form-urlencoded")
                .send("List-Unsubscribe=One-Click")
                .map(|_| info!("unsubscribed (one-click)"))
                .with_context(|| format!("unsubscribing at {}", host(&url)));
            let _ = sender.send(result);
        };
        match &self.executor {
            Executor::Spawn(runtime) => {
                runtime.spawn_blocking(work);
            }
            #[cfg(test)]
            Executor::Inline => work(),
        }
        async move {
            receiver
                .await
                .unwrap_or_else(|_| Err(anyhow!("unsubscribing has stopped")))
        }
    }

    fn cached_image(&self, url: &str) -> Result<CachedImage> {
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("https://") || lower.starts_with("http://")) {
            bail!("not a web address");
        }
        let path = self.cache.join(format!("{:016x}", fnv(url.as_bytes())));
        if let Ok(bytes) = std::fs::read(&path) {
            return Ok(CachedImage {
                size: image_size(&bytes),
                path,
            });
        }
        let mut response = self
            .agent
            .get(url)
            .header("Accept", "image/*")
            .call()
            .with_context(|| format!("loading {}", host(url)))?;
        let kind = response.body().mime_type().unwrap_or_default().to_string();
        if !kind.starts_with("image/") {
            bail!("{} sent no image ({kind})", host(url));
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_IMAGE)
            .read_to_vec()
            .with_context(|| format!("loading {}", host(url)))?;
        std::fs::create_dir_all(&self.cache)?;
        let partial = path.with_extension("part");
        std::fs::write(&partial, &bytes)?;
        std::fs::rename(&partial, &path)?;
        info!("remote image loaded: {kind}, {} bytes", bytes.len());
        Ok(CachedImage {
            size: image_size(&bytes),
            path,
        })
    }
}

// rustls deprecates ring for lacking post-quantum key exchange; the IMAP
// connections use it too (see `sync::connection`).
#[allow(deprecated)]
pub(crate) fn agent() -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(
            tokio_rustls::rustls::crypto::ring::default_provider(),
        ))
        .build();
    let config = Agent::config_builder()
        .tls_config(tls)
        .timeout_global(Some(TIMEOUT))
        .max_redirects(5)
        .user_agent("Mozilla/5.0")
        .build();
    Agent::new_with_config(config)
}

fn host(url: &str) -> &str {
    let rest = url.split_once("//").map_or(url, |(_, rest)| rest);
    rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// FNV-1a: a stable file name per address.
fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

/// Width and height of a PNG, GIF, JPEG, WebP or BMP image, from its header.
pub fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |at: usize| Some(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
    let le16 = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
    let be32 = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let le32 = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    let size = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        (be32(16)?, be32(20)?)
    } else if bytes.starts_with(b"GIF8") {
        (u32::from(le16(6)?), u32::from(le16(8)?))
    } else if bytes.starts_with(b"BM") {
        (le32(18)?, le32(22)?.cast_signed().unsigned_abs())
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        match bytes.get(12..16)? {
            b"VP8 " => (u32::from(le16(26)? & 0x3fff), u32::from(le16(28)? & 0x3fff)),
            b"VP8L" => {
                let bits = le32(21)?;
                ((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1)
            }
            b"VP8X" => {
                let three = |at: usize| -> Option<u32> {
                    let b = bytes.get(at..at + 3)?;
                    Some(u32::from(b[0]) | u32::from(b[1]) << 8 | u32::from(b[2]) << 16)
                };
                (three(24)? + 1, three(27)? + 1)
            }
            _ => return None,
        }
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        // JPEG: walk the segments to the frame header (SOFn).
        let mut at = 2;
        loop {
            if *bytes.get(at)? != 0xff {
                return None;
            }
            let marker = *bytes.get(at + 1)?;
            if marker == 0xff {
                at += 1;
                continue;
            }
            let length = usize::from(be16(at + 2)?);
            let is_frame = matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc);
            if is_frame {
                break (u32::from(be16(at + 7)?), u32::from(be16(at + 5)?));
            }
            at += 2 + length;
        }
    } else {
        return None;
    };
    (size.0 > 0 && size.1 > 0).then_some(size)
}

/// Writes the original HTML of a mail to a file a browser can open safely:
/// a Content-Security-Policy first blocks scripts, remote content and form
/// submissions; the file carries the "from the internet" mark.
pub fn safe_original(html: &str, folder: &Path, name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(folder)?;
    let path = folder.join(format!("{name}.html"));
    let policy = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; \
                  font-src data:; form-action 'none'; base-uri 'none'";
    let mut file = String::with_capacity(html.len() + 200);
    file.push_str("<!DOCTYPE html><meta charset=\"utf-8\">");
    file.push_str(&format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{policy}\">"
    ));
    file.push_str(html);
    std::fs::write(&path, file)?;
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    Ok(path)
}

#[cfg(test)]
pub mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::TcpListener;

    use super::*;

    /// A 2×3 PNG (header only matters here).
    pub fn png() -> Vec<u8> {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&2u32.to_be_bytes());
        png.extend_from_slice(&3u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png
    }

    /// Serves `body` with `content_type` to every request; returns the
    /// address and a log of the requests' header blocks.
    pub fn serve(
        content_type: &'static str,
        body: Vec<u8>,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    head.push_str(&line);
                }
                requests.lock().unwrap().push(head);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\
                     Set-Cookie: id=1\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        (address, log)
    }

    #[test]
    fn images_load_once_without_cookies_or_referrer() {
        let (address, log) = serve("image/png", png());
        let cache = std::env::temp_dir().join(format!("blitzmail-web-{}", fnv(address.as_bytes())));
        let web = Web::inline(cache.clone());
        let url = format!("{address}/logo.png");
        let first = futures_util::FutureExt::now_or_never(web.image(&url))
            .unwrap()
            .unwrap();
        assert_eq!(first.size, Some((2, 3)));
        assert_eq!(std::fs::read(&first.path).unwrap(), png());
        let again = futures_util::FutureExt::now_or_never(web.image(&url))
            .unwrap()
            .unwrap();
        assert_eq!(again, first);
        let requests = log.lock().unwrap().clone();
        assert_eq!(requests.len(), 1, "the second time comes from the cache");
        let head = requests[0].to_ascii_lowercase();
        assert!(
            !head.contains("cookie") && !head.contains("referer"),
            "{head}"
        );
        assert!(head.contains("user-agent: mozilla/5.0\r\n"), "{head}");
        let _ = std::fs::remove_dir_all(&cache);
    }

    #[test]
    fn one_click_unsubscribe_posts_the_rfc_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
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
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            std::io::Read::read_exact(&mut reader, &mut body).unwrap();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n").unwrap();
            (head, String::from_utf8(body).unwrap())
        });
        let web = Web::inline(std::env::temp_dir().join("blitzmail-web-unsubscribe"));
        futures_util::FutureExt::now_or_never(
            web.one_click_unsubscribe(&format!("{address}/u?id=7")),
        )
        .unwrap()
        .unwrap();
        let (head, body) = server.join().unwrap();
        assert!(head.starts_with("POST /u?id=7 HTTP/1.1"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("cookie"));
        assert_eq!(body, "List-Unsubscribe=One-Click");
    }

    #[test]
    fn pages_posing_as_images_are_refused() {
        let (address, _) = serve("text/html", b"<html>".to_vec());
        let web = Web::inline(std::env::temp_dir().join("blitzmail-web-refused"));
        let result =
            futures_util::FutureExt::now_or_never(web.image(&format!("{address}/x"))).unwrap();
        assert!(result.unwrap_err().to_string().contains("no image"));
    }

    #[test]
    fn image_sizes_come_from_headers() {
        assert_eq!(image_size(&png()), Some((2, 3)));
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&[10, 0, 20, 0]);
        assert_eq!(image_size(&gif), Some((10, 20)));
        // JPEG: SOI, an APP0 segment, then SOF0 with height 300, width 400.
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xc0, 0, 11, 8, 0x01, 0x2c, 0x01, 0x90,
        ];
        assert_eq!(image_size(&jpeg), Some((400, 300)));
        assert_eq!(image_size(b"nothing"), None);
    }

    #[test]
    fn originals_open_behind_a_content_security_policy() {
        let folder = std::env::temp_dir().join("blitzmail-originals-test");
        let path = safe_original("<p>Hi</p><script>x()</script>", &folder, "42").unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.starts_with(
            "<!DOCTYPE html><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\""
        ));
        assert!(written.contains("default-src 'none'") && written.contains("form-action 'none'"));
        assert!(written.ends_with("<p>Hi</p><script>x()</script>"));
        let _ = std::fs::remove_dir_all(&folder);
    }
}
