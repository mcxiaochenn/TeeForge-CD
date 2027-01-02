use crate::config::Config;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DateTimeParts {
    pub(crate) year: i32,
    pub(crate) month: u8,
    pub(crate) day: u8,
    pub(crate) hour: u8,
    pub(crate) minute: u8,
    pub(crate) second: u8,
}

/// 纯算术 UTC 时间拆分（Howard Hinnant civil-from-days），无外部依赖。
/// Pure arithmetic UTC date-time breakdown with zero external dependencies.
pub(crate) fn utc_parts(unix_secs: u64) -> DateTimeParts {
    let days = (unix_secs / 86_400) as i64;
    let rem = (unix_secs % 86_400) as u32;
    let hour = (rem / 3600) as u8;
    let minute = ((rem % 3600) / 60) as u8;
    let second = (rem % 60) as u8;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
    let year = (y + i64::from(month <= 2)) as i32;

    DateTimeParts {
        year,
        month,
        day,
        hour,
        minute,
        second,
    }
}

/// 优先按设备本地时区拆分时间（Unix `localtime_r`），失败或非 Unix 回落 UTC。
/// Break down a Unix timestamp in local time via `localtime_r`, falling back to UTC.
pub(crate) fn local_parts(unix_secs: u64) -> DateTimeParts {
    #[cfg(unix)]
    {
        if let Ok(raw_time) = libc::time_t::try_from(unix_secs) {
            let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
            // SAFETY: raw_time 与 tm 指向有效栈内存，localtime_r 是线程安全版本。
            let ptr = unsafe { libc::localtime_r(&raw_time, tm.as_mut_ptr()) };
            if !ptr.is_null() {
                // SAFETY: localtime_r 返回非空表示 tm 已完整写入。
                let tm = unsafe { tm.assume_init() };
                if let (Ok(month), Ok(day), Ok(hour), Ok(minute), Ok(second)) = (
                    u8::try_from(tm.tm_mon + 1),
                    u8::try_from(tm.tm_mday),
                    u8::try_from(tm.tm_hour),
                    u8::try_from(tm.tm_min),
                    u8::try_from(tm.tm_sec.clamp(0, 59)),
                ) {
                    return DateTimeParts {
                        year: tm.tm_year + 1900,
                        month,
                        day,
                        hour,
                        minute,
                        second,
                    };
                }
            }
        }
    }
    utc_parts(unix_secs)
}

pub(crate) fn format_date(unix_secs: u64) -> String {
    let p = local_parts(unix_secs);
    format!("{:04}-{:02}-{:02}", p.year, p.month, p.day)
}

pub(crate) fn format_year_month(unix_secs: u64) -> String {
    let p = local_parts(unix_secs);
    format!("{:04}-{:02}", p.year, p.month)
}

pub(crate) fn format_hms(unix_secs: u64) -> String {
    let p = local_parts(unix_secs);
    format!("{:02}:{:02}:{:02}", p.hour, p.minute, p.second)
}

pub(crate) fn format_datetime(unix_secs: u64) -> String {
    let p = local_parts(unix_secs);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        p.year, p.month, p.day, p.hour, p.minute, p.second
    )
}

struct State {
    level: Level,
    debug_file: Option<std::path::PathBuf>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

pub(crate) fn init(config: &Config, verbose: bool) {
    let timestamp = now();
    let debug_file = config.debug.then(|| {
        config
            .log_dir
            .join(format!("teeforge_{}.log", format_date(timestamp)))
    });
    if let Some(path) = &debug_file {
        let _ = fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")));
        if let Some(directory) = path.parent() {
            cleanup_old_logs(directory);
        }
    }
    let state = State {
        level: if verbose || config.debug {
            Level::Debug
        } else {
            Level::Info
        },
        debug_file,
    };
    let _ = STATE.set(Mutex::new(state));
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum LogSortKey {
    /// 旧版纯数字天号（如 `teeforge_20450.log`）按数值排序，避免位数增长导致字典序错排。
    LegacyDay(u64),
    /// 新版固定宽度日期（`teeforge_YYYY-MM-DD.log`）。
    Dated(String),
    /// 其他未知命名回落。
    Other(String),
}

fn parse_log_key(name: &str) -> LogSortKey {
    let stem = name
        .strip_prefix("teeforge_")
        .and_then(|s| s.strip_suffix(".log"))
        .unwrap_or(name);
    let bytes = stem.as_bytes();
    if bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return LogSortKey::Dated(stem.to_owned());
    }
    if let Ok(day) = stem.parse::<u64>() {
        return LogSortKey::LegacyDay(day);
    }
    LogSortKey::Other(stem.to_owned())
}

fn cleanup_old_logs(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut logs = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_text = name.to_string_lossy();
            (entry.file_type().ok()?.is_file()
                && name_text.starts_with("teeforge_")
                && name_text.ends_with(".log"))
            .then(|| (parse_log_key(&name_text), entry.path()))
        })
        .collect::<Vec<_>>();
    logs.sort_by(|left, right| right.0.cmp(&left.0));
    for (_, path) in logs.into_iter().skip(15) {
        let _ = fs::remove_file(path);
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |value| value.as_secs())
}

