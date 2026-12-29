//! Turning numbers into words.

use crate::lang::{self, tr};
use chrono::{DateTime, Datelike, Local, TimeZone};

pub fn size(bytes: u64) -> String {
    let text = minzal_core::format_size(bytes);
    if lang::is_arabic() { unit(&text).unwrap_or(text) } else { text }
}

/// The Arabic form of a size such as "1.5 MB", or nothing for other texts.
pub fn unit(size: &str) -> Option<String> {
    let (number, unit) = size.split_once(' ')?;
    let unit = match unit {
        "B" => "بايت",
        "KB" => "ك.ب",
        "MB" => "م.ب",
        "GB" => "غ.ب",
        "TB" => "ت.ب",
        _ => return None,
    };
    number.parse::<f64>().is_ok().then(|| format!("{number} {unit}"))
}

pub fn speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec < 1.0 { String::new() } else { tr!("{}/s", size(bytes_per_sec as u64)) }
}

pub fn duration(secs: u64) -> String {
    match secs {
        0..=59 => tr!("{} s", secs),
        60..=3599 => tr!("{} min {} s", secs / 60, format!("{:02}", secs % 60)),
        3600..=86_399 => tr!("{} h {} min", secs / 3600, format!("{:02}", secs % 3600 / 60)),
        86_400..=8_640_000 => tr!("{} d {} h", secs / 86_400, secs % 86_400 / 3600),
        _ => tr!("a long time"),
    }
}

/// Of a video, as players show it.
pub fn length(secs: u64) -> String {
    match secs {
        0..=3599 => format!("{}:{:02}", secs / 60, secs % 60),
        _ => format!("{}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60),
    }
}

/// The time today, the day this year, the date otherwise.
pub fn date(timestamp: i64, now: DateTime<Local>) -> String {
    let Some(t) = Local.timestamp_opt(timestamp, 0).single() else { return String::new() };
    if t.date_naive() == now.date_naive() {
        t.format("%H:%M").to_string()
    } else if t.year() == now.year() {
        let month = t.format("%B").to_string();
        if lang::is_arabic() { tr!("{} {}", t.day(), lang::text(&month)) } else { t.format("%-d %b").to_string() }
    } else {
        t.format("%Y-%m-%d").to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration(59), "59 s");
        assert_eq!(duration(61), "1 min 01 s");
        assert_eq!(duration(3 * 3600 + 120), "3 h 02 min");
        assert_eq!(duration(u64::MAX), "a long time");
        assert_eq!((length(62), length(3723)), ("1:02".into(), "1:02:03".into()));
    }
}
