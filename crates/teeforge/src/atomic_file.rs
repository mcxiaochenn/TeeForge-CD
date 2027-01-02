use crate::backend::WritePolicy;
use crate::error::{Result, TfError};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreservedMetadata {
    #[cfg(unix)]
    uid: u32,
    #[cfg(unix)]
    gid: u32,
    #[cfg(unix)]
    mode: u32,
    #[cfg(not(unix))]
    readonly: bool,
    #[cfg(target_os = "android")]
    selinux: Option<Vec<u8>>,
}

impl PreservedMetadata {
    pub(crate) fn read(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            // 单次 O_NOFOLLOW 打开文件，通过同一 fd 读取元信息与 SELinux 标签，消除 TOCTOU。
            // Open once with O_NOFOLLOW and inspect fstat/fgetxattr on the same fd to avoid TOCTOU.
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(|error| {
                    if error.raw_os_error() == Some(libc::ELOOP) {
                        TfError::new(format!(
                            "目标路径必须是普通文件，不能是符号链接 [Target must be a regular file, not a symlink]: {}",
                            path.display()
                        ))
                    } else {
                        TfError::from(error).context(path.display())
                    }
                })?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(TfError::new(format!(
                    "目标路径必须是普通文件 [Target must be a regular file]: {}",
                    path.display()
                )));
            }
            #[cfg(target_os = "android")]
            let selinux = {
                use std::os::fd::AsRawFd;
                let mut label = vec![0u8; 4096];
                // 文件句柄和缓冲区在调用期间有效；禁用 SELinux 或无 xattr 时降级为 None，其他错误仍中止替换。
                // The descriptor and buffer remain valid; tolerate ENOTSUP/ENODATA on SELinux-disabled kernels, abort on other errors.
                let size = unsafe {
                    libc::fgetxattr(
                        file.as_raw_fd(),
                        c"security.selinux".as_ptr(),
                        label.as_mut_ptr().cast(),
                        label.len(),
                    )
                };
                if size < 0 {
                    let error = std::io::Error::last_os_error();
                    if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::ENODATA)) {
                        None
                    } else {
                        return Err(error.into());
                    }
                } else {
                    let size = usize::try_from(size).map_err(|_| {
                        TfError::new("SELinux 标签长度无效 [Invalid SELinux label size]")
                    })?;
                    if size > label.len() {
                        return Err(TfError::new(
                            "SELinux 标签超出缓冲区上限 [SELinux label exceeds buffer limit]",
                        ));
                    }
                    label.truncate(size);
                    Some(label)
                }
            };
            Ok(Self {
                uid: metadata.uid(),
                gid: metadata.gid(),
                mode: metadata.mode() & 0o7777,
                #[cfg(target_os = "android")]
                selinux,
            })
        }
        #[cfg(not(unix))]
        {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_file() {
                return Err(TfError::new(format!(
                    "目标路径必须是普通文件 [Target must be a regular file]: {}",
                    path.display()
                )));
            }
            Ok(Self {
                readonly: metadata.permissions().readonly(),
            })
        }
    }

    fn apply(&self, file: &fs::File) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::PermissionsExt;
            // fchown 只作用于本轮新建且仍持有的临时文件。
            // fchown targets only this operation's open temporary file.
            if unsafe { libc::fchown(file.as_raw_fd(), self.uid, self.gid) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            file.set_permissions(fs::Permissions::from_mode(self.mode))?;
        }
        #[cfg(not(unix))]
        {
            let mut permissions = file.metadata()?.permissions();
            permissions.set_readonly(self.readonly);
            file.set_permissions(permissions)?;
        }
        #[cfg(target_os = "android")]
        if let Some(label) = &self.selinux {
            use std::os::fd::AsRawFd;
            // 标签来自原文件；不猜测或硬编码 SELinux 上下文。
            // Copy the source label rather than guessing a SELinux context.
            if unsafe {
                libc::fsetxattr(
                    file.as_raw_fd(),
                    c"security.selinux".as_ptr(),
                    label.as_ptr().cast(),
                    label.len(),
                    0,
                )
            } != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        Ok(())
    }
}

pub(crate) fn write_preserved(
    path: &Path,
    data: &[u8],
    metadata: &PreservedMetadata,
) -> Result<()> {
    // 不创建 OMK 目录；保留原文件元数据后才公开替换结果。
    // Never create OMK directories; prepare source metadata before publishing.
    for attempt in 0..32 {
        let temporary = temp_path(path, attempt)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&temporary) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let result = (|| -> Result<()> {
            file.write_all(data)?;
            metadata.apply(&file)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path)?;
            sync_parent_dir(path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        return result;
    }
    Err(TfError::new(
        "无法创建保留元数据的临时文件 [Cannot create temporary file with preserved metadata]",
    ))
}

fn sync_parent_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let Some(parent) = path.parent() else {
            return Ok(());
        };
        let dir_path = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let dir =
            fs::File::open(dir_path).map_err(|e| TfError::from(e).context(dir_path.display()))?;
        if let Err(error) = dir.sync_all() {
            // 部分虚拟文件系统不支持目录 fsync，忽略 EINVAL/EROFS/EBADF。
            // Some virtual filesystems do not support directory fsync.
            if !matches!(
                error.raw_os_error(),
                Some(libc::EINVAL | libc::EROFS | libc::EBADF)
            ) {
                return Err(TfError::from(error).context(dir_path.display()));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

fn temp_path(path: &Path, attempt: u32) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| TfError::new("目标路径没有文件名 [Target path has no file name]"))?
        .to_string_lossy();
    Ok(path.with_file_name(format!(
        ".{name}.tmp.{}.{}.{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        attempt
    )))
}

pub(crate) fn write(path: &Path, data: &[u8]) -> Result<()> {
    write_with_mode(path, data, false)
}

/// Keybox 内嵌私钥，必须只对属主可读。
/// A keybox embeds a private key, so the result must be owner-only.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    write_with_mode(path, data, true)
}

