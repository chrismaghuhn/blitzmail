//! A tiny IMAP server for the sync tests: just enough of RFC 3501, plus IDLE,
//! MOVE, SPECIAL-USE and APPEND, for BlitzMail's client. Plain TCP on
//! localhost. As Gmail, it also has labels (X-GM-EXT-1): a mailbox marked
//! `\All` holds every message with its labels, and moving a message there
//! takes the label of its old mailbox away instead of copying it.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

pub struct FakeServer {
    pub port: u16,
    state: Arc<Mutex<ServerState>>,
    changes: Arc<Notify>,
}

/// How a Gmail server answers searches by label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelSearch {
    Works,
    /// `BAD`, as from a server that doesn't know the search key.
    Refused,
    /// Takes the search but ignores the labels in it.
    Ignored,
}

pub struct ServerState {
    pub password: String,
    pub mailboxes: Vec<FakeMailbox>,
    /// Set for a Gmail server.
    pub gmail: Option<LabelSearch>,
    /// Every download of message bodies: mailbox and uids, in order.
    pub fetched: Vec<(String, Vec<u32>)>,
    /// Connections waiting in IDLE right now.
    pub idling: usize,
    /// How many single parts (attachments) were downloaded.
    pub parts_fetched: usize,
    /// Bumped on every change "by another client"; IDLE reports it.
    version: u64,
}

pub struct FakeMailbox {
    pub name: String,
    pub special_use: Option<&'static str>,
    pub uid_validity: u32,
    pub next_uid: u32,
    pub messages: Vec<FakeMessage>,
}

#[derive(Clone, Debug)]
pub struct FakeMessage {
    pub uid: u32,
    pub flags: BTreeSet<String>,
    /// Gmail labels, like `\Inbox` or `Reisen`.
    pub labels: BTreeSet<String>,
    pub raw: String,
    /// The BODYSTRUCTURE to report; a plain text one if `None`.
    pub structure: Option<String>,
    /// Parts by number ("2"), as sent (encoded), for `BODY[2]`.
    pub parts: Vec<(String, String)>,
}

impl FakeMailbox {
    pub fn new(name: &str, special_use: Option<&'static str>) -> Self {
        Self {
            name: name.into(),
            special_use,
            uid_validity: 1,
            next_uid: 1,
            messages: Vec::new(),
        }
    }

    pub fn with(mut self, messages: &[(String, &[&str])]) -> Self {
        for (raw, flags) in messages {
            self.add(raw.clone(), flags);
        }
        self
    }

    pub fn add(&mut self, raw: String, flags: &[&str]) -> u32 {
        self.add_labeled(raw, flags, &[])
    }

    pub fn add_labeled(&mut self, raw: String, flags: &[&str], labels: &[&str]) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.messages.push(FakeMessage {
            uid,
            flags: flags.iter().map(|flag| flag.to_string()).collect(),
            labels: labels.iter().map(|label| label.to_string()).collect(),
            raw,
            structure: None,
            parts: Vec::new(),
        });
        uid
    }

    /// Adds a message with attachments: its BODYSTRUCTURE and its parts.
    pub fn add_with_parts(&mut self, raw: String, structure: &str, parts: &[(&str, &str)]) -> u32 {
        let uid = self.add(raw, &[]);
        let message = self.messages.last_mut().unwrap();
        message.structure = Some(structure.into());
        message.parts = parts
            .iter()
            .map(|(section, content)| (section.to_string(), content.to_string()))
            .collect();
        uid
    }

    pub fn subjects(&self) -> Vec<String> {
        self.messages
            .iter()
            .filter_map(|message| {
                message
                    .raw
                    .lines()
                    .find_map(|line| line.strip_prefix("Subject: "))
                    .map(str::to_string)
            })
            .collect()
    }
}

impl ServerState {
    pub fn mailbox(&mut self, name: &str) -> &mut FakeMailbox {
        self.mailboxes
            .iter_mut()
            .find(|mailbox| mailbox.name == name)
            .unwrap_or_else(|| panic!("no mailbox {name}"))
    }
}

impl FakeServer {
    pub async fn start(password: &str, mailboxes: Vec<FakeMailbox>) -> Self {
        Self::launch(password, mailboxes, None).await
    }

