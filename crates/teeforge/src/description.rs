use crate::config::{self, Config, KeyboxSource};
use crate::error::{Result, TfError};
use crate::info::MODULE_PROP;
use crate::logging::{self, Level};
use crate::rootdetect;
use std::fs;
use std::path::Path;
use std::time::UNIX_EPOCH;

fn file_mtime_secs(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|value| value.as_secs())
}

fn active_keybox_mtime(config: &Config) -> Option<u64> {
    let remote_kb = config.keybox_dir.join("keybox.xml");
    let rkp_kb = config.rkp_dir.join("keybox.xml");
    // 优先读取当前所选来源对应的产物时间；另一侧存在时作为兜底，避免纯 RKP 签发后显示 N/A。
    // Prefer the selected source's keybox mtime, falling back to the other so RKP-only setups never show N/A.
    match config.keybox_source {
        KeyboxSource::Rkp => file_mtime_secs(&rkp_kb).or_else(|| file_mtime_secs(&remote_kb)),
        KeyboxSource::Remote => file_mtime_secs(&remote_kb).or_else(|| file_mtime_secs(&rkp_kb)),
    }
}

fn format_description(root_method: &str, keybox_mtime: Option<u64>) -> String {
    let keybox_date = keybox_mtime.map_or_else(|| "N/A".into(), logging::format_date);
    let healthy = root_method != "Unknown" && keybox_mtime.is_some();
    let face = if root_method == "Unknown" {
        "(;´д`)"
    } else if keybox_mtime.is_none() {
        "(・・?"
    } else {
        "( •̀ ω •́ )✧"
    };
    let status_icon = if healthy { "✅" } else { "⚠️" };
    format!(
        "{face} {status_icon} [{root_method}] {} | arch: {} | keybox: {keybox_date}",
        crate::VERSION,
        android_abi()
    )
}

pub(crate) fn update(config: &Config) -> Result<()> {
    let path = Path::new(MODULE_PROP);
    if !path.is_file() {
        return Err(TfError::new(
            "模块未安装，跳过描述更新 [Module not installed; skipping description update]",
        ));
    }
    let root = rootdetect::detect();
    let description = format_description(&root.method, active_keybox_mtime(config));
    config::update_key(path, "description", &description)?;
    logging::log(
        Level::Info,
        format!("模块描述已更新 [Description updated]: {description}"),
    );
    Ok(())
}

fn android_abi() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64-v8a"
    } else if cfg!(target_arch = "arm") {
        "armeabi-v7a"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else {
        "unknown"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_formats_human_date_and_reflects_health_status() {
        let healthy = format_description("KernelSU", Some(1_792_326_896));
        assert!(healthy.contains("✅ [KernelSU]"), "{healthy}");
        assert!(healthy.contains("keybox: 2026-10-"), "{healthy}");
        assert!(!healthy.contains("1792326896"), "{healthy}");

        let missing = format_description("KernelSU", None);
        assert!(missing.contains("⚠️ [KernelSU]"), "{missing}");
        assert!(missing.contains("keybox: N/A"), "{missing}");
        assert!(!missing.contains("✅"), "{missing}");

        let unknown = format_description("Unknown", Some(1_792_326_896));
        assert!(unknown.contains("⚠️ [Unknown]"), "{unknown}");
    }

    #[test]
    fn active_keybox_mtime_falls_back_to_rkp_artifacts() {
        let dir = std::env::temp_dir().join(format!("teeforge-desc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let rkp_dir = dir.join("RKP");
        fs::create_dir_all(&rkp_dir).unwrap();
        fs::write(rkp_dir.join("keybox.xml"), b"<AndroidAttestation/>").unwrap();

        let config = Config {
            keybox_dir: dir.join("keybox"),
            rkp_dir,
            keybox_source: KeyboxSource::Remote,
            ..Config::default()
        };
        assert!(active_keybox_mtime(&config).is_some());
        let _ = fs::remove_dir_all(&dir);
    }
}
