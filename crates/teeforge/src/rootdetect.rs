use crate::atomic_file;
use crate::config;
use crate::error::Result;
use crate::logging::{self, Level};
use std::path::Path;

/// Root 管理器元数据表：统一收拢探测标记、数据目录与内置 busybox 路径。
/// Single table of root-manager markers, data directories, and bundled busybox paths.
pub(crate) struct RootManager {
    pub(crate) name: &'static str,
    pub(crate) env_marker: &'static str,
    pub(crate) version_env: &'static str,
    pub(crate) data_dir: &'static str,
    pub(crate) busybox_path: &'static str,
    pub(crate) busybox_label: &'static str,
}

pub(crate) const ROOT_MANAGERS: &[RootManager] = &[
    RootManager {
        name: "KernelSU",
        env_marker: "KSU",
        version_env: "KSU_VER_CODE",
        data_dir: "/data/adb/ksu",
        busybox_path: "/data/adb/ksu/bin/busybox",
        busybox_label: "KernelSU busybox",
    },
    RootManager {
        name: "APatch",
        env_marker: "APATCH",
        version_env: "APATCH_VER_CODE",
        data_dir: "/data/adb/ap",
        busybox_path: "/data/adb/ap/bin/busybox",
        busybox_label: "APatch busybox",
    },
    RootManager {
        name: "Magisk",
        env_marker: "MAGISK_VER_CODE",
        version_env: "MAGISK_VER_CODE",
        data_dir: "/data/adb/magisk",
        busybox_path: "/data/adb/magisk/busybox",
        busybox_label: "Magisk busybox",
    },
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RootInfo {
    pub(crate) method: String,
    pub(crate) version: String,
}

pub(crate) fn detect() -> RootInfo {
    detect_with(
        |name| std::env::var_os(name).map(|value| value.to_string_lossy().into_owned()),
        |path| Path::new(path).is_dir(),
    )
}

fn detect_with(
    env_value: impl Fn(&str) -> Option<String>,
    is_dir: impl Fn(&str) -> bool,
) -> RootInfo {
    for manager in ROOT_MANAGERS {
        if env_value(manager.env_marker).is_some() {
            return RootInfo {
                method: manager.name.into(),
                version: env_value(manager.version_env).unwrap_or_else(|| "unknown".into()),
            };
        }
    }

    for manager in ROOT_MANAGERS {
        if is_dir(manager.data_dir) {
            return RootInfo {
                method: manager.name.into(),
                version: "unknown".into(),
            };
        }
    }

    logging::log(Level::Warn, "无法识别 root 方式 [Unknown root method]");
    RootInfo {
        method: "Unknown".into(),
        version: "unknown".into(),
    }
}

pub(crate) fn save(path: &Path, info: &RootInfo) -> Result<()> {
    // 合并为单次原子写，减少闪存写放大与双写窗口。
    // Batch both keys into a single atomic write.
    let bytes = config::render_updated_keys(
        path,
        &[
            ("root_method", &info.method),
            ("root_version", &info.version),
        ],
    )?;
    atomic_file::write(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_info_is_stable() {
        let info = detect_with(|_| None, |_| false);
        assert_eq!(info.method, "Unknown");
        assert_eq!(info.version, "unknown");
    }

    #[test]
    fn environment_has_priority_over_filesystem() {
        let info = detect_with(
            |name| match name {
                "KSU" => Some("true".into()),
                "KSU_VER_CODE" => Some("12345".into()),
                _ => None,
            },
            |path| path == "/data/adb/magisk",
        );
        assert_eq!(info.method, "KernelSU");
        assert_eq!(info.version, "12345");
    }
}