    pub async fn start_gmail(
        password: &str,
        mailboxes: Vec<FakeMailbox>,
        label_search: LabelSearch,
    ) -> Self {
        Self::launch(password, mailboxes, Some(label_search)).await
    }

    async fn launch(
        password: &str,
        mailboxes: Vec<FakeMailbox>,
        gmail: Option<LabelSearch>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(ServerState {
            password: password.into(),
            mailboxes,
            gmail,
            fetched: Vec::new(),
            idling: 0,
            parts_fetched: 0,
            version: 0,
        }));
        let changes = Arc::new(Notify::new());
        let (accept_state, accept_changes) = (state.clone(), changes.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, accept_state.clone(), accept_changes.clone()));
            }
        });
        Self {
            port,
            state,
            changes,
        }
    }

    /// Changes the server as another client would; connections in IDLE hear
    /// about it.
    pub fn change<R>(&self, change: impl FnOnce(&mut ServerState) -> R) -> R {
        let result = {
            let mut state = self.state.lock().unwrap();
            state.version += 1;
            change(&mut state)
        };
        self.changes.notify_waiters();
        result
    }

    pub fn read<R>(&self, read: impl FnOnce(&ServerState) -> R) -> R {
        read(&self.state.lock().unwrap())
    }
}

async fn serve(stream: TcpStream, state: Arc<Mutex<ServerState>>, changes: Arc<Notify>) {
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    let greeting = "* OK [CAPABILITY IMAP4rev1 IDLE MOVE SPECIAL-USE] fake IMAP ready\r\n";
    if write.write_all(greeting.as_bytes()).await.is_err() {
        return;
    }
    let mut selected: Option<String> = None;
    let mut seen_version = 0;

    while let Ok(Some(line)) = lines.next_line().await {
        let words = tokens(line.trim_end_matches('\r'));
        let Some(tag) = words.first().cloned() else {
            continue;
        };
        let mut command = words
            .get(1)
            .map(|word| word.to_uppercase())
            .unwrap_or_default();
        let mut args = words.get(2..).unwrap_or_default().to_vec();
        if command == "UID" && !args.is_empty() {
            command = format!("UID {}", args.remove(0).to_uppercase());
        }

        if command == "IDLE" {
            if write.write_all(b"+ idling\r\n").await.is_err() {
                return;
            }
            state.lock().unwrap().idling += 1;
            let idle_ended = loop {
                let notified = changes.notified();
                let (version, exists) = {
                    let state = state.lock().unwrap();
                    let exists = selected
                        .as_ref()
                        .and_then(|name| state.mailboxes.iter().find(|m| &m.name == name))
                        .map_or(0, |mailbox| mailbox.messages.len());
                    (state.version, exists)
                };
                if version != seen_version {
                    seen_version = version;
                    let update = format!("* {exists} EXISTS\r\n");
                    if write.write_all(update.as_bytes()).await.is_err() {
                        break false;
                    }
                }
                tokio::select! {
                    line = lines.next_line() => match line {
                        Ok(Some(_done)) => break true,
                        _ => break false,
                    },
                    _ = notified => {}
                }
            };
            state.lock().unwrap().idling -= 1;
            if !idle_ended {
                return;
            }
            let done = format!("{tag} OK IDLE terminated\r\n");
            if write.write_all(done.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }

        if command == "AUTHENTICATE" {
            // XOAUTH2: the initial response comes after a continuation.
            if write.write_all(b"+ \r\n").await.is_err() {
                return;
            }
            let Ok(Some(response)) = lines.next_line().await else {
                return;
            };
            use base64::Engine as _;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(response.trim())
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let token = decoded
                .split('\x01')
                .find_map(|part| part.strip_prefix("auth=Bearer "))
                .unwrap_or_default()
                .to_string();
            let reply = if args
                .first()
                .map(|kind| kind.eq_ignore_ascii_case("XOAUTH2"))
                == Some(true)
                && token == state.lock().unwrap().password
            {
                format!("{tag} OK AUTHENTICATE completed\r\n")
            } else {
                format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n")
            };
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }

        if command == "APPEND" {
            // APPEND mailbox [(flags)] {size}, then the message as a literal.
            let size: usize = args
                .last()
                .and_then(|literal| literal.strip_prefix('{')?.strip_suffix('}')?.parse().ok())
                .unwrap_or(0);
            if write
                .write_all(b"+ Ready for literal data\r\n")
                .await
                .is_err()
            {
                return;
            }
            let mut raw = vec![0; size];
            // The line break that ends the command follows; it reads as an empty line.
            if lines.get_mut().read_exact(&mut raw).await.is_err() {
                return;
            }
            let name = args.first().cloned().unwrap_or_default();
            let flags: Vec<String> = args
                .get(1)
                .filter(|list| list.starts_with('('))
                .map(|list| {
                    list.trim_matches(|c| c == '(' || c == ')')
                        .split_whitespace()
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let reply = {
                let mut state = state.lock().unwrap();
                match state.mailboxes.iter_mut().find(|m| m.name == name) {
                    Some(mailbox) => {
                        let flags: Vec<&str> = flags.iter().map(String::as_str).collect();
                        let uid = mailbox.add(String::from_utf8_lossy(&raw).into_owned(), &flags);
                        format!(
                            "{tag} OK [APPENDUID {} {uid}] APPEND completed\r\n",
                            mailbox.uid_validity
                        )
                    }
                    None => format!("{tag} NO [TRYCREATE] No such mailbox\r\n"),
                }
            };
            if write.write_all(reply.as_bytes()).await.is_err() {
                return;
            }
            continue;
        }

        let reply = {
            let mut state = state.lock().unwrap();
            let reply = respond(&mut state, &mut selected, &tag, &command, &args);
            seen_version = state.version;
            reply
        };
        if write.write_all(reply.as_bytes()).await.is_err() || command == "LOGOUT" {
            return;
        }
    }
}

fn respond(
    state: &mut ServerState,
    selected: &mut Option<String>,
    tag: &str,
    command: &str,
    args: &[String],
) -> String {
    let ok = |text: &str| format!("{tag} OK {text}\r\n");
    match command {
        "CAPABILITY" => format!(
            "* CAPABILITY IMAP4rev1 IDLE MOVE SPECIAL-USE{}\r\n{}",
            if state.gmail.is_some() {
                " X-GM-EXT-1"
            } else {
                ""
            },
            ok("CAPABILITY completed")
        ),
        "LOGIN" => match args.get(1) {
            Some(password) if *password == state.password => ok("LOGIN completed"),
            _ => format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n"),
        },
        "LIST" => {
            let mut reply = String::new();
            for mailbox in &state.mailboxes {
                let special_use = mailbox
                    .special_use
                    .map(|flag| format!(" {flag}"))
                    .unwrap_or_default();
                reply += &format!(
                    "* LIST (\\HasNoChildren{special_use}) \"/\" \"{}\"\r\n",
                    mailbox.name
                );
            }
            reply + &ok("LIST completed")
        }
        "SELECT" | "EXAMINE" => {
            let name = args.first().cloned().unwrap_or_default();
            let Some(mailbox) = state.mailboxes.iter().find(|m| m.name == name) else {
                return format!("{tag} NO Mailbox doesn't exist\r\n");
            };
            *selected = Some(name);
            format!(
                "* FLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)\r\n\
                 * {} EXISTS\r\n* 0 RECENT\r\n\
                 * OK [UIDVALIDITY {}] UIDs valid\r\n\
                 * OK [UIDNEXT {}] Predicted next UID\r\n{}",
                mailbox.messages.len(),
                mailbox.uid_validity,
                mailbox.next_uid,
                ok("[READ-WRITE] SELECT completed")
            )
        }
        "CREATE" => {
            let name = args.first().cloned().unwrap_or_default();
            state.mailboxes.push(FakeMailbox::new(&name, None));
            ok("CREATE completed")
        }
        "NOOP" => ok("NOOP completed"),
        "LOGOUT" => format!("* BYE Logging out\r\n{}", ok("LOGOUT completed")),
        _ => {
            let Some(name) = selected.clone() else {
                return format!("{tag} BAD No mailbox selected\r\n");
            };
            let set = args.first().map(|set| parse_set(set)).unwrap_or_default();
            match command {
                "UID SEARCH" => {
                    // ALL, NOT DRAFT and (as Gmail) NOT X-GM-LABELS <label>.
                    let gmail = state.gmail;
                    let (mut without_labels, mut without_drafts) = (Vec::new(), false);
                    let mut ix = 0;
                    while ix < args.len() {
                        let next = args.get(ix + 1).map(|word| word.to_uppercase());
                        match (args[ix].to_uppercase().as_str(), next.as_deref()) {
                            ("ALL", _) => ix += 1,
                            ("NOT", Some("DRAFT")) => {
                                without_drafts = true;
                                ix += 2;
                            }
                            ("NOT", Some("X-GM-LABELS")) if gmail.is_some() => {
                                match gmail {
                                    Some(LabelSearch::Refused) => {
                                        return format!("{tag} BAD Unknown search key\r\n");
                                    }
                                    Some(LabelSearch::Ignored) => {}
                                    _ => without_labels
                                        .push(args.get(ix + 2).cloned().unwrap_or_default()),
                                }
                                ix += 3;
                            }
                            _ => return format!("{tag} BAD Unsupported search\r\n"),
                        }
                    }
                    let uids: Vec<String> = state
                        .mailbox(&name)
                        .messages
                        .iter()
                        .filter(|message| !(without_drafts && message.flags.contains("\\Draft")))
                        .filter(|message| {
                            !without_labels
                                .iter()
                                .any(|label| message.labels.contains(label))
                        })
                        .map(|message| message.uid.to_string())
                        .collect();
                    format!("* SEARCH {}\r\n{}", uids.join(" "), ok("SEARCH completed"))
                        .replace("* SEARCH \r\n", "* SEARCH\r\n")
                }
                "UID FETCH" => {
                    // UID, FLAGS, X-GM-LABELS, INTERNALDATE, BODYSTRUCTURE,
                    // BODY.PEEK[]<0.n> (the whole message) and BODY.PEEK[n].
                    let items = args.get(1).cloned().unwrap_or_default().to_uppercase();
                    let whole = items.contains("BODY.PEEK[]") || items.contains("BODY[]");
                    let part = items
                        .split("BODY.PEEK[")
                        .nth(1)
                        .and_then(|rest| rest.split_once(']'))
                        .map(|(section, _)| section.to_string())
                        .filter(|section| !section.is_empty());
                    if part.is_some() {
                        state.parts_fetched += 1;
                    }
                    if whole {
                        let uids = state
                            .mailbox(&name)
                            .messages
                            .iter()
                            .map(|message| message.uid)
                            .filter(|&uid| set.contains(uid))
                            .collect();
                        state.fetched.push((name.clone(), uids));
                    }
                    let mut reply = String::new();
                    for (index, message) in state.mailbox(&name).messages.iter().enumerate() {
                        if !set.contains(message.uid) {
                            continue;
                        }
                        let mut attributes = vec![format!("UID {}", message.uid)];
                        if items.contains("FLAGS") {
                            let flags: Vec<&str> =
                                message.flags.iter().map(String::as_str).collect();
                            attributes.push(format!("FLAGS ({})", flags.join(" ")));
                        }
                        if items.contains("X-GM-LABELS") {
                            let labels: Vec<String> = message
                                .labels
                                .iter()
                                .map(|label| {
                                    if label.starts_with('\\') {
                                        label.clone()
                                    } else {
                                        format!("\"{label}\"")
                                    }
                                })
                                .collect();
                            attributes.push(format!("X-GM-LABELS ({})", labels.join(" ")));
                        }
                        if items.contains("INTERNALDATE") {
                            attributes.push("INTERNALDATE \"11-Dec-2026 10:30:00 +0100\"".into());
                        }
                        if items.contains("BODYSTRUCTURE") {
                            let structure = message.structure.clone().unwrap_or_else(|| {
                                format!(
                                    "(\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" {} {} NIL NIL NIL)",
                                    message.raw.len(),
                                    message.raw.lines().count()
                                )
                            });
                            attributes.push(format!("BODYSTRUCTURE {structure}"));
                        }
                        if whole {
                            attributes.push(format!(
                                "BODY[]<0> {{{}}}\r\n{}",
                                message.raw.len(),
                                message.raw
                            ));
                        }
                        if let Some(section) = &part {
                            let header = message
                                .raw
                                .split_once("\r\n\r\n")
                                .map_or(message.raw.as_str(), |(header, _)| header);
                            let header = format!("{header}\r\n\r\n");
                            let content = if section == "HEADER" {
                                header.as_str()
                            } else {
                                message
                                    .parts
                                    .iter()
                                    .find(|(number, _)| number == section)
                                    .map_or("", |(_, content)| content.as_str())
                            };
                            attributes.push(format!(
                                "BODY[{section}] {{{}}}\r\n{content}",
                                content.len()
                            ));
                        }
                        reply += &format!("* {} FETCH ({})\r\n", index + 1, attributes.join(" "));
                    }
                    reply + &ok("FETCH completed")
                }
                "UID STORE" => {
                    let item = args.get(1).cloned().unwrap_or_default().to_uppercase();
                    let flags: Vec<String> = args
                        .get(2)
                        .map(|list| {
                            list.trim_matches(|c| c == '(' || c == ')')
                                .split_whitespace()
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    for message in &mut state.mailbox(&name).messages {
                        if set.contains(message.uid) {
                            for flag in &flags {
                                if item.starts_with('+') {
                                    message.flags.insert(flag.clone());
                                } else if item.starts_with('-') {
                                    message.flags.remove(flag);
                                }
                            }
                        }
                    }
                    ok("STORE completed")
                }
                "UID MOVE" => {
                    let target = args.get(1).cloned().unwrap_or_default();
                    // Gmail: All Mail has the message already; moving there
                    // takes away the label of the mailbox it came from.
                    let gmail_all_mail = state.gmail.is_some()
                        && state.mailbox(&target).special_use == Some("\\All");
                    let source_label = if name.eq_ignore_ascii_case("INBOX") {
                        "\\Inbox".to_string()
                    } else if state.mailbox(&name).special_use == Some("\\Sent") {
                        "\\Sent".to_string()
                    } else {
                        name.clone()
                    };
                    let source = state.mailbox(&name);
                    let mut expunged = Vec::new();
                    let mut moved = Vec::new();
                    for (index, message) in source.messages.iter().enumerate() {
                        if set.contains(message.uid) {
                            expunged.push(index + 1);
                            moved.push(message.clone());
                        }
                    }
                    source.messages.retain(|message| !set.contains(message.uid));
                    let (validity, mut source_uids, mut target_uids) =
                        (state.mailbox(&target).uid_validity, Vec::new(), Vec::new());
                    for message in moved {
                        let flags: Vec<&str> = message.flags.iter().map(String::as_str).collect();
                        source_uids.push(message.uid.to_string());
                        let target = state.mailbox(&target);
                        if gmail_all_mail
                            && let Some(existing) = target
                                .messages
                                .iter_mut()
                                .find(|copy| copy.raw == message.raw)
                        {
                            existing.labels.remove(&source_label);
                            target_uids.push(existing.uid.to_string());
                            continue;
                        }
                        target_uids.push(target.add(message.raw, &flags).to_string());
                    }
                    let mut reply = format!(
                        "* OK [COPYUID {validity} {} {}] Moved\r\n",
                        source_uids.join(","),
                        target_uids.join(",")
                    );
                    for seq in expunged.iter().rev() {
                        reply += &format!("* {seq} EXPUNGE\r\n");
                    }
                    reply + &ok("MOVE completed")
                }
                _ => format!("{tag} BAD Unknown command\r\n"),
            }
        }
    }
}

/// A UID set like `1:3,7`.
#[derive(Default)]
struct UidSet(Vec<(u32, u32)>);

impl UidSet {
    fn contains(&self, uid: u32) -> bool {
        self.0
            .iter()
            .any(|&(start, end)| (start..=end).contains(&uid))
    }
}

fn parse_set(set: &str) -> UidSet {
    let number = |text: &str| {
        if text == "*" {
            u32::MAX
        } else {
            text.parse().unwrap_or(0)
        }
    };
    UidSet(
        set.split(',')
            .map(|part| match part.split_once(':') {
                Some((start, end)) => (number(start), number(end)),
                None => (number(part), number(part)),
            })
            .collect(),
    )
}

/// Splits a command line into words. Quoted strings lose their quotes and
/// escapes; parenthesised lists stay together.
fn tokens(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let (mut quoted, mut escaped, mut depth) = (false, false, 0);
    for c in line.chars() {
        if quoted {
            if escaped {
                word.push(c);
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                quoted = false;
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            '(' => {
                depth += 1;
                word.push(c);
            }
            ')' => {
                depth -= 1;
                word.push(c);
            }
            ' ' if depth == 0 => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}
