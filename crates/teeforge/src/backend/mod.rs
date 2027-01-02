//! 后端静态注册表与探测状态机 [Static backend registry and probe state machine]
//!
//! 将 Tricky Store / TEESimulator-RS、TEESimulator 与 Oh My Keymint (OMK) 的
//! 身份声明、探测规则、写入/备份策略与格式渲染收拢在单一模块内，由编译期静态
//! 注册表统一分发给 `target`、`keybox` 与 `info`。

pub(crate) mod omk;
pub(crate) mod teesim;
pub(crate) mod tricky;

use crate::config::Config;
use crate::error::Result;
use crate::target::PackageRecord;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// 封闭后端枚举：编译期穷举，防止消费方遗漏新后端。
/// Closed set of supported attestation backends for compile-time exhaustiveness.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum BackendId {
    /// Tricky Store / TEESimulator-RS（共享 `target.txt` / `keybox.xml` 契约）
    TrickyStore,
    /// TEESimulator（`config.json` profile 与 `keybox.xml` 契约）
    TeeSim,
    /// Oh My Keymint（`injector.toml` scoop 契约，不接管 Keybox）
    Omk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackendCapabilities {
    pub(crate) target_scope: bool,
    pub(crate) keybox: bool,
}

/// 原子写入的权限与元数据策略（正交于备份策略）。
/// Atomic write permission/metadata policy (orthogonal to backup naming).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WritePolicy {
    /// 普通文件原子替换（`0644`）
    Standard,
    /// 私密材料：属主读写（`0600`）
    Private0600,
    /// `O_NOFOLLOW` 单 fd 采样并保留原 UID/GID/mode/SELinux 标签，不代建目录
    PreserveMetadata,
}

/// 备份命名策略（与 `WritePolicy` 解耦）。
/// Backup file naming policy decoupled from `WritePolicy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackupPolicy {
    /// 不生成备份
    #[allow(dead_code)]
    None,
    /// `<path>.bak`
    DotBak,
    /// `<path>.teeforge.bak`（避免占用上游自有备份名）
    TeeforgeBak,
}

impl BackupPolicy {
    pub(crate) fn backup_path(self, path: &Path) -> Option<PathBuf> {
        match self {
            Self::None => None,
            Self::DotBak => Some(PathBuf::from(format!("{}.bak", path.display()))),
            Self::TeeforgeBak => Some(PathBuf::from(format!("{}.teeforge.bak", path.display()))),
        }
    }
}

/// 静态后端描述符：单一真相源（CLI、日志、WebUI、事务提交共用）。
/// Static backend descriptor shared by CLI, logs, WebUI, and transactional commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BackendDescriptor {
    pub(crate) id: BackendId,
    /// 稳定机器 ID，与既有 JSON / WebUI 兼容（`"tricky"` | `"teesim"` | `"omk"`）
    pub(crate) slug: &'static str,
    /// 面向用户的规范显示名
    pub(crate) display_name: &'static str,
    /// 受管作用域配置文件名（用于日志与错误上下文）
    pub(crate) scope_file_label: &'static str,
    pub(crate) capabilities: BackendCapabilities,
    pub(crate) scope_write_policy: WritePolicy,
    pub(crate) scope_backup_policy: BackupPolicy,
    pub(crate) allow_create_scope_file: bool,
}

/// 运行时禁用原因（安装期模块 `disable`/`remove` 状态已由 `customize.sh` 固化进 `sys.conf`）。
/// Runtime disable reason (module `disable`/`remove` flags are frozen at install time).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DisableReason {
    /// `sys.conf` / `config.conf` 开关关闭（例如 `omk_enabled=0`）
    ConfigOff,
}

impl DisableReason {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::ConfigOff => "config_off",
        }
    }
}

/// 探测状态机：完整保留“为什么不参与本轮更新”的语义。
/// Backend probe state machine preserving why a backend is skipped or fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackendStatus {
    /// 可参与本轮更新 [Ready to participate]
    Ready { path: PathBuf, file_exists: bool },
    /// 未安装 / 未发现目录或配置 [Not installed; skip silently at INFO]
    NotInstalled,
    /// 明确关闭 [Explicitly disabled]
    Disabled { reason: DisableReason },
    /// 已启用但活动配置尚未生成（打 WARN 跳过，不代建目录）
    Uninitialized {
        expected_path: PathBuf,
        hint: &'static str,
    },
    /// 路径非法（如 symlink/目录冒充文件）或 I/O 权限错误：中止事务，禁止静默降级
    Broken { path: PathBuf, reason: String },
}

impl BackendStatus {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Ready { .. } => "ready",
            Self::NotInstalled => "not_installed",
            Self::Disabled { .. } => "disabled",
            Self::Uninitialized { .. } => "uninitialized",
            Self::Broken { .. } => "broken",
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    pub(crate) fn to_detail_json(&self, descriptor: &BackendDescriptor) -> Value {
        let mut entry = json!({
            "id": descriptor.slug,
            "display_name": descriptor.display_name,
            "scope_file": descriptor.scope_file_label,
            "status": self.code(),
            "capabilities": {
                "target_scope": descriptor.capabilities.target_scope,
                "keybox": descriptor.capabilities.keybox,
            },
        });
        match self {
            Self::Ready { path, file_exists } => {
                entry["path"] = json!(path.display().to_string());
                entry["file_exists"] = json!(file_exists);
            }
            Self::NotInstalled => {}
            Self::Disabled { reason } => {
                entry["reason"] = json!(reason.label());
            }
            Self::Uninitialized {
                expected_path,
                hint,
            } => {
                entry["path"] = json!(expected_path.display().to_string());
                entry["hint"] = json!(hint);
            }
            Self::Broken { path, reason } => {
                entry["path"] = json!(path.display().to_string());
                entry["reason"] = json!(reason);
            }
        }
        entry
    }
}

