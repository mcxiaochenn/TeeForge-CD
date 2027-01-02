use crate::error::{Result, TfError};
#[cfg(target_os = "android")]
use std::ffi::CString;
#[cfg(target_os = "android")]
use std::fs;
#[cfg(target_os = "android")]
use std::mem::MaybeUninit;
#[cfg(target_os = "android")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(any(target_os = "android", test))]
use std::time::{Duration, Instant};

#[cfg(any(target_os = "android", test))]
const EV_KEY: u16 = 1;
#[cfg(any(target_os = "android", test))]
const KEY_VOLUMEUP: u16 = 115;
#[cfg(any(target_os = "android", test))]
const KEY_VOLUMEDOWN: u16 = 114;

/// 计算截止时间；超大秒数溢出时返回 `None`（按无限等待处理），避免 `Instant + Duration` panic。
/// Compute deadline safely; returns `None` on overflow instead of panicking.
#[cfg(any(target_os = "android", test))]
fn compute_deadline(now: Instant, timeout_seconds: u64) -> Option<Instant> {
    now.checked_add(Duration::from_secs(timeout_seconds))
}

/// 将剩余时长换算为 `poll(2)` 毫秒数：非零剩余至少等待 1ms，避免亚毫秒忙等。
/// Convert remaining duration to `poll(2)` milliseconds, clamping sub-ms non-zero values to 1ms.
#[cfg(any(target_os = "android", test))]
fn poll_timeout_ms(remaining: Duration) -> i32 {
    if remaining.is_zero() {
        0
    } else {
        remaining.as_millis().clamp(1, i32::MAX as u128) as i32
    }
}

#[cfg(any(target_os = "android", test))]
fn classify_key_event(event_type: u16, code: u16, value: i32) -> Option<i32> {
    if event_type == EV_KEY && value == 1 {
        if code == KEY_VOLUMEUP {
            return Some(1);
        }
        if code == KEY_VOLUMEDOWN {
            return Some(0);
        }
    }
    None
}

#[cfg(target_os = "android")]
fn open_events() -> Result<Vec<OwnedFd>> {
    let mut entries = fs::read_dir("/dev/input")?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("event"))
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    let mut fds = Vec::new();
    for entry in entries {
        let path = entry.path();
        let Ok(c_path) = CString::new(path.as_os_str().as_encoded_bytes()) else {
            continue;
        };
        // SAFETY: c_path is NUL-terminated; any non-negative fd is immediately wrapped in OwnedFd.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: fd was freshly opened above and ownership is transferred to OwnedFd.
            fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
        }
    }
    if fds.is_empty() {
        Err(TfError::new("无法打开输入设备 [Cannot open input devices]"))
    } else {
        Ok(fds)
    }
}

#[cfg(target_os = "android")]
pub(crate) fn listen(timeout_seconds: u64) -> Result<i32> {
    let fds = open_events()?;
    let mut poll_fds = fds
        .iter()
        .map(|fd| libc::pollfd {
            fd: fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        })
        .collect::<Vec<_>>();
    let deadline = compute_deadline(Instant::now(), timeout_seconds);
    loop {
        if !poll_fds.iter().any(|item| item.fd >= 0) {
            return Err(TfError::new(
                "输入设备已全部断开 [All input devices disconnected]",
            ));
        }
        let timeout = match deadline {
            Some(limit) => {
                let remaining = limit.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(-1);
                }
                poll_timeout_ms(remaining)
            }
            None => -1,
        };
        // SAFETY: poll_fds points to initialized pollfd entries whose fds stay owned by `fds`.
        let ready = unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as _, timeout) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(TfError::from(error));
        }
        if ready == 0 {
            continue;
        }
        let event_size = std::mem::size_of::<libc::input_event>();
        for poll_fd in &mut poll_fds {
            if poll_fd.fd < 0 {
                continue;
            }
            // 热插拔或错误事件必须摘除 fd，否则 poll 会立即就绪并陷入 100% CPU 忙等。
            // Remove disconnected/errored fds so poll(2) never spins at 100% CPU.
            if poll_fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                poll_fd.fd = -1;
                continue;
            }
            if poll_fd.revents & libc::POLLIN == 0 {
                continue;
            }
            let mut event = MaybeUninit::<libc::input_event>::uninit();
            // SAFETY: event points to writable storage of exactly `libc::input_event` size.
            let read = unsafe { libc::read(poll_fd.fd, event.as_mut_ptr().cast(), event_size) };
            if read != event_size as isize {
                if read == 0 {
                    poll_fd.fd = -1;
                }
                continue;
            }
            // SAFETY: read initialized every byte of event after the exact-size check.
            let event = unsafe { event.assume_init() };
            if let Some(pressed) = classify_key_event(event.type_, event.code, event.value) {
                return Ok(pressed);
            }
        }
    }
}

#[cfg(not(target_os = "android"))]
pub(crate) fn listen(_timeout_seconds: u64) -> Result<i32> {
    Err(TfError::new(
        "音量监听仅支持 Android [Volume listening is Android-only]",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_overflow_returns_none_without_panicking() {
        let now = Instant::now();
        assert!(compute_deadline(now, 10).is_some());
        assert!(compute_deadline(now, u64::MAX).is_none());
    }

    #[test]
    fn poll_timeout_clamps_submillisecond_and_large_durations() {
        assert_eq!(poll_timeout_ms(Duration::ZERO), 0);
        assert_eq!(poll_timeout_ms(Duration::from_micros(100)), 1);
        assert_eq!(poll_timeout_ms(Duration::from_millis(250)), 250);
        assert_eq!(poll_timeout_ms(Duration::from_secs(u64::MAX)), i32::MAX);
    }

    #[test]
    fn classifies_volume_press_events_only() {
        assert_eq!(classify_key_event(EV_KEY, KEY_VOLUMEUP, 1), Some(1));
        assert_eq!(classify_key_event(EV_KEY, KEY_VOLUMEDOWN, 1), Some(0));
        assert_eq!(classify_key_event(EV_KEY, KEY_VOLUMEUP, 0), None);
        assert_eq!(classify_key_event(0, KEY_VOLUMEUP, 1), None);
    }
}
