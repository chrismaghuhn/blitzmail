# BlitzMail

A fast, local-first, keyboard-driven email client written in Rust with
[GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), the
GPU-accelerated UI framework behind the Zed editor.

> **Status: MVP plus daily basics, attachments, HTML mail, conversations, an
> outbox (undo send, send later, offline sending, drafts), inbox-zero tools
> (snooze, reminders, split inbox, safe unsubscribing), several accounts and
> OAuth2 sign-in.** IMAP sync with
> IDLE into a local SQLite cache with FTS5 full-text search and search
> operators; reading, archiving, deleting, stars and undo go back to the
> server. Writing, replying and forwarding in a compose dialog, sent over SMTP
> with a copy in the server's Sent mailbox. Attachments are listed, previewed
> (images), opened and saved on demand, and attached by dialog or drag and
> drop. HTML mail is shown by BlitzMail's own renderer in the dark theme, with
> remote images blocked, trackers removed and misleading links flagged. Every
> action is also in a command palette. Passwords live in the OS keychain.

## Run

```sh
cargo run --release                           # demo mode unless a config file exists
cargo run --release -- --mock-count 50000     # regenerate the demo cache with 50k mails
cargo run --release -- --help                 # options and the paths on this machine
cargo test                                    # unit, database, sync, SMTP and headless UI tests
cargo test -- --ignored --nocapture tls_      # TLS against real servers (needs network)
```

Requirements:

- Rust 1.100, pinned in `rust-toolchain.toml` to match the Zed release that GPUI
  is pinned to (`v1.32.0`). rustup picks it up automatically.
- Windows: Visual Studio Build Tools (C++ workload) and the Windows SDK; GPUI
  compiles its DirectX shaders with `fxc.exe`.
- Windows: keep the project path short. The MSVC linker fails with `LNK1104`
  once paths inside `target/` exceed 260 characters; point `CARGO_TARGET_DIR`
  at a short directory if needed.
- macOS and Linux: not tested yet; see Zed's build docs for platform packages.

## Configuration and data

Copy [`config.example.toml`](config.example.toml) to the config location and
fill in your account; `--config <file>` overrides the location. Passwords never
go into the file: on first start BlitzMail asks for the IMAP password and,
once the server accepts it, keeps it in the Windows Credential Manager, the
macOS Keychain or the Secret Service. Sending uses the same password when the
SMTP login is the same; otherwise the compose dialog asks for the SMTP password
once and keeps it too.

| | Windows | macOS | Linux |
| --- | --- | --- | --- |
| config | `%APPDATA%\BlitzMail\config.toml` | `~/Library/Application Support/BlitzMail/config.toml` | `~/.config/blitzmail/config.toml` |
| data (`--data-dir`) | `%LOCALAPPDATA%\BlitzMail` | `~/Library/Application Support/BlitzMail` | `~/.local/share/blitzmail` |

- **Account mode** (a valid config file exists): the UI shows `mail.sqlite`,
  which the sync engine fills from the server.
- **Demo mode** (no config file, an invalid one, or `--demo`): the UI shows
  `demo.sqlite`, generated on first start. Archived mails and read flags
  persist across restarts; `--mock-count <n>` regenerates it. "Sending" only
  files the message in the local Sent folder: nothing leaves the machine.
- `--background` opens the window without taking the keyboard focus, e.g. when
  BlitzMail is started at login.

## Accounts and OAuth2

- **Several accounts:** list them as `[[accounts]]` blocks in config.toml
  (see config.example.toml); the single-account format keeps working. The
  sidebar lists them with their unread inbox mail; a click or `g n` / `g p`
  switches. Every account syncs, sends and wakes its snoozes in the
  background, each with a cache of its own (`mail-<address>.sqlite`; the
  `mail.sqlite` of earlier versions stays with its account, which a marker in
  the file remembers, so reordering accounts mixes nothing up).