/// 后端适配 Trait：隔离格式差异，公共事务编排留在调用层。
/// Backend adapter trait isolating format rendering and probe rules.
pub(crate) trait BackendAdapter: Sync {
    fn descriptor(&self) -> &'static BackendDescriptor;

    /// 运行时探测作用域配置（严格遵守 Config 固化状态，不在运行时重新发现 OMK 模块）。
    fn probe_scope(&self, config: &Config) -> BackendStatus;

    /// 渲染受管作用域：入参统一给 `&[PackageRecord]`。
    fn render_scope(&self, current: &str, packages: &[PackageRecord]) -> Result<String>;

    /// 探测 Keybox 写入目标；不支持 Keybox 的后端（如 OMK）返回 `None`。
    fn probe_keybox(&self, _config: &Config) -> Option<BackendStatus> {
        None
    }
}

static ALL: &[&dyn BackendAdapter] = &[&tricky::ADAPTER, &teesim::ADAPTER, &omk::ADAPTER];

/// 唯一静态注册表 [Single static registry].
pub(crate) fn all() -> &'static [&'static dyn BackendAdapter] {
    ALL
}

/// 返回当前处于 `Ready` 状态的后端 slug 列表（兼容既有 JSON `backends: string[]`）。
pub(crate) fn active_slugs(config: &Config) -> Vec<&'static str> {
    all()
        .iter()
        .filter(|adapter| adapter.probe_scope(config).is_ready())
        .map(|adapter| adapter.descriptor().slug)
        .collect()
}

/// 返回全部已知后端的结构化探测概况，供 `--bootstrap` 与 `--target-list` 共享。
pub(crate) fn probe_summary(config: &Config) -> Vec<Value> {
    all()
        .iter()
        .map(|adapter| {
            let descriptor = adapter.descriptor();
            adapter.probe_scope(config).to_detail_json(descriptor)
        })
        .collect()
}

/// 共用的文件存在性与普通文件校验（拒绝符号链接和目录冒充普通文件）。
/// Shared regular-file probe rejecting symlinks and directories masquerading as files.
pub(super) fn probe_regular_file(
    path: &Path,
    allow_missing: bool,
    non_regular_message: &str,
) -> BackendStatus {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => BackendStatus::Ready {
            path: path.to_path_buf(),
            file_exists: true,
        },
        Ok(_) => BackendStatus::Broken {
            path: path.to_path_buf(),
            reason: non_regular_message.to_owned(),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if allow_missing {
                BackendStatus::Ready {
                    path: path.to_path_buf(),
                    file_exists: false,
                }
            } else {
                BackendStatus::NotInstalled
            }
        }
        Err(error) => BackendStatus::Broken {
            path: path.to_path_buf(),
            reason: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_contains_all_three_unique_backends() {
        let adapters = all();
        assert_eq!(adapters.len(), 3);
        let ids: Vec<BackendId> = adapters.iter().map(|a| a.descriptor().id).collect();
        assert_eq!(
            ids,
            vec![BackendId::TrickyStore, BackendId::TeeSim, BackendId::Omk]
        );
        let slugs: Vec<&str> = adapters.iter().map(|a| a.descriptor().slug).collect();
        assert_eq!(slugs, vec!["tricky", "teesim", "omk"]);
        assert!(adapters[0].descriptor().capabilities.keybox);
        assert!(adapters[1].descriptor().capabilities.keybox);
        assert!(!adapters[2].descriptor().capabilities.keybox);
    }

    #[test]
    fn backup_policy_formats_expected_suffixes() {
        let path = Path::new("/tmp/injector.toml");
        assert_eq!(BackupPolicy::None.backup_path(path), None);
        assert_eq!(
            BackupPolicy::DotBak.backup_path(path),
            Some(PathBuf::from("/tmp/injector.toml.bak"))
        );
        assert_eq!(
            BackupPolicy::TeeforgeBak.backup_path(path),
            Some(PathBuf::from("/tmp/injector.toml.teeforge.bak"))
        );
    }

    #[test]
    fn probe_summary_reports_all_backends_and_statuses() {
        let root = std::env::temp_dir().join(format!("teeforge-backend-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("tricky_store")).unwrap();
        let config = Config {
            target_txt: root.join("tricky_store/target.txt"),
            teesim_config: root.join("teesim/config.json"),
            omk_enabled: true,
            omk_injector_config: root.join("omk/injector.toml"),
            ..Config::default()
        };
        assert_eq!(active_slugs(&config), vec!["tricky"]);
        let summary = probe_summary(&config);
        assert_eq!(summary.len(), 3);
        assert_eq!(summary[0]["id"], json!("tricky"));
        assert_eq!(summary[0]["status"], json!("ready"));
        assert_eq!(summary[1]["id"], json!("teesim"));
        assert_eq!(summary[1]["status"], json!("not_installed"));
        assert_eq!(summary[2]["id"], json!("omk"));
        assert_eq!(summary[2]["status"], json!("uninitialized"));
        let _ = fs::remove_dir_all(&root);
    }
}
