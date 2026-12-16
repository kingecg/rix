//! Time helpers matching nginx log variables (`$time_local`, `$time_iso8601`, `$msec`).

use std::cell::RefCell;
use std::time::{SystemTime, UNIX_EPOCH};

/// `16/Dec/2026:11:47:03 +0800`
pub fn format_time_local(t: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%d/%b/%Y:%H:%M:%S %z").to_string()
}

/// `2026-12-16T11:47:03+08:00`
pub fn format_time_iso8601(t: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

/// `2026/12/16 11:47:03` — used by error log lines.
pub fn format_error_time(t: SystemTime) -> String {
    let dt: chrono::DateTime<chrono::Local> = t.into();
    dt.format("%Y/%m/%d %H:%M:%S").to_string()
}

/// `$msec`: seconds since epoch with millisecond precision.
pub fn msec(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("{}.{:03}", d.as_secs(), d.subsec_millis())
}

thread_local! {
    /// Per-thread cache of the (second-granularity) formatted time strings.
    static TIME_CACHE: RefCell<(u64, String, String)> =
        const { RefCell::new((u64::MAX, String::new(), String::new())) };
}

/// Returns `(time_local, time_iso8601)` for the current time, cached per second.
///
/// Access logs render both values for every request; formatting only once per
/// second per worker thread removes a measurable amount of work from the hot path.
pub fn log_time_strings() -> (String, String) {
    let now = SystemTime::now();
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    TIME_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.0 != secs {
            c.0 = secs;
            c.1 = format_time_local(now);
            c.2 = format_time_iso8601(now);
        }
        (c.1.clone(), c.2.clone())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn formats() {
        let t = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let s = format_time_local(t);
        assert!(s.contains("2023") || s.contains("2024"), "{s}");
        assert!(s.contains(':'));
        let iso = format_time_iso8601(t);
        assert!(iso.contains('T'));
        assert_eq!(msec(t), "1700000000.000");
    }
}