/// 按声明式 `WritePolicy` 分派原子写入，消除调用方按 `Option<PreservedMetadata>` 猜测策略。
/// Dispatch atomic writes by declarative `WritePolicy` instead of implicit option checks.
pub(crate) fn write_with_policy(
    path: &Path,
    data: &[u8],
    policy: WritePolicy,
    preserved: Option<&PreservedMetadata>,
) -> Result<()> {
    match policy {
        WritePolicy::Standard => write(path, data),
        WritePolicy::Private0600 => write_private(path, data),
        WritePolicy::PreserveMetadata => {
            let metadata = preserved.ok_or_else(|| {
                TfError::new("缺少待保留的文件元数据 [Missing preserved metadata for policy write]")
            })?;
            write_preserved(path, data, metadata)
        }
    }
}

fn write_with_mode(path: &Path, data: &[u8], private: bool) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| TfError::new("目标路径没有父目录 [Target path has no parent]"))?;
    fs::create_dir_all(parent).map_err(|e| TfError::from(e).context(parent.display()))?;

    // 临时文件必须独占创建；写入并落盘成功后才替换目标，失败则清理本轮临时文件。
    // Create the temporary file exclusively and replace the target only after a synced write.
    for attempt in 0..32 {
        let temporary = temp_path(path, attempt)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if private { 0o600 } else { 0o644 });
        }
        let opened = options.open(&temporary);
        let mut file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(TfError::from(error).context(temporary.display())),
        };

        let result = (|| -> Result<()> {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // 显式设置权限，避免异常 umask 导致文件全局可写。
                // Set permissions explicitly so permissive umasks cannot create world-writable files.
                file.set_permissions(fs::Permissions::from_mode(if private {
                    0o600
                } else {
                    0o644
                }))?;
            }
            file.write_all(data)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, path).map_err(|e| TfError::from(e).context(path.display()))?;
            sync_parent_dir(path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        return result;
    }

    Err(TfError::new(
        "无法创建原子写入临时文件 [Unable to create atomic-write temporary file]",
    ))
}

#[cfg(test)]
pub(crate) fn write_with_backup(path: &Path, data: &[u8]) -> Result<()> {
    write_backup_with_mode(path, data, false)
}

pub(crate) fn write_private_with_backup(path: &Path, data: &[u8]) -> Result<()> {
    write_backup_with_mode(path, data, true)
}

fn write_backup_with_mode(path: &Path, data: &[u8], private: bool) -> Result<()> {
    if path.is_file() {
        // 备份保存替换前的完整内容，供上层事务在后续目标失败时恢复。
        // The backup preserves the full pre-replacement content for higher-level rollback.
        let old = fs::read(path).map_err(|e| TfError::from(e).context(path.display()))?;
        let backup = PathBuf::from(format!("{}.bak", path.display()));
        write_with_mode(&backup, &old, private)?;
    }
    write_with_mode(path, data, private)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn preserves_unix_owner_mode_and_cleans_failed_temporary_file() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir =
            std::env::temp_dir().join(format!("teeforge-unix-metadata-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("injector.toml");
        fs::write(&path, "scoop = []")?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let metadata = PreservedMetadata::read(&path)?;
        write_preserved(&path, b"scoop = ['new.app']", &metadata)?;
        let after = fs::metadata(&path)?;
        assert_eq!(after.uid(), metadata.uid);
        assert_eq!(after.gid(), metadata.gid);
        assert_eq!(after.mode() & 0o7777, 0o600);
        let blocked = dir.join("directory");
        fs::create_dir(&blocked)?;
        assert!(write_preserved(&blocked, b"must not replace directory", &metadata).is_err());
        assert_eq!(fs::read_dir(&dir)?.count(), 2);
        assert_eq!(fs::read(&path)?, b"scoop = ['new.app']");
        fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn replaces_file_and_keeps_backup() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("teeforge-atomic-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let path = dir.join("value.txt");
        fs::write(&path, b"old")?;
        write_with_backup(&path, b"new")?;
        assert_eq!(fs::read(&path)?, b"new");
        assert_eq!(fs::read(dir.join("value.txt.bak"))?, b"old");
        let _ = fs::remove_dir_all(dir);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preserved_metadata_rejects_symlink_and_directory_with_generic_message() -> Result<()> {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("teeforge-symlink-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let target = dir.join("real.conf");
        let link = dir.join("link.conf");
        fs::write(&target, b"debug=1\n")?;
        symlink(&target, &link)?;

        let link_err = PreservedMetadata::read(&link)
            .expect_err("symlink must be rejected")
            .to_string();
        assert!(!link_err.contains("OMK"), "{link_err}");

        let dir_err = PreservedMetadata::read(&dir)
            .expect_err("directory must be rejected")
            .to_string();
        assert!(!dir_err.contains("OMK"), "{dir_err}");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