- **OAuth2** (`[oauth]` or `oauth = {…}` per account): BlitzMail opens the
  provider's sign-in page in your browser (authorization code flow with PKCE,
  answer to a loopback address on 127.0.0.1, as for installed apps). It never
  sees the password; the refresh token goes into the OS keychain, access
  tokens are renewed in memory. IMAP and SMTP sign in with XOAUTH2. When the
  provider revokes the sign-in, the dialog asks you to sign in again.
- An OAuth client of your own is needed, registered as a desktop app:
  - **Google:** Google Cloud Console → APIs & Services → enable the Gmail API,
    set up the OAuth consent screen (type External, publishing status Testing,
    add your address as test user), then Credentials → Create credentials →
    OAuth client ID → Desktop app. Put its client ID and secret into
    `[oauth]` with `provider = "google"`.
  - **Microsoft 365 / Outlook.com:** Microsoft Entra admin center → App
    registrations → New registration (accounts in any organizational directory
    and personal Microsoft accounts), platform "Mobile and desktop
    applications" with redirect URI `http://localhost`, API permissions
    IMAP.AccessAsUser.All, SMTP.Send and offline_access. Put its client ID into
    `[oauth]` with `provider = "microsoft"` (no secret).
  - Other providers: give `auth_url`, `token_url` and `scope` yourself.

## IMAP sync

- Folders: Inbox, plus Sent, Archive and Trash found by their special-use
  flags or common names (also German ones like "Gesendet", "Papierkorb").
  Without an archive mailbox, the first archive creates one named "Archive".
- Mail downloads newest first, in rounds of 200 per folder: the list fills
  from the top while a big mailbox is still loading, and between rounds new
  inbox mail and your own changes get through. At most 256 KB of each message
  are fetched: the text, not large attachments.
- At most 1 GB is downloaded per day (UTC), counted across restarts.
  Providers lock accounts that download too much over IMAP (Gmail: about
  2.5 GB a day). Once the limit is reached, new inbox mail still arrives and
  older mail continues the next day; the status bar says how much is left.
- Read flags of the newest 500 mails per folder are refreshed; mails deleted
  on the server disappear. The inbox is watched with IDLE; every folder is
  synced every 10 minutes.
- Reading and archiving apply locally at once and are sent to the server
  (`UID STORE \Seen`, `UID MOVE`) right after; until then the server's state
  cannot overwrite them.
- Sign-in uses the password: Gmail needs an app password (with 2-step
  verification), GMX and web.de need IMAP access switched on. Microsoft
  accounts (Outlook.com, Microsoft 365) require OAuth2, which is not supported
  yet.
- Gmail: Archive is "All Mail" without what Inbox, Sent and Drafts show,
  found by Gmail's labels: what Gmail calls archived, each mail once.
  Archiving takes the inbox label away. Should the server not take the label
  search, Archive shows all of "All Mail" and the log says why. Sent mail is
  not archived anywhere: at Gmail that would take its "sent" label away.

## Diagnostic log

`blitzmail.log` in the data folder records what the sync and sending did:
connections, sign-ins, how mailboxes were mapped, per-folder counts and
volumes, the outbox, IDLE, startup errors and panics, each error with the
server's answer. It holds no passwords, no mail content and no addresses
(server texts are redacted, the home folder shows as `~`), so it can be
shared when something goes wrong. Past 5 MB it starts over, keeping the
previous file as `blitzmail.old.log`.

## Writing mail

- `c` writes a new message, `r` replies to the sender (or the Reply-To
  address), `a` replies to everyone on the mail except you, `f` forwards it.
  Replies quote the original below an "On …, … wrote:" line, with the cursor
  above it, and carry `In-Reply-To`/`References` so they stay in their thread.
- Recipients are typed as `Name <address>` or plain addresses, separated by
  commas or semicolons; a wrong entry is named before anything is sent.
- Messages go out as plain text (UTF-8) over SMTP, with TLS from the first
  byte (port 465) or STARTTLS (587), certificates checked by the OS like for
  IMAP. The machine's name stays out of the message (greeting and Message-ID
  don't use it); what the provider's server adds is up to the provider.
