//! Attachments on demand: a part of a message is downloaded when the user
//! opens or saves it, on an IMAP connection of its own, so the sync never
//! waits for a download and a download never waits for the sync. The
//! connection stays open for a while for the next one. The same connection
//! looks up the HTML part of mail cached before BlitzMail kept HTML.
//!
//! Downloaded files go to a cache folder, one folder per attachment, under
//! their own (made safe) name. On Windows they get the "from the internet"
//! mark that browsers set, so Office opens them in Protected View and
//! SmartScreen checks programs.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use async_imap::imap_proto::SectionPath;
use async_imap::types::Fetch;
use base64::Engine as _;
use futures_util::TryStreamExt;
use log::{info, warn};
use tokio::sync::{mpsc, oneshot};

use super::connection::{self, Session};
use super::{Account, MAX_MESSAGE_BYTES, parse, redact_error};
use crate::credentials::Credentials;
use crate::db::{AttachmentSource, Database};
use crate::diagnostics::format_bytes;
use crate::models::attachment::{AttachmentId, safe_file_name};
use crate::models::{Folder, MailId};

/// How long the download connection stays open after the last download.
const KEEP_OPEN: Duration = Duration::from_secs(120);
/// Time for one download: attachments can be big.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Gets attachments as files. Cheap to clone.
#[derive(Clone)]
pub struct Downloads {
    db: Database,
    cache: PathBuf,
    /// `None` without an account (demo mode): nothing to download from.
    fetcher: Option<mpsc::UnboundedSender<Request>>,
    executor: Executor,
}

#[derive(Clone)]
enum Executor {
    Spawn(tokio::runtime::Handle),
    /// Runs each job to completion right away, for GPUI's test executor.
    #[cfg(test)]
    Inline(std::sync::Arc<tokio::runtime::Runtime>),
}

struct Request {
    mailbox: String,
    uid: u32,
    part: Part,
    reply: oneshot::Sender<Result<Vec<u8>>>,
}

enum Part {
    /// A body part by section number, decoded from its transfer encoding.
    Section { section: String, encoding: String },
    /// The message itself, as far as the sync downloads messages.
    Message,
}

impl Downloads {
    /// Downloads from `account`'s server into `cache`.
    pub fn start(
        account: Account,
        db: Database,
        cache: PathBuf,
        runtime: &tokio::runtime::Handle,
    ) -> Self {
        let (fetcher, requests) = mpsc::unbounded_channel();
        runtime.spawn(fetch_parts(account, requests));
        Self {
            db,
            cache,
            fetcher: Some(fetcher),
            executor: Executor::Spawn(runtime.clone()),
        }
    }

    /// Without a server: only what is in the cache already.
    pub fn local(db: Database, cache: PathBuf, runtime: &tokio::runtime::Handle) -> Self {
        Self {
            db,
            cache,
            fetcher: None,
            executor: Executor::Spawn(runtime.clone()),
        }
    }

