//! BlitzMail: a fast, local-first, keyboard-driven email client.

// Release builds are GUI apps on Windows: no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod credentials;
mod db;
mod diagnostics;
mod html;
mod models;
mod oauth;
mod sync;
mod ui;
mod unsubscribe;
mod web;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};

use config::{AccountConfig, Config, Paths};
use credentials::Credentials;
use db::{Database, Storage};
use models::Contact;
use sync::{Downloads, Mailer, SmtpServer};

/// Size of a freshly generated demo mailbox.
const DEFAULT_MOCK_COUNT: usize = 100;

fn main() {
    #[cfg(all(windows, not(debug_assertions)))]
    attach_to_parent_console();

    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("blitzmail: {message}\nTry `blitzmail --help`.");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(args) {
        // Release builds have no console of their own: the log keeps it.
        log::error!("stopped: {error:#}");
        eprintln!("blitzmail: {error:#}");
        std::process::exit(1);
    }
}

fn run(args: Args) -> Result<()> {
    let paths = Paths::new(args.config.clone(), args.data_dir.clone())?;
    if args.help {
        print!("{}", usage(&paths));
        return Ok(());
    }

    let mode = choose_mode(&args, &paths);
    std::fs::create_dir_all(&paths.data_dir)
        .with_context(|| format!("creating {}", paths.data_dir.display()))?;
    // One BlitzMail per data folder: two would sync the same cache twice.
    let _instance = single_instance(&paths.data_dir)?;
    // BlitzMail works without its log, too.
    if let Err(error) = diagnostics::init(&paths.data_dir) {
        eprintln!("blitzmail: no diagnostic log: {error:#}");
    }
    log::info!(
        "BlitzMail {} started on {}: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        describe(&mode)
    );

    // Database work and the IMAP sync run here, off the UI thread.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("blitzmail-background")
        .enable_all()
        .build()?;
    let shared = Shared {
        web: web::Web::new(paths.data_dir.join("images"), runtime.handle()),
        originals: paths.data_dir.join("originals"),
        runtime: runtime.handle().clone(),
    };

    let mut seeding = None;
    let accounts: Vec<ui::AccountRuntime> = match mode {
        Mode::Demo { notice } => {
            let db_file = paths.data_dir.join("demo.sqlite");
            if args.mock_count.is_some() {
                remove_database(&db_file)?;
            }
            let db = runtime.block_on(Database::open(&db_file))?;
            let empty = runtime.block_on(db.count())? == 0;
            let storage = Storage::start(db.clone(), runtime.handle());
            let me = models::mock::me();
            let mailer = Mailer::local(me.clone(), storage.clone());
            let session = ui::Session {
                account: me.email.clone(),
                name: me.name.clone(),
                demo: true,
                notice,
                sync: None,
                downloads: Downloads::local(
                    db.clone(),
                    paths.data_dir.join("attachments").join("demo"),
                    runtime.handle(),
                ),
                outbox: sync::Outbox::start(db.clone(), mailer.clone(), runtime.handle()),
                mailer,
                web: shared.web.clone(),
                originals: shared.originals.clone(),
                imap_host: None,
                oauth: None,
            };
            // The window opens right away; the demo mailbox fills in behind it.
            seeding = empty.then(|| {
                let count = args.mock_count.unwrap_or(DEFAULT_MOCK_COUNT);
                let done = storage.run(move |db| async move {
                    let mails = models::mock::generate(count);
                    db.insert(&mails).await
                });
                ui::Seeding { count, done }
            });
            // The demo has no reply headers: mails with one subject are
            // one conversation.
            group_conversations(&storage, true, runtime.handle());
            vec![ui::AccountRuntime {
                storage,
                session,
                sync_events: None,
            }]
        }
        Mode::Account(config) => {
            let notice = credentials::use_platform_keychain()
                .err()
                .map(|error| format!("Keychain unavailable: {error:#}"));
            config
                .accounts
                .iter()
                .map(|account| open_account(account, &paths, &shared, notice.clone()))
                .collect::<Result<_>>()?
        }
    };

    let shutdown: Vec<Storage> = accounts
        .iter()
        .map(|account| account.storage.clone())
        .collect();
    let focus = !args.background;
    gpui_platform::application().run(move |cx| {
        ui::init(cx);
        ui::open_main_window(accounts, seeding, focus, cx);
    });

    // The window is gone; give queued writes a moment to finish.
    runtime.block_on(async {
        for storage in shutdown {
            let _ = tokio::time::timeout(Duration::from_secs(2), storage.flush().result()).await;
        }
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    Ok(())
}

/// Holds the data folder's lock file for as long as it lives.
fn single_instance(data_dir: &Path) -> Result<std::fs::File> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join("blitzmail.lock"))
        .context("creating the lock file")?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("BlitzMail is running already (with {})", data_dir.display())
        }
        Err(std::fs::TryLockError::Error(error)) => {
            // A file system without locks: go on unguarded.
            eprintln!("blitzmail: no lock: {error}");
            Ok(lock)
        }
    }
}