fn open_log_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

pub(crate) fn log(level: Level, message: impl AsRef<str>) {
    if let Some(state) = STATE.get()
        && let Ok(state) = state.lock()
        && level < state.level
    {
        return;
    }
    let label = match level {
        Level::Debug => "DEBUG",
        Level::Info => "INFO",
        Level::Warn => "WARN",
        Level::Error => "ERROR",
    };
    let timestamp = now();
    let msg = message.as_ref();
    // 终端/WebUI 实时日志显示简洁的 [HH:MM:SS]，避免 10 位 Unix 时间戳干扰窄屏阅读。
    // Emit concise [HH:MM:SS] on stderr for terminal/WebUI readability; keep full date in file logs.
    eprintln!("[{}] [{label}] {msg}", format_hms(timestamp));

    let Some(state) = STATE.get() else {
        return;
    };
    let Ok(state) = state.lock() else {
        return;
    };
    if let Some(path) = &state.debug_file
        && let Ok(mut file) = open_log_file(path)
    {
        let _ = writeln!(file, "[{}] [{label}] {msg}", format_datetime(timestamp));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_calendar_conversion_handles_epoch_and_leap_years() {
        assert_eq!(
            utc_parts(0),
            DateTimeParts {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
            }
        );
        // 2024-02-29 23:59:59 UTC = 1709251199
        assert_eq!(
            utc_parts(1_709_251_199),
            DateTimeParts {
                year: 2024,
                month: 2,
                day: 29,
                hour: 23,
                minute: 59,
                second: 59,
            }
        );
        // 2026-10-18 12:34:56 UTC = 1792326896
        assert_eq!(
            utc_parts(1_792_326_896),
            DateTimeParts {
                year: 2026,
                month: 10,
                day: 18,
                hour: 12,
                minute: 34,
                second: 56,
            }
        );
    }

    #[test]
    fn keeps_only_newest_fifteen_log_files_across_dated_and_numeric_names() {
        let directory =
            std::env::temp_dir().join(format!("teeforge-logs-{}-{}", std::process::id(), now()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).expect("create log fixture");
        // 同时测试非零填充数字（999 vs 1000）与新版日期命名。
        for day in [998, 999, 1000, 1001] {
            fs::write(directory.join(format!("teeforge_{day}.log")), b"legacy").unwrap();
        }
        for day in 1..=14 {
            fs::write(
                directory.join(format!("teeforge_2026-10-{day:02}.log")),
                b"dated",
            )
            .unwrap();
        }
        fs::write(directory.join("unrelated.txt"), b"keep").expect("write unrelated fixture");
        cleanup_old_logs(&directory);
        let remaining = fs::read_dir(&directory)
            .expect("read fixture")
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".log"))
            .count();
        assert_eq!(remaining, 15);
        // 全部 14 个新版日期日志 + 最新的 1001 保留，998/999/1000 被清理。
        assert!(directory.join("teeforge_2026-10-14.log").is_file());
        assert!(directory.join("teeforge_1001.log").is_file());
        assert!(!directory.join("teeforge_999.log").exists());
        assert!(directory.join("unrelated.txt").is_file());
        let _ = fs::remove_dir_all(directory);
    }
}