- Sent mail shows in Sent right away. Its copy for the server's Sent mailbox
  is uploaded by the sync engine (IMAP `APPEND`, "Sent" is created if missing)
  and recognised by its Message-ID, so it is never listed twice. Gmail files
  sent mail by itself; BlitzMail skips the copy there.
- Sending puts the message into the **outbox**, a queue in the local cache:
  it waits 10 seconds, and `z` in that time takes it back into the dialog
  ("undo send"). `Ctrl+Shift+Enter` or "Later…" offers to send it later (in an
  hour, this evening, tomorrow morning, Monday morning).
- Without a connection (or when the server can't take it right now) the
  message stays in the outbox and tries again: after 30 seconds, then
  doubling up to every 15 minutes. Refused messages wait there with the
  reason; when the server wanted a password, the dialog comes back with a
  password field and sends directly. The outbox survives quitting.
- What you write is saved as a **draft** while you type (after a short
  pause): closing BlitzMail loses nothing. Esc on an unchanged draft closes
  it and keeps it; discarding (Esc twice) deletes it; sending removes it.
- `g o` (or "Outbox" in the sidebar) lists drafts and waiting messages: click
  one to edit it (it leaves the queue meanwhile), "Send now", or "Delete".
- Mistakes in the draft (a recipient that isn't an address, attachments over
  25 MB) are named in the dialog before anything is queued.

## Inbox zero

- **Snooze** (`h`): the conversation leaves the inbox until a time you pick
  (in 3 hours, this evening, tomorrow morning, Monday morning, in a week) and
  then comes back on top, unread. `z` undoes it; `g h` (or `is:snoozed`)
  lists what is snoozed. A new mail in the conversation wakes it early.
- **Remind me if no reply** (`Shift+H`): if nobody but you writes in the
  conversation by then (tomorrow, in 3 days, a week, two weeks), it comes
  back to the top of the inbox; archived mail moves back. A conversation
  that only lives in Sent shows in the inbox with "No reply" until `e`
  marks it done.
- Snoozes and reminders are local: the server keeps the mail where it was
  (other mail apps still see it in the inbox). Due ones are looked for at
  start and once a minute.
- **Split inbox**: the inbox shows "Important" (mail from people), with tabs
  for "Newsletters" (mail with mailing-list headers) and "Everything"; `Tab`
  switches, each tab counts its unread mail. Search operators `is:personal`
  and `is:newsletter` do the same anywhere.
- **Unsubscribe** (`Ctrl+U`): from the list's `List-Unsubscribe` header.
  One-click unsubscribing (RFC 8058, an HTTPS POST) only happens when the
  headers carry a DKIM signature of the sender's domain that your own mail
  server verified (its topmost `Authentication-Results`): otherwise anyone
  could make BlitzMail post to any address. Without that, the list's
  unsubscribe address gets a mail through the outbox (`z` takes it back), or
  its web page opens in the browser. The newsletter is archived.
- List headers of mail cached by older versions are fetched by the sync in
  rounds (header blocks only, a few kilobytes per mail).

## Conversations

- Mails that belong together are one row in the list: replies (by their
  `References`/`In-Reply-To` headers, in whatever order they arrive) and
  copies of the same message (same Message-ID, e.g. in Sent and the archive).
  The row shows the conversation's newest mail in the folder, a count of its
  messages, a dot if any is unread and a star if any is starred.
- Reading a row reads the whole conversation; `u` marks it unread again;
  `s` stars its newest mail or takes every star away; `e` and `#` move all of
  its mails in this folder (your answers stay in Sent). `z` undoes each of
  these for the whole conversation.
- The reading pane shows the other messages of the conversation (from every
  folder but Trash) in order around the selected one, collapsed to a line;
  a click opens one with its text, links working.
- Search finds a conversation by any of its mails. Mail cached by older
  versions is grouped once, in the background, at the first start. The demo
  groups mails with the same subject, having no reply headers.

## Reading HTML mail

- HTML mail is drawn by BlitzMail itself (no browser engine): paragraphs,
  headings, bold/italic/underline, links, lists, quotes, data tables as grids,
  colored boxes and buttons, images. Layout tables, which most newsletters are
  built from, are read cell by cell, which suits a narrow pane. CSS from
  `style` attributes and `<style>` sheets is applied where it matters
  (hidden parts, colors, weights, alignment, sizes); `@media` rules are
  skipped, scripts, forms and frames never run or show.
- Colors made for white paper are adapted to the dark theme: dark text turns
  light, light backgrounds become dark tints of their hue, strong colors
  (buttons, logos) stay. "Original colors" (command palette) shows the mail's
  own colors on white instead.
- **Privacy:** remote images are blocked; a bar above the text says how many,
  and how many tracking pixels were removed (1×1 images and typical
  open-tracking addresses: never loaded, not even after "Load images").
  `i` (or "Load images") loads this mail's images; "Always for this sender"
  remembers the sender. Images are fetched without cookies or referrer and
  cached by address. Images attached to the mail (`cid:`) and inline
  (`data:`) ones show right away: they tell no one anything.
- **Links:** the address of the link under the mouse shows in the pane's
  corner. A link whose text names another site than it goes to
  ("www.your-bank.com" leading elsewhere) is flagged in red and opens only on
  a second click, after a warning. `mailto:` links open a new message.
- Text can be selected with the mouse (across paragraphs; double click: a
  word, triple click: a paragraph), `Ctrl+A` selects all, `Ctrl+C` copies
  (the selection, or everything when nothing is selected).
- "Show original in browser" (command palette) opens the mail's HTML in the
  default browser behind a Content-Security-Policy that blocks scripts, remote
  content and form submissions; the file carries the "from the internet" mark.
- Mail cached by earlier versions gets its HTML from the server the first
  time it is opened (one small download on the attachment connection).
  Plain-text mail goes through the same renderer: quotes (`>`) become quote
  blocks, web and mail addresses become links.

## Attachments

- The list marks mail with attachments with a paperclip; the reading pane
  lists them under the header, with type, name and size. Images in the text
  (`Content-ID`) are listed apart, under "In the text".
- The sync learns which attachments a mail has from the server's
  `BODYSTRUCTURE` and downloads none of them. A click downloads one (on an
  IMAP connection of its own, so the sync never waits) into a cache folder,
  `attachments/` in the data folder, and opens it with the system's default
  program; `↓` saves it, "Save all" saves all of them into a folder, without
  overwriting files there. Images of the selected mail are downloaded at once
  and shown as previews: they come from the mail itself, so this tells no
  sender anything.
- Programs and scripts (`.exe`, `.msi`, `.bat`, `.ps1`, `.js`, `.lnk`, `.iso`
  and similar) are never opened, only saved on request. Web pages (`.html`,
  `.svg`, `.mht`) open in the browser only on a second click, after a warning:
  a page from a mail can pose as a sign-in page. Downloaded and saved files
  carry the Windows "from the internet" mark (Mark of the Web), so Office opens
  them in Protected View and SmartScreen checks programs. File names from mails
  are made safe (no folders, no reserved names or characters).
- Writing: `Ctrl+Shift+A` or "Attach…" picks files, or drop them on the
  dialog; `×` removes one. A forward carries the original's attachments (not
  the images in its text), downloaded when it is sent. Most servers take at
  most 25 MB of attachments per message; the dialog says when a message is
  over that, and sending refuses it.

