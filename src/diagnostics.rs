//! The diagnostic log, `blitzmail.log` in the data folder: what the sync and
//! sending did and why something failed, for finding problems after the fact.
//!
//! It never holds passwords, mail content or addresses. BlitzMail's own
//! messages say what happened in numbers and states; text from servers goes
//! through [`redact`] first. Other crates only get their warnings and errors
//! in, never their debug output (which can contain protocol traffic). The
//! home folder in paths shows as `~`, so the log names no user account.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context as _, Result};
use chrono::Local;
use log::{Level, LevelFilter, Log, Metadata, Record};

pub const LOG_FILE: &str = "blitzmail.log";
/// The previous log, kept when the current one grows past [`MAX_BYTES`].
const OLD_LOG_FILE: &str = "blitzmail.old.log";
const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Starts logging to `data_dir`, and logs panics there too. Call once.
pub fn init(data_dir: &Path) -> Result<PathBuf> {
    let path = data_dir.join(LOG_FILE);
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() > MAX_BYTES) {
        let _ = fs::rename(&path, data_dir.join(OLD_LOG_FILE));
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let home = dirs::home_dir().map(|home| home.display().to_string());
    log::set_boxed_logger(Box::new(FileLog::new(file, home))).context("installing the logger")?;
    log::set_max_level(LevelFilter::Info);

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("panic: {info}");
        default_hook(info);
    }));
    Ok(path)
}

struct FileLog {
    file: Mutex<File>,
    /// Replaced by `~` in every line.
    home: Option<String>,
}

impl FileLog {
    fn new(file: File, home: Option<String>) -> Self {
        Self {
            file: Mutex::new(file),
            home: home.filter(|home| home.len() > 3),
        }
    }
}

impl Log for FileLog {
    fn enabled(&self, metadata: &Metadata) -> bool {
        let ours = metadata.target().starts_with("blitzmail");
        metadata.level() <= if ours { Level::Info } else { Level::Warn }
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let mut line = format_line(record, &Local::now().format("%Y-%m-%d %H:%M:%S%.3f"));
        if let Some(home) = &self.home {
            line = line.replace(home.as_str(), "~");
        }
        if let Ok(mut file) = self.file.lock() {
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {
        if let Ok(mut file) = self.file.lock() {
            let _ = file.flush();
        }
    }
}

/// `2026-12-12 14:03:05.123 INFO  sync: signed in`
fn format_line(record: &Record, time: &dyn std::fmt::Display) -> String {
    let target = record.target();
    let target = target.strip_prefix("blitzmail::").unwrap_or(target);
    format!("{time} {:<5} {target}: {}\n", record.level(), record.args())
}

/// Text from a server, fit for the log: anything that looks like an email
/// address (including Message-IDs) becomes `[address]`.
pub fn redact(text: &str) -> String {
    fn flush(run: &mut String, out: &mut String) {
        let address = run.find('@').is_some_and(|at| at > 0 && at + 1 < run.len());
        out.push_str(if address { "[address]" } else { run.as_str() });
        run.clear();
    }
    let part_of_address =
        |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '%' | '+' | '-' | '@');
    let (mut out, mut run) = (String::with_capacity(text.len()), String::new());
    for c in text.chars() {
        if part_of_address(c) {
            run.push(c);
        } else {
            flush(&mut run, &mut out);
            out.push(c);
        }
    }
    flush(&mut run, &mut out);
    out
}

/// `1536` as `1.5 KB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_redacted_from_server_text() {
        assert_eq!(
            redact("550 5.1.1 <erika.musterfrau@example.org>: Recipient address rejected"),
            "550 5.1.1 <[address]>: Recipient address rejected"
        );
        assert_eq!(
            redact("[AUTHENTICATIONFAILED] Invalid credentials (Failure)"),
            "[AUTHENTICATIONFAILED] Invalid credentials (Failure)"
        );
        assert_eq!(
            redact("user max+test@example.com, ok"),
            "user [address], ok"
        );
        // A lone @ or one at an edge is no address.
        assert_eq!(redact("a @ b, @home, me@"), "a @ b, @home, me@");
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
    }

    #[test]
    fn only_our_info_and_everyones_warnings_get_in() {
        let path =
            std::env::temp_dir().join(format!("blitzmail-log-test-{}.log", std::process::id()));
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let log = FileLog::new(file, Some("C:\\Users\\Erika".into()));
        let record = |level, target: &'static str, text: &'static str| {
            log.log(
                &Record::builder()
                    .level(level)
                    .target(target)
                    .args(format_args!("{text}"))
                    .build(),
            );
        };
        record(Level::Info, "blitzmail::sync", "signed in");
        record(Level::Debug, "blitzmail::sync", "too chatty");
        record(Level::Info, "async_imap", "protocol details");
        record(Level::Warn, "rustls", "alert received");
        record(
            Level::Warn,
            "blitzmail::ui",
            "can't open C:\\Users\\Erika\\AppData\\mail.sqlite",
        );
        log.flush();

        let written = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_file(&path);
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 3, "{written}");
        assert!(lines[0].ends_with(" INFO  sync: signed in"), "{}", lines[0]);
        assert!(
            lines[1].ends_with(" WARN  rustls: alert received"),
            "{}",
            lines[1]
        );
        assert!(
            lines[2].ends_with(" WARN  ui: can't open ~\\AppData\\mail.sqlite"),
            "{}",
            lines[2]
        );
    }
}
