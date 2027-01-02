use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    fn label(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warn => "WARN",
            Level::Error => "ERROR",
        }
    }
}

fn format_hms_utc(unix_secs: u64) -> String {
    let rem = unix_secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{hour:02}:{minute:02}:{second:02}")
}

/// 优先按设备本地时区格式化时间（POSIX `localtime_r`），失败或非 Unix 回落 UTC。
/// Format local `HH:MM:SS` via POSIX `localtime_r`, falling back to UTC on failure or non-Unix.
#[cfg(unix)]
fn format_hms_local(unix_secs: u64) -> Option<String> {
    use std::ffi::{c_char, c_int, c_long};
    use std::mem::MaybeUninit;

    #[cfg(all(target_os = "linux", target_env = "musl", target_pointer_width = "32"))]
    type TimeT = i64;
    #[cfg(not(all(target_os = "linux", target_env = "musl", target_pointer_width = "32")))]
    type TimeT = c_long;

    #[repr(C)]
    struct Tm {
        tm_sec: c_int,
        tm_min: c_int,
        tm_hour: c_int,
        tm_mday: c_int,
        tm_mon: c_int,
        tm_year: c_int,
        tm_wday: c_int,
        tm_yday: c_int,
        tm_isdst: c_int,
        tm_gmtoff: c_long,
        tm_zone: *const c_char,
    }

    unsafe extern "C" {
        fn localtime_r(timep: *const TimeT, result: *mut Tm) -> *mut Tm;
    }

    let raw_time = TimeT::try_from(unix_secs).ok()?;
    let mut tm = MaybeUninit::<Tm>::zeroed();
    // SAFETY: raw_time 与 tm 指向有效栈内存，localtime_r 是线程安全 POSIX 接口。
    let ptr = unsafe { localtime_r(&raw_time, tm.as_mut_ptr()) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY: localtime_r 返回非空表示 tm 已完整写入。
    let tm = unsafe { tm.assume_init() };
    let hour = u8::try_from(tm.tm_hour).ok()?;
    let minute = u8::try_from(tm.tm_min).ok()?;
    let second = u8::try_from(tm.tm_sec.clamp(0, 59)).ok()?;
    Some(format!("{hour:02}:{minute:02}:{second:02}"))
}

fn format_hms(unix_secs: u64) -> String {
    #[cfg(unix)]
    if let Some(local) = format_hms_local(unix_secs) {
        return local;
    }
    format_hms_utc(unix_secs)
}

// 与主程序日志格式和本地时区保持一致（[HH:MM:SS] [LEVEL] ...），不引入外部依赖。
// Keep the same local-time [HH:MM:SS] [LEVEL] format as the main binary with std only.
pub fn log(level: Level, message: impl AsRef<str>) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |value| value.as_secs());
    eprintln!(
        "[{}] [{}] {}",
        format_hms(secs),
        level.label(),
        message.as_ref()
    );
}

// post-fs-data 阶段 RTC 尚未由 time_daemon 对齐，墙钟可能停在 1970，两阶段时间戳无法互相比较。
// 开机时长是唯一能把 early 与 late 排到同一时间轴上的量，因此随摘要一起落盘。
// The wall clock may still read 1970 during post-fs-data, so the two stages cannot be
// ordered by timestamp. Uptime is the only boot-relative scale, so record it too.
pub fn uptime_secs() -> Option<u64> {
    parse_uptime(&std::fs::read_to_string("/proc/uptime").ok()?)
}

fn parse_uptime(raw: &str) -> Option<u64> {
    raw.split_whitespace()
        .next()?
        .split('.')
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::{format_hms, format_hms_utc, parse_uptime};

    #[test]
    fn parses_first_field_of_proc_uptime() {
        assert_eq!(parse_uptime("12345.67 98765.43\n"), Some(12345));
        assert_eq!(parse_uptime("0.00 0.00\n"), Some(0));
        assert_eq!(parse_uptime("31"), Some(31));
    }

    #[test]
    fn rejects_unparsable_uptime() {
        assert_eq!(parse_uptime(""), None);
        assert_eq!(parse_uptime("abc 1.00\n"), None);
    }

    #[test]
    fn formats_hms_without_raw_unix_seconds() {
        assert_eq!(format_hms_utc(0), "00:00:00");
        assert_eq!(format_hms_utc(3661), "01:01:01");
        assert_eq!(format_hms_utc(86_399), "23:59:59");
        let local = format_hms(1_700_000_000);
        let bytes = local.as_bytes();
        assert_eq!(bytes.len(), 8, "{local}");
        assert_eq!(bytes[2], b':');
        assert_eq!(bytes[5], b':');
        assert!(bytes[0..2].iter().all(u8::is_ascii_digit));
        assert!(bytes[3..5].iter().all(u8::is_ascii_digit));
        assert!(bytes[6..8].iter().all(u8::is_ascii_digit));
    }
}