## Keyboard

| Keys | Action |
| --- | --- |
| `j` / `k`, `↓` / `↑` | next / previous mail |
| `g g` / `G`, `Home` / `End` | first / last mail |
| `e` | archive, then open the next mail (not in Sent) |
| `i` | load the remote images of this mail |
| `Ctrl+C` / `Ctrl+A` | copy the selected text (all if none) / select all text |
| `#`, `Delete` | move to Trash, then open the next mail |
| `u` | mark as read / unread |
| `s` | star / unstar (Gmail's star, IMAP `\Flagged`) |
| `z` | undo the last archive, delete, read/unread or star (again for the one before) |
| `/`, `Ctrl+F` | search as you type (full-text, word prefixes, operators below) |
| `Enter` or `↓` in the search field | back to the list, keep the filter |
| `Esc` | clear the search |
| `g i` / `g s` / `g a` / `g t` | Inbox / Sent / Archive / Trash |
| `c` / `r` / `a` / `f` | new message / reply / reply all / forward |
| `Ctrl+Enter` in the compose dialog | send (after 10 s; `z` takes it back) |
| `Ctrl+Shift+Enter` in the compose dialog | send later |
| `g o` | outbox: drafts and messages waiting to go out |
| `h` / `Shift+H` | snooze / remind me if no reply |
| `g h` | snoozed mail |
| `Tab` / `Shift+Tab` | inbox split: Important, Newsletters, Everything |
| `Ctrl+U` | unsubscribe from the mail's list |
| `g n` / `g p` | next / previous account |
| `Ctrl+Shift+A` in the compose dialog | attach files |
| `Tab` / `Shift+Tab`, `Enter` in To, Cc, Subject | next / previous field |
| `Esc` in the compose dialog | discard (press twice once something was typed) |
| `Ctrl+K` | command palette: every action by name |
| `?` | all shortcuts and search operators |
| `Ctrl+Q` | quit |

On macOS, `Cmd` replaces `Ctrl`. `#` is a key of its own on German keyboards;
elsewhere `Delete` does the same.

## Search

Words match the start of words anywhere in a mail, ignoring case and accents
("rech dez" finds "Rechnung Dezember", "muller" finds "Müller"); quotes make a
phrase. Operators narrow it down and combine with words and each other:

| Operator | Finds |
| --- | --- |
| `from:anna`, `from:anna@example.org` | mail from a sender (name or address) |
| `to:max` | mail to a recipient (To or Cc) |
| `subject:rechnung` | words in the subject |
| `is:unread`, `is:read`, `is:starred` | by state |
| `after:2026-01-01`, `before:31.1.2026` | from that day on / before that day |
| `has:attachment` | mail with attachments (images in the text don't count) |
| `is:newsletter`, `is:personal` | mail from mailing lists / from people |
| `is:snoozed` | snoozed mail (left out everywhere else) |
| `in:archive`, `in:all` | another folder, or all of them (default: the folder on screen) |

Anything else is searched as words.

## Layout

```
migrations/        SQLite schema: mails + FTS5 index, server locations, outbox,
                   copies of sent mail, attachments
src/
├── main.rs        options, account or demo mode, background runtime, startup
├── config.rs      config.toml and the platform paths
├── credentials.rs passwords and OAuth2 refresh tokens in the OS keychain
│                  (keyring-core)
├── oauth.rs       OAuth2 sign-in (PKCE, loopback redirect), token renewal,
│                  XOAUTH2
├── models/        domain types (MailSummary, Folder, Contact), drafts and replies,
│                  the demo generator
├── db/            Database (sqlx + FTS5), Storage (the UI's job queue), sync and
│                  sent-mail storage
├── html/          HTML and plain text → a small document model (scraper for
│                  parsing, CSS subset, colors and their dark adaptation)
├── web.rs         remote images on request and one-click unsubscribing (ureq,
│                  no cookies), safe originals
├── unsubscribe.rs how to unsubscribe from a list, DKIM trust check
├── sync/          IMAP engine: TLS, mailbox mapping, MIME parsing, IDLE, outbox,
│                  BODYSTRUCTURE, attachment downloads; SMTP sending (lettre);
│                  tests run against small fake IMAP and SMTP servers
└── ui/            GPUI views: mailbox window, compose dialog, command palette,
                   shortcut overview, text fields (single-line, password,
                   multi-line), sign-in, reading pane
```

Design notes:

- The UI only reads the local cache, through `Storage`: every query and write
  runs on a Tokio runtime off the UI thread, in the order it was queued, so the
  UI always reads its own writes. Results come back as GPUI tasks.
- Archiving and read flags show up in the UI at once and are saved behind it.
  A list load that raced with such a change is thrown away and requested again.
- A list load returns only the ids of the listed mails (answered from an
  index, ~15 ms for 32,000) plus the summaries of a first page. Summaries for
  further rows are fetched as they scroll into view, bodies for the selected
  mail and its neighbours. Run `cargo test --release -- --ignored --nocapture
  timings` for numbers on your machine.
- Search uses FTS5 with prefix matching on every word, case- and
  accent-insensitive ("muller" finds "Müller"). Triggers keep the index in step
  with the `mails` table, whoever writes to it.
- Conversations: a mail joins the thread of a mail it refers to, of a mail
  referring to it (stored in `mail_refs`) or of a copy of itself; threads it
  connects are merged. `thread_id` is NULL for a mail on its own, so the list
  query reads single mails straight from one partial index and groups only
  real conversations (window function over another): about 30 ms for 32,000
  mails, one row per conversation.
- HTML is parsed into the document model off the UI thread (beside the
  database queue, so a big newsletter never holds up the list). The renderer
  maps each block to GPUI elements; selection addresses text blocks in reading
  order plus byte offsets, which GPUI's text layout reports for mouse
  positions. Mail with more than 20,000 tags is shown as text: the parser
  slows down on deeply nested piles of tags.
- The outbox worker runs on the background runtime and claims a due message
  in the database (`waiting` → `sending`) before sending, so taking a message
  back and sending it never cross. lettre errors are sorted into "try again
  later" (no connection, timeouts, 4xx) and "refused" (5xx, TLS, client
  errors). Drafts are saved by storage jobs that share a slot with the
  dialog; since jobs run in order, a save never lands after the delete that
  follows sending.
- Undo needs no inverse server commands: the outbox brings the server in
  line with the local state (flags as they are, mails into their folder's
  mailbox), so taking a change back locally is all it takes.
- Single-letter shortcuts are bound in the `MailList` key context, a sibling of
  the search field, so typing a search never triggers them. Dialogs have
  contexts of their own; a binding in a text field beats one of its dialog
  (Enter is a line break in the message body, "next field" elsewhere).
- GPUI has no text editor outside Zed, so `ui/text_input.rs` is a small one on
  GPUI's input handler (IME, dead keys, AltGr work): soft wrap, arrow keys
  across visual rows, selection, clipboard, scrolling, and only the visible
  lines painted.
- async-imap reports a refused `UID SEARCH` as an empty result, which would
  look like an empty mailbox; the engine runs its own search that checks the
  server's answer.
- Sending runs on the Tokio runtime like the sync; the dialog awaits the result.
  A failure after the server accepted the message is reported as sent, so a
  message is never sent twice by retrying.
- All list rows have the same height, so `uniform_list` lays out only the rows
  on screen, however many mails there are.

## Repository

The project lives in `D:\dev\scratchpad` and is a git repository since
2026-12-12. No remote is configured.

- `src/` — the app: `ui/` (GPUI views, own text editor), `sync/` (IMAP, SMTP,
  outbox, attachments, fake servers for the tests), `db/` (SQLite cache and
  outbox), `html/` (own HTML renderer), `models/`, `oauth.rs`, `web.rs`.
- `migrations/` — SQLite schema; applied at startup.
- `notes/` — work material, not part of the app: `scripts/` (one-off Python
  helpers that patched source files or checked wire formats, and the
  PowerShell window-capture scripts), `screenshots/` (UI states during
  development), `data/` (demo caches and a sample HTML mail), `mutation/`
  (older copies of two source files).
- `target/` is build output and ignored. The demo caches in `notes/data/` are
  ignored too; they are regenerated with `cargo run -- --mock-count N`.

State: step 1 to 7 of the roadmap are in the tree (daily basics, attachments,
HTML, conversations, outbox, inbox zero, multi-account and OAuth2). Steps 2 to
7 are not tried against a real account yet.
