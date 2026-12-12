//! Dates and sizes as the list and the reading pane show them.

use chrono::{DateTime, Datelike, Local};

/// Compact date for the mail list: the time for today, then "Yesterday",
/// the weekday within the last week, and the date for anything older.
pub fn list_date(date: &DateTime<Local>, now: &DateTime<Local>) -> String {
    let days_ago = (now.date_naive() - date.date_naive()).num_days();
    match days_ago {
        0 => date.format("%H:%M").to_string(),
        1 => "Yesterday".to_string(),
        2..=6 => date.format("%a").to_string(),
        _ if date.year() == now.year() => date.format("%b %-d").to_string(),
        _ => date.format("%b %-d, %Y").to_string(),
    }
}

/// A file size: "512 B", "284 KB", "1.2 MB".
pub fn file_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    match bytes {
        0..KB => format!("{bytes} B"),
        KB..MB => format!("{} KB", (bytes + KB / 2) / KB),
        _ if bytes < 1024 * MB => format!("{:.1} MB", bytes as f64 / MB as f64),
        _ => format!("{:.1} GB", bytes as f64 / (1024 * MB) as f64),
    }
}

/// Full date for the reading pane, e.g. "Fri, Dec 12, 2026, 14:32".
pub fn full_date(date: &DateTime<Local>) -> String {
    date.format("%a, %b %-d, %Y, %H:%M").to_string()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .unwrap()
    }

    #[test]
    fn list_dates_get_coarser_with_age() {
        let now = at(2026, 12, 12, 15, 0);
        assert_eq!(list_date(&at(2026, 12, 12, 9, 5), &now), "09:05");
        assert_eq!(list_date(&at(2026, 12, 11, 23, 59), &now), "Yesterday");
        assert_eq!(list_date(&at(2026, 12, 8, 12, 0), &now), "Tue");
        assert_eq!(list_date(&at(2026, 3, 4, 12, 0), &now), "Mar 4");
        assert_eq!(list_date(&at(2025, 12, 24, 12, 0), &now), "Dec 24, 2025");
    }

    #[test]
    fn full_date_is_readable() {
        assert_eq!(
            full_date(&at(2026, 12, 12, 14, 32)),
            "Sat, Dec 12, 2026, 14:32"
        );
    }
}