    /// Like [`Downloads::local`], with every job run right away.
    #[cfg(test)]
    pub fn inline(
        db: Database,
        cache: PathBuf,
        runtime: std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Self {
        Self {
            db,
            cache,
            fetcher: None,
            executor: Executor::Inline(runtime),
        }
    }

    /// The attachment as a file, downloaded first if it isn't in the cache.
    pub fn file(&self, id: AttachmentId) -> Download {
        let this = self.clone();
        self.spawn(async move { this.cached_file(id).await })
    }

    /// Copies the attachment, downloaded first if needed, to `target`.
    pub fn save(&self, id: AttachmentId, target: PathBuf) -> Download {
        let this = self.clone();
        self.spawn(async move {
            let file = this.cached_file(id).await?;
            tokio::fs::copy(&file, &target)
                .await
                .with_context(|| format!("saving to {}", target.display()))?;
            mark_as_downloaded(&target);
            Ok(target)
        })
    }

    /// Looks up the HTML part of a mail cached before BlitzMail kept HTML:
    /// the beginning of the message is fetched again and parsed, and what
    /// it finds is stored.
    pub fn html(&self, mail: MailId) -> Download<Option<String>> {
        let this = self.clone();
        self.spawn(async move {
            let (mailbox, uid) = this
                .db
                .mail_source(mail)
                .await?
                .ok_or_else(|| anyhow!("the mail is not on the server"))?;
            let raw = this.request(mailbox, uid, Part::Message).await?;
            let parsed = parse::parse_message(uid, &raw, Folder::Inbox, true, None);
            this.db.set_html(mail, parsed.html.as_deref()).await?;
            this.db.set_headers(mail, &parsed.headers).await?;
            Ok(parsed.html)
        })
    }

    fn spawn<T: Send + 'static>(
        &self,
        work: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Download<T> {
        let (sender, receiver) = oneshot::channel();
        match &self.executor {
            Executor::Spawn(runtime) => {
                runtime.spawn(async move {
                    let _ = sender.send(work.await);
                });
            }
            #[cfg(test)]
            Executor::Inline(runtime) => {
                let _ = sender.send(runtime.block_on(work));
            }
        }
        Download(receiver)
    }

    async fn cached_file(&self, id: AttachmentId) -> Result<PathBuf> {
        let source = self
            .db
            .attachment_source(id)
            .await?
            .ok_or_else(|| anyhow!("the attachment is gone"))?;
        let folder = self.cache.join(id.0.to_string());
        let path = folder.join(safe_file_name(&source.attachment.name));
        if tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Ok(path);
        }
        let content = self.fetch(&source).await?;
        tokio::fs::create_dir_all(&folder)
            .await
            .with_context(|| format!("creating {}", folder.display()))?;
        // Complete or not at all: a half-written file is never reused.
        let partial = folder.join(".download");
        tokio::fs::write(&partial, &content).await?;
        tokio::fs::rename(&partial, &path).await?;
        mark_as_downloaded(&path);
        info!(
            "attachment downloaded: {} ({})",
            source.attachment.content_type,
            format_bytes(content.len() as u64)
        );
        Ok(path)
    }

    async fn fetch(&self, source: &AttachmentSource) -> Result<Vec<u8>> {
        let (Some(_), Some(mailbox), Some(uid), Some(section)) = (
            &self.fetcher,
            &source.mailbox,
            source.uid,
            &source.attachment.section,
        ) else {
            bail!(if self.fetcher.is_none() {
                "demo mail has no attachment content"
            } else {
                "the attachment is on the server only after the next sync; try again in a moment"
            });
        };
        let part = Part::Section {
            section: section.clone(),
            encoding: source.attachment.encoding.clone(),
        };
        self.request(mailbox.clone(), uid, part).await
    }

    async fn request(&self, mailbox: String, uid: u32, part: Part) -> Result<Vec<u8>> {
        let fetcher = self
            .fetcher
            .as_ref()
            .ok_or_else(|| anyhow!("demo mail has no server"))?;
        let (reply, answer) = oneshot::channel();
        fetcher
            .send(Request {
                mailbox,
                uid,
                part,
                reply,
            })
            .map_err(|_| anyhow!("downloads have stopped"))?;
        answer
            .await
            .map_err(|_| anyhow!("downloads have stopped"))?
    }
}

/// A download on its way (by default: of a file). Await
/// [`Download::result`] from any executor.
#[must_use = "a download reports its result, or why it failed"]
pub struct Download<T = PathBuf>(oneshot::Receiver<Result<T>>);

impl<T> Download<T> {
    pub async fn result(self) -> Result<T> {
        self.0
            .await
            .unwrap_or_else(|_| Err(anyhow!("downloads have stopped")))
    }
}

/// Serves download requests one after another on one connection, opened on
/// demand and closed after [`KEEP_OPEN`] without requests.
async fn fetch_parts(account: Account, mut requests: mpsc::UnboundedReceiver<Request>) {
    let mut open: Option<(Session, Option<String>)> = None;
    loop {
        let request = if open.is_some() {
            tokio::select! {
                request = requests.recv() => request,
                _ = tokio::time::sleep(KEEP_OPEN) => {
                    if let Some((mut session, _)) = open.take() {
                        let _ = tokio::time::timeout(Duration::from_secs(5), session.logout()).await;
                    }
                    continue;
                }
            }
        } else {
            requests.recv().await
        };
        let Some(request) = request else {
            return;
        };
        let result =
            tokio::time::timeout(DOWNLOAD_TIMEOUT, fetch_part(&account, &mut open, &request))
                .await
                .unwrap_or_else(|_| Err(anyhow!("the server took too long")));
        if let Err(error) = &result {
            warn!("download failed: {}", redact_error(error));
            // Start over with a fresh connection next time.
            open = None;
        }
        let _ = request.reply.send(result);
    }
}

