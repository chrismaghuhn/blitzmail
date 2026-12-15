# BlitzMail

A fast, small mail client for Windows, written in Rust with GPUI.

## What it is

BlitzMail is a desktop email client for a normal IMAP/SMTP account or a Gmail
account with OAuth2. It syncs mail into a local SQLite database, so the list,
search and reading do not wait for the server. Everything happens in one native
window, built for the keyboard.

The interface is drawn with [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui),
the GPU-accelerated UI framework behind the Zed editor.

## Features

- **IMAP sync** over TLS or STARTTLS into a local SQLite cache, with FTS5
  full-text search. The inbox is watched with IDLE, the other folders are
  synced every 10 minutes.
- **Search** as you type, case and accent insensitive, with operators such as
  `from:`, `to:`, `subject:`, `is:unread`, `is:starred`, `has:attachment`,
  `after:`, `before:`, `in:archive`.
- **Conversations**: replies are grouped by their `References` and
  `In-Reply-To` headers, copies of one message by its `Message-ID`.
- **OAuth2 sign-in** for Google (Gmail) and Microsoft 365 / Outlook.com:
  authorization code flow with PKCE, a loopback redirect and XOAUTH2. Password
  sign-in also works, for example a Gmail app password.
- **Several accounts** in one window, each with its own cache and its own
  background sync.
- **Writing mail**: new message, reply, reply all, forward. Plain text over
  SMTP with TLS. Drafts are saved while you type.
- **Outbox**: 10 seconds to undo a send, send later, and automatic retries when
  the connection is down. A copy goes into the server's Sent mailbox.
- **Attachments**: the list shows them without downloading, a click fetches
  one, images are previewed, files are attached by dialog or drag and drop.
  Programs and scripts are saved but never opened.
- **HTML mail** drawn by BlitzMail itself in the dark theme. Remote images are
  blocked by default, tracking pixels are removed and misleading links are
  flagged.
- **Inbox zero tools**: snooze, "remind me if no reply", a split inbox
  (Important / Newsletters / Everything) and one-click unsubscribe with a DKIM
  check.
- **Keyboard driven**: single-key shortcuts, a command palette with `Ctrl+K`
  and a shortcut overview with `?`.
- **Demo mode** with generated mail, to try the UI without an account.

## Build and run

Requirements:

- Windows 10 or 11 on x64. macOS and Linux builds are not tested.
- Rust 1.100.1, pinned in `rust-toolchain.toml` to match the Zed release that
  GPUI is pinned to. rustup installs it automatically.
- Visual Studio Build Tools with the "Desktop development with C++" workload,
  and the Windows SDK. GPUI compiles its DirectX shaders with `fxc.exe`.

```sh
cargo build --release
cargo run --release
```

The binary is `target/release/blitzmail.exe`.

### Demo mode

Without a config file BlitzMail starts in demo mode: it generates mail and
keeps it in `demo.sqlite` in the data folder. Nothing leaves the machine.

```sh
cargo run --release                          # demo mode unless a config file exists
cargo run --release -- --mock-count 50000    # regenerate the demo cache with 50k mails
cargo run --release -- --help                # all options and the paths on this machine
```

### A real account

Copy `config.example.toml` to `%APPDATA%\BlitzMail\config.toml` and fill in
`[account]`, `[imap]` and `[smtp]`. Several accounts go in as `[[accounts]]`
blocks. `--config <file>` points BlitzMail at another file.

Mail data, attachments and the diagnostic log go to `%LOCALAPPDATA%\BlitzMail`.

## Credentials

- Passwords and OAuth2 refresh tokens live in the **Windows Credential
  Manager**, never in the repository and never in `config.toml`. OAuth access
  tokens are kept in memory only.
- `config.toml` holds account settings only. It lives in
  `%APPDATA%\BlitzMail`, outside this repository, next to the cache in
  `%LOCALAPPDATA%\BlitzMail`.
- BlitzMail does not print credentials. The diagnostic log `blitzmail.log`
  holds no passwords and no mail content.
- No provider secret is part of this repository. OAuth2 needs your own client,
  registered with the provider as a desktop app; its client ID and secret go
  into your local config file only.

## Project status

Early work in progress. The first build is [v0.1.0](https://github.com/chrismaghuhn/blitzmail/releases/tag/v0.1.0),
and the config format and the internal design can still change. Google OAuth2
sign-in was checked against a live Gmail account with the v0.1.0 exe; the rest
compiles and has tests, but some paths are not tried against every provider.

## Project layout

| Path | Contents |
| --- | --- |
| `src/main.rs` | entry point: options, account or demo mode, startup |
| `src/config.rs` | `config.toml` and the platform paths |
| `src/credentials.rs` | passwords and refresh tokens in the OS keychain |
| `src/oauth.rs` | OAuth2 sign-in with PKCE, token renewal, XOAUTH2 |
| `src/db/` | SQLite cache and FTS5 index, search, threads, drafts, outbox |
| `src/sync/` | IMAP engine, SMTP sending, MIME parsing; fake servers for the tests |
| `src/html/` | HTML and plain text into a small document model |
| `src/web.rs` | remote images on request, one-click unsubscribing |
| `src/ui/` | GPUI views: mailbox window, compose dialog, palette, text input |
| `src/models/` | domain types and the demo mail generator |
| `migrations/` | SQL schema, applied at startup |
| `config.example.toml` | template for the local config file |
| `.cargo/config.toml` | the cargo setting needed to build the GPUI dependency |
| `build.rs` | rebuild when a migration changes |

## License

MIT. See [LICENSE](LICENSE).