/// What all accounts share.
struct Shared {
    web: web::Web,
    originals: PathBuf,
    runtime: tokio::runtime::Handle,
}

/// Opens an account: its cache, sync, sending, downloads and outbox.
fn open_account(
    config: &AccountConfig,
    paths: &Paths,
    shared: &Shared,
    notice: Option<String>,
) -> Result<ui::AccountRuntime> {
    let runtime = &shared.runtime;
    let (db_file, db) =
        runtime.block_on(account_database(&paths.data_dir, &config.account.email))?;
    let storage = Storage::start(db.clone(), runtime);
    // Attachment ids are per database: each cache has its own folder.
    let stem = db_file
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "mail".into());
    let attachment_cache = paths.data_dir.join("attachments").join(stem);
    let oauth = config
        .oauth
        .clone()
        .map(|settings| oauth::OAuthClient::new(settings, &config.account.email));
    let account = sync::Account {
        host: config.imap.host.clone(),
        port: config.imap.port,
        transport: config.imap.security.into(),
        username: config.imap.username.clone(),
        oauth: oauth.clone(),
    };
    let downloads = Downloads::start(account.clone(), db.clone(), attachment_cache, runtime);
    let (handle, events) = sync::start(account, db.clone(), runtime);
    let smtp = SmtpServer {
        host: config.smtp.host.clone(),
        port: config.smtp.port,
        transport: config.smtp.security.into(),
        username: config.smtp.username.clone(),
    };
    // With the same login for both, SMTP can use the IMAP password.
    let imap_login = (config.smtp.username == config.imap.username)
        .then(|| Credentials::imap(&config.imap.username, &config.imap.host));
    let from = Contact::new(config.account.name.clone(), config.account.email.clone());
    let mailer = Mailer::smtp(
        from,
        smtp,
        imap_login,
        storage.clone(),
        runtime.clone(),
        Some(handle.clone()),
        downloads.clone(),
    )
    .with_oauth(oauth.clone());
    group_conversations(&storage, false, runtime);
    let session = ui::Session {
        account: config.account.email.clone(),
        name: config.account.name.clone(),
        demo: false,
        notice,
        sync: Some(handle),
        outbox: sync::Outbox::start(db, mailer.clone(), runtime),
        mailer,
        downloads,
        web: shared.web.clone(),
        originals: shared.originals.clone(),
        imap_host: Some(config.imap.host.clone()),
        oauth,
    };
    Ok(ui::AccountRuntime {
        storage,
        session,
        sync_events: Some(events),
    })
}

/// The cache of an account: `mail-<address>.sqlite`, or the `mail.sqlite`
/// of earlier single-account versions if it is this account's (or new).
async fn account_database(data_dir: &Path, email: &str) -> Result<(PathBuf, Database)> {
    let slug: String = email
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let own = data_dir.join(format!("mail-{slug}.sqlite"));
    if !own.exists() {
        let legacy = data_dir.join("mail.sqlite");
        if legacy.exists() {
            let db = Database::open(&legacy).await?;
            if db.claim_for(email).await? {
                return Ok((legacy, db));
            }
            db.close().await;
        }
    }
    let db = Database::open(&own).await?;
    db.claim_for(email).await?;
    Ok((own, db))
}

/// Conversations: mail cached by older versions is grouped once, in the
/// background.
fn group_conversations(storage: &Storage, demo: bool, runtime: &tokio::runtime::Handle) {
    let grouping = storage.run(move |db| async move {
        if demo {
            db.thread_demo_by_subject().await?;
            return Ok(0);
        }
        db.build_threads_once().await
    });
    runtime.spawn(async move {
        match grouping.result().await {
            Ok(0) => {}
            Ok(count) => log::info!("conversations: {count} cached mails grouped"),
            Err(error) => log::warn!("grouping conversations failed: {error:#}"),
        }
    });
}

#[derive(Debug)]
enum Mode {
    /// Generated mail in `demo.sqlite`; `notice` says why, if not asked for.
    Demo { notice: Option<String> },
    /// The configured account, synced into `mail.sqlite`.
    Account(Box<Config>),
}

/// The mode for the log: servers, but no usernames or addresses.
fn describe(mode: &Mode) -> String {
    match mode {
        Mode::Demo { notice: None } => "demo mode".into(),
        Mode::Demo {
            notice: Some(notice),
        } => format!("demo mode ({notice})"),
        Mode::Account(config) => {
            let accounts: Vec<String> = config
                .accounts
                .iter()
                .map(|account| {
                    format!(
                        "IMAP {}:{} ({:?}), SMTP {}:{} ({:?}){}",
                        account.imap.host,
                        account.imap.port,
                        account.imap.security,
                        account.smtp.host,
                        account.smtp.port,
                        account.smtp.security,
                        if account.oauth.is_some() {
                            ", OAuth2"
                        } else {
                            ""
                        }
                    )
                })
                .collect();
            format!("{} account(s): {}", accounts.len(), accounts.join("; "))
        }
    }
}