async fn fetch_part(
    account: &Account,
    open: &mut Option<(Session, Option<String>)>,
    request: &Request,
) -> Result<Vec<u8>> {
    if open.is_none() {
        let client = connection::connect(&account.host, account.port, account.transport).await?;
        let session = match &account.oauth {
            Some(oauth) => {
                let oauth = oauth.clone();
                let token = tokio::task::spawn_blocking(move || oauth.access_token())
                    .await?
                    .map_err(|error| anyhow!("{error}"))?;
                let xoauth2 = crate::oauth::XOAuth2 {
                    user: account.username.clone(),
                    token,
                };
                client
                    .authenticate("XOAUTH2", xoauth2)
                    .await
                    .map_err(|(error, _)| error)?
            }
            None => {
                let credentials = Credentials::imap(&account.username, &account.host);
                let password = tokio::task::spawn_blocking(move || credentials.get())
                    .await??
                    .ok_or_else(|| anyhow!("not signed in yet"))?;
                client
                    .login(&account.username, &password)
                    .await
                    .map_err(|(error, _)| error)?
            }
        };
        *open = Some((session, None));
    }
    let (session, selected) = open.as_mut().expect("opened above");
    if selected.as_deref() != Some(request.mailbox.as_str()) {
        session.examine(&request.mailbox).await?;
        *selected = Some(request.mailbox.clone());
    }
    let query = match &request.part {
        Part::Section { section, .. } => format!("(UID BODY.PEEK[{section}])"),
        Part::Message => format!("(UID BODY.PEEK[]<0.{MAX_MESSAGE_BYTES}>)"),
    };
    let fetches: Vec<Fetch> = session
        .uid_fetch(request.uid.to_string(), &query)
        .await?
        .try_collect()
        .await?;
    let gone = || anyhow!("the server didn't send it (deleted meanwhile?)");
    match &request.part {
        Part::Section { section, encoding } => {
            let path = SectionPath::Part(
                section
                    .split('.')
                    .map(|number| number.parse().map_err(|_| anyhow!("bad part number")))
                    .collect::<Result<_>>()?,
                None,
            );
            let raw = fetches
                .iter()
                .find_map(|fetch| fetch.section(&path))
                .ok_or_else(gone)?;
            decode(raw, encoding)
        }
        Part::Message => fetches
            .iter()
            .find_map(|fetch| fetch.body())
            .map(<[u8]>::to_vec)
            .ok_or_else(gone),
    }
}

/// Undoes the transfer encoding.
fn decode(raw: &[u8], encoding: &str) -> Result<Vec<u8>> {
    match encoding {
        "base64" => {
            let compact: Vec<u8> = raw
                .iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            let lenient = base64::engine::GeneralPurpose::new(
                &base64::alphabet::STANDARD,
                base64::engine::GeneralPurposeConfig::new()
                    .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
            );
            lenient.decode(compact).context("decoding base64")
        }
        "quoted-printable" => quoted_printable::decode(raw, quoted_printable::ParseMode::Robust)
            .context("decoding quoted-printable"),
        _ => Ok(raw.to_vec()),
    }
}

/// Marks a file as downloaded from the internet (Windows: zone 3).
fn mark_as_downloaded(path: &Path) {
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    #[cfg(not(windows))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_are_undone() {
        assert_eq!(
            decode(b"JVBERi0x\r\nLjQK", "base64").unwrap(),
            b"%PDF-1.4\n"
        );
        assert_eq!(
            decode(b"SGk", "base64").unwrap(),
            b"Hi",
            "padding may be missing"
        );
        assert_eq!(
            decode(b"Gr=C3=BC=C3=9Fe=\r\n!", "quoted-printable").unwrap(),
            "Grüße!".as_bytes()
        );
        assert_eq!(decode(b"plain", "7bit").unwrap(), b"plain");
    }
}
