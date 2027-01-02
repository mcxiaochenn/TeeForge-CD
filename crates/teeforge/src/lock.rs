//! 跨进程互斥锁 [Cross-process mutual exclusion lock]
//!
//! 使用 `/data/adb/teeforge/.lock` 上的 POSIX `flock` 串行化多入口写操作
//! （`service.sh`、`action.sh`、WebUI、CLI），避免并发互踩 `.bak` 或写出半一致状态。

use crate::error::{Result, TfError};
use std::path::Path;
use std::time::Duration;

pub(crate) const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(unix)]
pub(crate) struct FileLock {
    file: std::fs::File,
}

#[cfg(not(unix))]
pub(crate) struct FileLock;

#[cfg(unix)]
impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: self.file 持有有效且打开的文件描述符。
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub(crate) fn acquire(lock_path: &Path, timeout: Duration) -> Result<FileLock> {
    #[cfg(unix)]
    {
        use std::fs::{self, OpenOptions};
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        use std::thread;
        use std::time::Instant;

        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| TfError::from(e).context(parent.display()))?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(lock_path)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    TfError::new(format!(
                        "锁文件不能是符号链接 [Lock file must not be a symlink]: {}",
                        lock_path.display()
                    ))
                } else {
                    TfError::from(e).context(lock_path.display())
                }
            })?;
        let metadata = file
            .metadata()
            .map_err(|e| TfError::from(e).context(lock_path.display()))?;
        if !metadata.is_file() {
            return Err(TfError::new(format!(
                "锁文件必须是普通文件 [Lock file must be a regular file]: {}",
                lock_path.display()
            )));
        }
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));

        let started = Instant::now();
        let mut backoff = Duration::from_millis(10);
        loop {
            // SAFETY: file 持有有效打开的 fd，LOCK_EX | LOCK_NB 不会阻塞或破坏内存。
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc == 0 {
                return Ok(FileLock { file });
            }
            let err = std::io::Error::last_os_error();
            let retryable = matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            );
            if !retryable {
                return Err(TfError::from(err).context(lock_path.display()));
            }
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                return Err(TfError::staged(
                    "cli",
                    "lock_timeout",
                    format!(
                        "等待跨进程操作锁超时（{} 秒），可能有其他任务正在执行 [Timed out waiting {}s for lock; another operation may be running]",
                        timeout.as_secs(),
                        timeout.as_secs()
                    ),
                ));
            }
            let remaining = timeout.saturating_sub(elapsed);
            thread::sleep(backoff.min(remaining));
            backoff = (backoff * 2).min(Duration::from_millis(50));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (lock_path, timeout);
        Ok(FileLock)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::mpsc;
    use std::thread;

    #[test]
    fn flock_serializes_concurrent_holders_and_times_out_when_busy() {
        let dir = std::env::temp_dir().join(format!("teeforge-lock-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let lock_path = dir.join(".lock");

        let guard = acquire(&lock_path, Duration::from_secs(1)).expect("first acquire succeeds");

        // 持有锁期间，短超时再次获取必须超时返回 lock_timeout。
        let err = acquire(&lock_path, Duration::from_millis(60))
            .err()
            .expect("second acquire while held must time out");
        assert_eq!(err.code(), Some("lock_timeout"));

        // 另一线程等待获取锁，在主线程释放后应立即成功。
        let path_clone = lock_path.clone();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = tx.send(());
            let acquired = acquire(&path_clone, Duration::from_secs(2));
            acquired.is_ok()
        });
        rx.recv().unwrap();
        thread::sleep(Duration::from_millis(40));
        drop(guard);
        assert!(handle.join().unwrap());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flock_rejects_symlink_lock_path() {
        use std::os::unix::fs::symlink;
        let dir =
            std::env::temp_dir().join(format!("teeforge-lock-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("victim.txt");
        let link = dir.join(".lock");
        fs::write(&target, b"untouched").unwrap();
        symlink(&target, &link).unwrap();

        let err = acquire(&link, Duration::from_secs(1))
            .err()
            .expect("symlink lock file must be rejected");
        assert!(err.to_string().contains("符号链接"), "{err}");
        assert_eq!(fs::read(&target).unwrap(), b"untouched");

        let _ = fs::remove_dir_all(&dir);
    }
}