/// Demo mode when asked for, or when there is no usable config file;
/// otherwise the configured account.
fn choose_mode(args: &Args, paths: &Paths) -> Mode {
    if args.demo || args.mock_count.is_some() {
        return Mode::Demo { notice: None };
    }
    match Config::load(&paths.config_file) {
        Ok(Some(config)) => Mode::Account(Box::new(config)),
        Ok(None) => Mode::Demo {
            notice: Some(format!(
                "Demo data: no config file at {}",
                paths.config_file.display()
            )),
        },
        Err(error) => Mode::Demo {
            notice: Some(format!("Demo data, config not loaded: {error:#}")),
        },
    }
}

/// Deletes a database file together with its WAL side files.
fn remove_database(path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let file = PathBuf::from(name);
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", file.display()));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq)]
struct Args {
    config: Option<PathBuf>,
    data_dir: Option<PathBuf>,
    demo: bool,
    mock_count: Option<usize>,
    background: bool,
    help: bool,
}

impl Args {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut parsed = Args::default();
        while let Some(arg) = args.next() {
            let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
            match arg.as_str() {
                "--config" => parsed.config = Some(value("--config")?.into()),
                "--data-dir" => parsed.data_dir = Some(value("--data-dir")?.into()),
                "--demo" => parsed.demo = true,
                "--background" => parsed.background = true,
                "--mock-count" => {
                    let count = value("--mock-count")?;
                    let count = count
                        .parse()
                        .map_err(|_| format!("invalid --mock-count: {count}"))?;
                    parsed.mock_count = Some(count);
                }
                "-h" | "--help" => parsed.help = true,
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        Ok(parsed)
    }
}

fn usage(paths: &Paths) -> String {
    format!(
        "\
usage: blitzmail [options]

  --config <file>    config file
                     [{config}]
  --data-dir <dir>   where the local mail cache lives
                     [{data}]
  --demo             use generated demo mail, even if a config file exists
  --mock-count <n>   regenerate the demo mailbox with n mails (implies --demo)
  --background       open the window without taking the keyboard focus
                     (e.g. when started at login)
  -h, --help         show this help

Without a config file BlitzMail starts in demo mode; see config.example.toml.

Diagnostic log (no passwords, mail content or addresses):
  {log}
",
        config = paths.config_file.display(),
        data = paths.data_dir.display(),
        log = paths.data_dir.join(diagnostics::LOG_FILE).display(),
    )
}

/// Release builds have no console of their own. When started from a
/// terminal, print `--help` and errors there.
#[cfg(all(windows, not(debug_assertions)))]
fn attach_to_parent_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // Fails harmlessly when started from Explorer.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args, String> {
        Args::parse(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn a_second_instance_is_refused() {
        let dir = std::env::temp_dir().join(format!("blitzmail-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = single_instance(&dir).unwrap();
        let second = single_instance(&dir).unwrap_err();
        assert!(second.to_string().contains("running already"));
        drop(first);
        assert!(
            single_instance(&dir).is_ok(),
            "free again once the first quits"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_all_options() {
        let args = parse(&[
            "--config",
            "c.toml",
            "--data-dir",
            "d",
            "--demo",
            "--mock-count",
            "500",
            "--background",
        ])
        .unwrap();
        assert_eq!(
            args,
            Args {
                config: Some("c.toml".into()),
                data_dir: Some("d".into()),
                demo: true,
                mock_count: Some(500),
                background: true,
                help: false,
            }
        );
        assert!(parse(&["-h"]).unwrap().help);
        assert_eq!(parse(&[]).unwrap(), Args::default());
    }

    #[test]
    fn reports_bad_arguments() {
        assert_eq!(
            parse(&["--mock-count"]).unwrap_err(),
            "--mock-count needs a value"
        );
        assert_eq!(
            parse(&["--mock-count", "many"]).unwrap_err(),
            "invalid --mock-count: many"
        );
        assert_eq!(
            parse(&["--verbose"]).unwrap_err(),
            "unknown argument: --verbose"
        );
    }

    #[test]
    fn picks_demo_or_account_mode() {
        let dir = std::env::temp_dir().join(format!("blitzmail-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.toml");
        let paths = Paths::new(Some(config.clone()), Some(dir.clone())).unwrap();

        let notice = |mode: Mode| match mode {
            Mode::Demo { notice } => notice.unwrap_or_default(),
            Mode::Account(_) => panic!("expected demo mode"),
        };
        assert!(notice(choose_mode(&Args::default(), &paths)).contains("no config file"));

        std::fs::write(&config, include_str!("../config.example.toml")).unwrap();
        let Mode::Account(account) = choose_mode(&Args::default(), &paths) else {
            panic!("expected account mode");
        };
        assert_eq!(account.accounts[0].account.email, "max@example.com");
        assert_eq!(account.accounts[0].imap.host, "imap.example.com");

        let demo = Args {
            demo: true,
            ..Args::default()
        };
        assert!(matches!(
            choose_mode(&demo, &paths),
            Mode::Demo { notice: None }
        ));

        std::fs::write(&config, "[account]\nemail = \"nope\"").unwrap();
        assert!(notice(choose_mode(&Args::default(), &paths)).contains("config not loaded"));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
